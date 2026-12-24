use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use http_body_util::{BodyExt, Limited};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tracing::{error, info};

use crate::annotations::LastSave;
use crate::calibre::Book;
use crate::routes::AppState;

const MAX_UPLOAD_BYTES: usize = 1 << 30;

#[derive(Deserialize)]
pub struct SaveQuery {
    /// The version of the PDF that the reader has loaded, or saved last. Empty if the server has none
    /// left, which happens when a converted PDF is dropped from the cache.
    base: String,
    /// How much of that version to keep in front of the request body.
    #[serde(default)]
    offset: u64,
    /// Which version of the book's own file the PDF in the reader was made from.
    #[serde(default)]
    source: String,
    /// A random name for the browser tab that sends this, and how many saves it has sent.
    tab: Option<String>,
    #[serde(default)]
    number: u32,
}

enum SaveError {
    /// The PDF is no longer the version that the reader started from.
    Conflict,
    Unusable(&'static str),
    Failed(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for SaveError {
    fn from(err: E) -> Self {
        Self::Failed(err.into())
    }
}

/// Save a book with its annotations.
///
/// PDF.js only ever adds to the end of a PDF. So the reader sends just the new part, a few kilobytes
/// instead of a whole book, and says after which byte of its version (`base`) it belongs.
pub async fn save(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<SaveQuery>,
    body: Body,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let mut body = Limited::new(body, MAX_UPLOAD_BYTES);
    let saved = save_copy(&state, book, &query, &mut body).await;
    if saved.is_err() {
        // Browsers miss an answer that comes while they are still sending.
        while let Some(Ok(_)) = body.frame().await {}
    }
    match saved {
        Ok(()) => {
            info!(book_id, "saved annotations");
            current_version(&state, book).into_response()
        }
        Err(SaveError::Conflict) => {
            (StatusCode::CONFLICT, current_version(&state, book)).into_response()
        }
        Err(SaveError::Unusable(reason)) => (StatusCode::BAD_REQUEST, reason).into_response(),
        Err(SaveError::Failed(err)) => {
            error!(book_id, error = %format!("{err:#}"), "cannot save annotations");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")).into_response()
        }
    }
}

async fn save_copy(
    state: &AppState,
    book: &Book,
    query: &SaveQuery,
    body: &mut Limited<Body>,
) -> Result<(), SaveError> {
    let current = |last: Option<&LastSave>| {
        let pdf = state.readable_pdf(book);
        let version = pdf.as_ref().map_or("", |pdf| &pdf.version);
        let may_replace = match last {
            // This tab made the current version, and may not know, because answers can get lost. But
            // a save that was overtaken by a later one comes too late.
            Some(last) if last.version == version && query.tab.as_ref() == Some(&last.tab) => {
                query.number >= last.number
            }
            _ => version == query.base,
        };
        if may_replace {
            Ok(pdf)
        } else {
            Err(SaveError::Conflict)
        }
    };

    let base = current(state.annotations.lock().get(&book.id))?;
    if query.offset > base.as_ref().map_or(0, |pdf| pdf.size) {
        return Err(SaveError::Unusable("offset is beyond the end of the PDF"));
    }
    let temp = state.annotations.new_file()?;
    let mut file = std::fs::File::create_new(&*temp)?;
    if let Some(base) = base.filter(|_| query.offset > 0) {
        let mut kept = std::fs::File::open(&base.path)?.take(query.offset);
        file = tokio::task::spawn_blocking(move || {
            std::io::copy(&mut kept, &mut file)?;
            std::io::Result::Ok(file)
        })
        .await??;
    }
    let mut file = tokio::fs::File::from_std(file);

    let mut received = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| SaveError::Unusable("the upload was interrupted"))?;
        if let Ok(data) = frame.into_data() {
            received += data.len() as u64;
            file.write_all(&data).await?;
        }
    }
    file.sync_all().await?;
    let mut file = file.into_std().await;
    if received > 0 && !is_complete_pdf(&mut file)? {
        return Err(SaveError::Unusable("the upload is not a complete PDF"));
    }

    // Check again, now that the upload has arrived: another tab may have saved in the meantime.
    let mut last_saves = state.annotations.lock();
    let base = current(last_saves.get(&book.id))?;
    let source = match base {
        Some(base) if query.offset > 0 => base.source,
        _ => query.source.clone(),
    };
    // Whether nothing is left of the annotations
    let is_original = received == 0
        && state
            .original_pdf(book)
            .is_some_and(|pdf| pdf.size == query.offset && pdf.source == source);
    if is_original {
        state.annotations.remove(book)?;
    } else {
        state.annotations.replace(book, temp, &source)?;
    }
    if let (Some(tab), Some(pdf)) = (query.tab.clone(), state.readable_pdf(book)) {
        let (number, version) = (query.number, pdf.version);
        let save = LastSave {
            tab,
            number,
            version,
        };
        last_saves.insert(book.id, save);
    }
    Ok(())
}

fn is_complete_pdf(file: &mut std::fs::File) -> std::io::Result<bool> {
    let len = file.metadata()?.len();
    for (start, marker) in [(0, "%PDF-"), (len.saturating_sub(1024), "%%EOF")] {
        let mut part = Vec::new();
        file.seek(SeekFrom::Start(start))?;
        file.take(1024).read_to_end(&mut part)?;
        if !String::from_utf8_lossy(&part).contains(marker) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Discard the annotations. HTMX replaces the section of the page about them with the empty answer.
pub async fn discard(State(state): State<Arc<AppState>>, Path(book_id): Path<i64>) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let _guard = state.annotations.lock();
    match state.annotations.remove(book) {
        Ok(()) => StatusCode::OK.into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// Tell the reader which PDF of the book is the current one, so it notices changes made elsewhere.
pub async fn version(State(state): State<Arc<AppState>>, Path(book_id): Path<i64>) -> Response {
    let snap = state.catalog.snapshot();
    match snap.get_book(book_id) {
        Some(book) => current_version(&state, book).into_response(),
        None => (StatusCode::NOT_FOUND, "Book not found").into_response(),
    }
}

fn current_version(state: &AppState, book: &Book) -> Json<serde_json::Value> {
    Json(match state.readable_pdf(book) {
        Some(pdf) => serde_json::json!({
            "version": pdf.version,
            "annotated": pdf.annotated,
            "source": pdf.source,
        }),
        // It has to be converted again.
        None => serde_json::json!({
            "version": "",
            "annotated": false,
            "source": state.annotations.source_of(book),
        }),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use axum::body::{Body, Bytes};
    use axum::http::{Request, StatusCode};
    use http_body_util::{BodyExt, Full};

    use crate::test_support::{names_in, TestApp, SAMPLE_PDF};

    const NOTE: &[u8] = b"9 0 obj\n<< /Type /Annot >>\nendobj\n%%EOF\n";
    const LATE: &[u8] = b"%%EOF late";

    async fn pdf(app: &TestApp, book: i64) -> Vec<u8> {
        app.get(&format!("/books/{book}/file.pdf")).await.body
    }

    /// Whether the book's page says that its own file is another one now.
    async fn says_replaced(app: &TestApp, book: i64) -> bool {
        let page = app.get(&format!("/books/{book}")).await.text();
        assert!(page.contains("Discard Annotations"));
        page.contains("has been replaced")
    }

    fn write_original(app: &TestApp, content: &[u8]) {
        let path = "library/Jane Doe/Quantum Notes (1)/notes.pdf";
        std::fs::write(app.dir.join(path), content).unwrap();
    }

    #[tokio::test]
    async fn annotations_go_into_a_copy_and_can_be_discarded() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        let saved = reader.save(b"%%EOF first").await;
        assert_eq!(saved.status, StatusCode::OK);
        assert_eq!(saved.json()["annotated"], true);

        // The next save replaces what the first one added.
        assert_eq!(reader.save(NOTE).await.status, StatusCode::OK);
        let annotated = [SAMPLE_PDF, NOTE].concat();
        assert_eq!(pdf(&app, 1).await, annotated);

        let original = app.get("/books/1/download/PDF").await;
        assert_eq!(original.body, SAMPLE_PDF, "the library is unchanged");
        let copy = app.get("/books/1/annotated.pdf").await;
        assert_eq!(copy.body, annotated);
        assert!(copy
            .header("content-disposition")
            .unwrap()
            .starts_with("attachment; filename=\"Quantum Notes _annotated_.pdf\""));

        assert!(!says_replaced(&app, 1).await);
        let discarded = app.htmx("DELETE", "/api/books/1/annotated.pdf").await;
        assert_eq!(discarded.status, StatusCode::OK);
        assert_eq!(pdf(&app, 1).await, SAMPLE_PDF);
        assert!(!app.get("/books/1").await.text().contains("Annotations"));
    }

    #[tokio::test]
    async fn a_save_does_not_undo_one_from_another_tab() {
        let app = TestApp::new(&[]);
        let mut first = app.open(1).await;
        let mut second = app.open(1).await;
        let saved = first.save(NOTE).await;

        let late = second.save(LATE).await;
        assert_eq!(late.status, StatusCode::CONFLICT);
        assert_eq!(late.json(), saved.json(), "names the version to look at");
        assert_eq!(pdf(&app, 1).await, [SAMPLE_PDF, NOTE].concat());

        // The reader may still replace it, with a whole file, once the user has decided to.
        second.version = first.version;
        assert_eq!(second.save_all(LATE).await.status, StatusCode::OK);
        assert_eq!(pdf(&app, 1).await, [SAMPLE_PDF, LATE].concat());
    }

    #[tokio::test]
    async fn a_tab_can_go_on_when_the_answer_to_its_save_was_lost() {
        let app = TestApp::new(&[]);
        let mut tab = app.open(1).await;
        let mut other = app.open(1).await;
        let opened = tab.version.clone();
        assert_eq!(tab.save(b"%%EOF first").await.status, StatusCode::OK);
        tab.version = opened.clone();
        assert_eq!(other.save(LATE).await.status, StatusCode::CONFLICT);
        assert_eq!(tab.save(b"%%EOF second").await.status, StatusCode::OK);

        // A save that was on its way for longer than the one after it.
        tab.version = opened;
        tab.saves_sent = 0;
        let late = tab.save(b"%%EOF first").await;
        assert_eq!(late.status, StatusCode::CONFLICT);
        assert_eq!(pdf(&app, 1).await, [SAMPLE_PDF, b"%%EOF second"].concat());

        // Once someone else has changed the book, this tab is outdated like any other.
        tab.saves_sent = 2;
        app.htmx("DELETE", "/api/books/1/annotated.pdf").await;
        assert_eq!(other.save(LATE).await.status, StatusCode::OK);
        let outdated = tab.save(b"%%EOF third").await;
        assert_eq!(outdated.status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn a_refused_upload_is_read_all_the_same() {
        let app = TestApp::new(&[]);
        let read = Arc::new(AtomicBool::new(false));
        let reading = Arc::clone(&read);
        let body = Full::new(Bytes::from_static(NOTE)).map_frame(move |part| {
            reading.store(true, Ordering::Relaxed);
            part
        });
        let req = Request::put("/api/books/1/annotated.pdf?base=outdated");
        let refused = app.send(req.body(Body::new(body)).unwrap()).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert!(read.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn nothing_is_kept_once_every_annotation_is_removed() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        let opened = reader.version.clone();
        reader.save(NOTE).await;
        assert_eq!(reader.save(b"").await.json()["annotated"], false);
        assert_eq!(reader.version, opened);
        assert_eq!(names_in(&app.dir.join("data/annotated")), [""; 0]);
    }

    #[tokio::test]
    async fn an_unusable_upload_changes_nothing() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        let len = SAMPLE_PDF.len();
        for (offset, body) in [(len, &[b' '; 2000][..]), (len + 1, NOTE), (0, NOTE)] {
            let res = reader.send(offset, body).await;
            assert_eq!(res.status, StatusCode::BAD_REQUEST, "offset {offset}");
        }
        assert_eq!(pdf(&app, 1).await, SAMPLE_PDF);
        assert_eq!(names_in(&app.dir.join("data/annotated")), [""; 0]);
    }

    #[tokio::test]
    async fn a_converted_book_keeps_its_annotations_without_the_conversion() {
        let app = TestApp::new(&[]);
        app.get("/read/2").await;
        app.wait_until_converted(2).await;
        let mut reader = app.open(2).await;

        // The conversion is dropped from the cache while the book is open.
        std::fs::remove_file(app.dir.join("data/pdf-cache/2.pdf")).unwrap();
        let refused = reader.save(NOTE).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(refused.json()["version"], "");
        assert_eq!(refused.json()["source"], reader.source, "the same book");
        reader.version = String::new();
        assert_eq!(reader.save_all(NOTE).await.status, StatusCode::OK);

        assert!(app.get("/read/2").await.text().contains("pdfjs-frame"));
        assert_eq!(pdf(&app, 2).await, [SAMPLE_PDF, NOTE].concat());
        assert!(!says_replaced(&app, 2).await);
    }

    #[tokio::test]
    async fn tells_when_the_original_was_replaced() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        reader.save(NOTE).await;
        write_original(&app, b"%PDF-1.7 second edition");
        assert!(says_replaced(&app, 1).await);
        assert_eq!(pdf(&app, 1).await, [SAMPLE_PDF, NOTE].concat());

        // It stays that way when someone goes on annotating.
        let mut other = app.open(1).await;
        assert_eq!(other.source, reader.source, "made from the first edition");
        other.save(LATE).await;
        assert!(says_replaced(&app, 1).await);
        assert_eq!(pdf(&app, 1).await, [SAMPLE_PDF, NOTE, LATE].concat());
    }

    #[tokio::test]
    async fn a_new_edition_is_not_hidden_without_a_word() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        write_original(&app, b"%PDF-1.7 second edition\n%%EOF\n");
        let mut other = app.open(1).await;

        // The source is not the one that this reader knows, so it asks the user.
        let refused = reader.save(NOTE).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(refused.json()["source"], other.source);
        assert_ne!(other.source, reader.source);

        // The first edition with annotations takes the place of the second one with others.
        other.save(LATE).await;
        assert!(!says_replaced(&app, 1).await);
        reader.version = other.version;
        assert_eq!(reader.save_all(NOTE).await.status, StatusCode::OK);
        assert_eq!(pdf(&app, 1).await, [SAMPLE_PDF, NOTE].concat());
        assert!(says_replaced(&app, 1).await);
    }

    #[tokio::test]
    async fn a_missing_original_was_not_replaced() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        let library = app.dir.join("library");
        std::fs::rename(library.join("Jane Doe"), library.join("Doe")).unwrap();
        let refused = reader.save(NOTE).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert!(refused.json()["source"].is_null());
        reader.version = String::new();
        assert_eq!(reader.save_all(NOTE).await.status, StatusCode::OK);
        assert!(!says_replaced(&app, 1).await);
    }

    #[tokio::test]
    async fn browsers_never_show_an_outdated_pdf() {
        let app = TestApp::new(&[]);
        let reader = app.open(1).await;
        let cached = async |uri: &str| {
            let res = app.get(uri).await;
            res.header("cache-control").unwrap().to_owned()
        };
        let versioned = format!("/books/1/file.pdf?v={}", reader.version);
        assert!(cached(&versioned).await.contains("immutable"));
        assert_eq!(cached("/books/1/file.pdf").await, "private, no-cache");
        assert_eq!(cached("/read/1").await, "no-store");

        write_original(&app, b"%PDF-1.7 second edition");
        assert_eq!(app.get(&versioned).await.status, StatusCode::GONE);
        assert_eq!(cached(&versioned).await, "no-store");
    }

    #[tokio::test]
    async fn never_sends_parts_of_different_versions() {
        let app = TestApp::new(&[]);
        let part = async |version: &str| {
            let req = Request::get(format!("/books/1/file.pdf?v={version}"));
            let req = req.header("range", "bytes=20-29").body(Body::empty());
            let res = app.send(req.unwrap()).await;
            (res.status, res.body)
        };
        let sent = (StatusCode::PARTIAL_CONTENT, SAMPLE_PDF[20..30].to_vec());

        let mut reader = app.open(1).await;
        let original = reader.version.clone();
        assert_eq!(part(&original).await, sent);
        // Someone may still be loading the original.
        reader.save(LATE).await;
        assert_eq!(part(&original).await, sent);

        let first = reader.version.clone();
        assert_eq!(part(&first).await, sent);
        reader.save(NOTE).await;
        assert_eq!(part(&first).await.0, StatusCode::GONE);
        assert_eq!(part(&reader.version).await, sent);

        write_original(&app, b"%PDF-1.7 a second edition of these notes\n%%EOF\n");
        assert_eq!(part(&original).await.0, StatusCode::GONE);
        assert_eq!(part(&reader.version).await, sent);
    }
}
