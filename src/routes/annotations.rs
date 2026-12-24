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
    /// Which version of the book's own file the reader has opened.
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
    current(last_saves.get(&book.id))?;
    if received == 0 && is_original(state, book, query.offset) {
        state.annotations.remove(book)?;
    } else {
        state.annotations.replace(book, temp, &query.source)?;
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

/// Whether the first `len` bytes of the book's PDF are the whole original, so that nothing is left of
/// its annotations.
fn is_original(state: &AppState, book: &Book, len: u64) -> bool {
    let original = state.converter.ready_pdf_path(book);
    let size = original.and_then(|path| std::fs::metadata(path).ok());
    size.is_some_and(|meta| meta.len() == len) && !state.annotations.original_changed(book)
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

/// Tell the reader which version of the PDF is current, so it notices changes made elsewhere.
pub async fn version(State(state): State<Arc<AppState>>, Path(book_id): Path<i64>) -> Response {
    let snap = state.catalog.snapshot();
    match snap.get_book(book_id) {
        Some(book) => current_version(&state, book).into_response(),
        None => (StatusCode::NOT_FOUND, "Book not found").into_response(),
    }
}

fn current_version(state: &AppState, book: &Book) -> Json<serde_json::Value> {
    let pdf = state.readable_pdf(book);
    Json(serde_json::json!({
        "version": pdf.as_ref().map_or("", |pdf| &pdf.version),
        "annotated": pdf.is_some_and(|pdf| pdf.annotated),
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use axum::body::{Body, Bytes};
    use axum::http::{Request, StatusCode};
    use http_body_util::{BodyExt, Full};

    use crate::test_support::{names_in, TestApp, TestResponse, SAMPLE_PDF};

    const NOTE: &[u8] = b"9 0 obj\n<< /Type /Annot >>\nendobj\n%%EOF\n";
    const SAMPLE_LEN: usize = SAMPLE_PDF.len();

    fn attribute(html: &str, name: &str) -> String {
        let (_, value) = html.split_once(&format!("{name}=\"")).unwrap();
        value.split_once('"').unwrap().0.to_owned()
    }

    async fn version_in_reader(app: &TestApp, book: i64) -> String {
        let page = app.get(&format!("/read/{book}")).await.text();
        attribute(&page, "data-pdf-version")
    }

    /// Save like the reader does, and return the answer.
    async fn save(
        app: &TestApp,
        book: i64,
        base: &str,
        offset: usize,
        body: &[u8],
    ) -> TestResponse {
        let page = app.get(&format!("/read/{book}")).await.text();
        let source = attribute(&page, "data-pdf-source");
        let url =
            format!("/api/books/{book}/annotated.pdf?base={base}&offset={offset}&source={source}");
        app.send(Request::put(url).body(Body::from(body.to_vec())).unwrap())
            .await
    }

    #[tokio::test]
    async fn annotations_go_into_a_copy_and_can_be_discarded() {
        let app = TestApp::new(&[]);
        let version = version_in_reader(&app, 1).await;
        let saved = save(&app, 1, &version, SAMPLE_LEN, b"%%EOF first").await;
        assert_eq!(saved.status, StatusCode::OK);
        assert_eq!(saved.json()["annotated"], true);

        // The next save replaces what the first one added.
        let version = saved.json()["version"].as_str().unwrap().to_owned();
        let saved = save(&app, 1, &version, SAMPLE_LEN, NOTE).await;
        assert_eq!(saved.status, StatusCode::OK);
        let annotated = [SAMPLE_PDF, NOTE].concat();
        assert_eq!(app.get("/books/1/file.pdf").await.body, annotated);

        let original = app.get("/books/1/download/PDF").await;
        assert_eq!(original.body, SAMPLE_PDF, "the library is unchanged");
        let copy = app.get("/books/1/annotated.pdf").await;
        assert_eq!(copy.body, annotated);
        assert!(copy
            .header("content-disposition")
            .unwrap()
            .starts_with("attachment; filename=\"Quantum Notes _annotated_.pdf\""));

        let book = app.get("/books/1").await.text();
        assert!(book.contains("Discard Annotations"));
        assert!(!book.contains("has been replaced"));
        let discarded = app.htmx("DELETE", "/api/books/1/annotated.pdf").await;
        assert_eq!(discarded.status, StatusCode::OK);
        assert_eq!(app.get("/books/1/file.pdf").await.body, SAMPLE_PDF);
        assert!(!app.get("/books/1").await.text().contains("Annotations"));
    }

    #[tokio::test]
    async fn a_save_does_not_undo_one_from_another_tab() {
        let app = TestApp::new(&[]);
        let opened = version_in_reader(&app, 1).await;
        let first = save(&app, 1, &opened, SAMPLE_LEN, NOTE).await;

        let late = save(&app, 1, &opened, SAMPLE_LEN, b"%%EOF late").await;
        assert_eq!(late.status, StatusCode::CONFLICT);
        assert_eq!(late.json(), first.json(), "names the version to look at");
        let kept = app.get("/books/1/file.pdf").await.body;
        assert_eq!(kept, [SAMPLE_PDF, NOTE].concat());

        // The reader may still replace it, with a whole file, once the user has decided to.
        let current = late.json()["version"].as_str().unwrap().to_owned();
        let mine = [SAMPLE_PDF, b"%%EOF late"].concat();
        let replaced = save(&app, 1, &current, 0, &mine).await;
        assert_eq!(replaced.status, StatusCode::OK);
        assert_eq!(app.get("/books/1/file.pdf").await.body, mine);
    }

    #[tokio::test]
    async fn a_tab_can_go_on_when_the_answer_to_its_save_was_lost() {
        let app = TestApp::new(&[]);
        let opened = version_in_reader(&app, 1).await;
        let save = async |tab: &str, number: u32, body: &[u8]| {
            let base = format!("{opened}&tab={tab}&number={number}");
            save(&app, 1, &base, SAMPLE_LEN, body).await.status
        };
        assert_eq!(save("a", 1, b"%%EOF first").await, StatusCode::OK);
        assert_eq!(save("b", 1, b"%%EOF other").await, StatusCode::CONFLICT);
        assert_eq!(save("a", 3, b"%%EOF third").await, StatusCode::OK);
        // This one was on its way for longer than the one after it.
        assert_eq!(save("a", 2, b"%%EOF second").await, StatusCode::CONFLICT);
        let kept = app.get("/books/1/file.pdf").await.body;
        assert_eq!(kept, [SAMPLE_PDF, b"%%EOF third"].concat());

        // Once someone else has changed the book, it counts as outdated.
        app.htmx("DELETE", "/api/books/1/annotated.pdf").await;
        assert_eq!(save("b", 2, b"%%EOF other").await, StatusCode::OK);
        assert_eq!(save("a", 4, b"%%EOF fourth").await, StatusCode::CONFLICT);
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
        let opened = version_in_reader(&app, 1).await;
        let saved = save(&app, 1, &opened, SAMPLE_LEN, NOTE).await.json();
        let version = saved["version"].as_str().unwrap();
        let undone = save(&app, 1, version, SAMPLE_LEN, b"").await.json();
        assert_eq!(undone["annotated"], false);
        assert_eq!(undone["version"], opened.as_str());
        assert_eq!(names_in(&app.dir.join("data/annotated")), [""; 0]);
    }

    #[tokio::test]
    async fn an_unusable_upload_changes_nothing() {
        let app = TestApp::new(&[]);
        let version = version_in_reader(&app, 1).await;
        for (offset, body) in [
            (SAMPLE_LEN, vec![b' '; 2000]),
            (SAMPLE_LEN + 1, NOTE.to_vec()),
            (0, NOTE.to_vec()),
        ] {
            let res = save(&app, 1, &version, offset, &body).await;
            assert_eq!(res.status, StatusCode::BAD_REQUEST, "offset {offset}");
        }
        assert_eq!(app.get("/books/1/file.pdf").await.body, SAMPLE_PDF);
        assert_eq!(names_in(&app.dir.join("data/annotated")), [""; 0]);
    }

    #[tokio::test]
    async fn a_converted_book_keeps_its_annotations_without_the_conversion() {
        let app = TestApp::new(&[]);
        app.get("/read/2").await;
        app.wait_until_converted(2).await;
        let page = app.get("/read/2").await.text();
        let source = attribute(&page, "data-pdf-source");

        // The conversion is dropped from the cache while the book is open.
        std::fs::remove_file(app.dir.join("data/pdf-cache/2.pdf")).unwrap();
        let mine = [SAMPLE_PDF, NOTE].concat();
        let url = format!("/api/books/2/annotated.pdf?base=&source={source}");
        let req = Request::put(url).body(Body::from(mine.clone())).unwrap();
        assert_eq!(app.send(req).await.status, StatusCode::OK);

        assert!(app.get("/read/2").await.text().contains("pdfjs-frame"));
        assert_eq!(app.get("/books/2/file.pdf").await.body, mine);
        let book = app.get("/books/2").await.text();
        assert!(!book.contains("has been replaced"));
    }

    #[tokio::test]
    async fn tells_when_the_original_was_replaced() {
        let app = TestApp::new(&[]);
        let version = version_in_reader(&app, 1).await;
        save(&app, 1, &version, SAMPLE_LEN, NOTE).await;
        let original = "library/Jane Doe/Quantum Notes (1)/notes.pdf";
        std::fs::write(app.dir.join(original), b"%PDF-1.7 second edition").unwrap();

        assert!(app
            .get("/books/1")
            .await
            .text()
            .contains("has been replaced"));
        let copy = app.get("/books/1/file.pdf").await.body;
        assert_eq!(copy, [SAMPLE_PDF, NOTE].concat());
    }

    #[tokio::test]
    async fn browsers_never_show_an_outdated_pdf() {
        let app = TestApp::new(&[]);
        let version = version_in_reader(&app, 1).await;
        let cached = |uri: String| {
            let app = &app;
            async move {
                let res = app.get(&uri).await;
                res.header("cache-control").unwrap().to_owned()
            }
        };
        let versioned = format!("/books/1/file.pdf?v={version}");
        assert!(cached(versioned.clone()).await.contains("immutable"));
        assert_eq!(
            cached("/books/1/file.pdf".into()).await,
            "private, no-cache"
        );
        assert_eq!(cached("/read/1".into()).await, "no-store");

        save(&app, 1, &version, SAMPLE_LEN, NOTE).await;
        assert_eq!(cached(versioned).await, "private, no-cache");
    }
}
