use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use anyhow::Context;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tracing::{error, info};

use crate::annotations::{FileStamp, LastSave};
use crate::calibre::Book;
use crate::routes::AppState;

/// Room for the changes on top of the book itself. A save that sends the whole file (after a
/// conflict, or once a conversion was dropped from the cache) is the book plus its changes, so very
/// large books get a correspondingly larger limit.
const MAX_UPLOAD_BYTES: u64 = 1 << 30;

/// The limit while a book's conversion is missing, so that its size isn't known. Browsers can't
/// save larger PDFs (`BROWSER_SAVE_LIMIT_BYTES` in `annotations.js`).
const MAX_UPLOAD_BYTES_UNKNOWN_BOOK: u64 = 2 << 30;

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
    /// The Calibre UUID of the book that the reader opened. Refused if the ID now means another book.
    #[serde(default)]
    uuid: Option<String>,
    /// A random name for the browser tab that sends this, and how many saves it has sent.
    tab: Option<String>,
    #[serde(default)]
    number: u32,
}

#[derive(Deserialize)]
pub struct DiscardQuery {
    /// The version of the annotated copy that the page was showing.
    #[serde(default)]
    v: Option<String>,
    /// The UUID of the book that the page was showing.
    #[serde(default)]
    uuid: Option<String>,
}

#[derive(Deserialize)]
pub struct WriteBackQuery {
    /// The version of the annotated copy that the page was showing.
    #[serde(default)]
    v: Option<String>,
    /// The UUID of the book that the page was showing.
    #[serde(default)]
    uuid: Option<String>,
    /// When the annotated copy does not start with all of the library's present PDF, save a backup
    /// of the library's present PDF in `DATA_DIR/library-backups` before replacing it.
    #[serde(default)]
    keep_previous: bool,
}

enum SaveError {
    /// The PDF is no longer the version that the reader started from.
    Conflict,
    /// This book ID now belongs to a different book in the library.
    WrongBook,
    /// The upload is larger than the book plus `MAX_UPLOAD_BYTES`.
    TooLarge,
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
    let limit = upload_limit(&state, book);
    let mut body = Limited::new(body, limit);
    let saved = save_copy(&state, book, &query, &mut body).await;
    if saved.is_err() {
        read_to_end(&mut body).await;
    }
    match saved {
        Ok(()) => {
            info!(book_id, "saved annotations");
            current_version(&state, book).into_response()
        }
        Err(SaveError::Conflict | SaveError::WrongBook) => {
            (StatusCode::CONFLICT, current_version(&state, book)).into_response()
        }
        Err(SaveError::TooLarge) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the upload is larger than {}", crate::time_util::format_bytes(limit as u64)),
        )
            .into_response(),
        Err(SaveError::Unusable(reason)) => (StatusCode::BAD_REQUEST, reason).into_response(),
        Err(SaveError::Failed(err)) => {
            error!(book_id, error = %format!("{err:#}"), "cannot save annotations");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")).into_response()
        }
    }
}

/// Browsers miss an answer that comes while they are still sending, so read what is left.
async fn read_to_end(body: &mut Limited<Body>) {
    while let Some(frame) = body.frame().await {
        // Past its limit, `Limited` answers every further part with an error, but still reads it.
        if frame.is_err_and(|err| !err.is::<LengthLimitError>()) {
            break;
        }
    }
}

fn upload_limit(state: &AppState, book: &Book) -> usize {
    let limit = state
        .readable_pdf(book)
        .map_or(MAX_UPLOAD_BYTES_UNKNOWN_BOOK, |pdf| {
            pdf.size.saturating_add(MAX_UPLOAD_BYTES)
        });
    usize::try_from(limit).unwrap_or(usize::MAX)
}

async fn save_copy(
    state: &AppState,
    book: &Book,
    query: &SaveQuery,
    body: &mut Limited<Body>,
) -> Result<(), SaveError> {
    match &query.uuid {
        // Not a conflict: a page from before the update would answer that by sending the whole book
        // again and again.
        None => return Err(SaveError::Unusable("reload the page, Librarian was updated")),
        Some(uuid) if *uuid != book.uuid => return Err(SaveError::WrongBook),
        Some(_) => {}
    }
    let key = (book.id, book.uuid.clone());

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

    let base = current(state.annotations.lock().get(&key))?;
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
        let frame = frame.map_err(|err| {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                SaveError::TooLarge
            } else {
                SaveError::Unusable("the upload was interrupted")
            }
        })?;
        if let Ok(data) = frame.into_data() {
            received += data.len() as u64;
            file.write_all(&data).await?;
        }
    }
    // Flush surfaces any error from the last background write before sync_all discards it.
    file.flush().await?;
    file.sync_all().await?;
    let mut file = file.into_std().await;
    if received > 0 && !is_complete_pdf(&mut file)? {
        return Err(SaveError::Unusable("the upload is not a complete PDF"));
    }

    // Check again, now that the upload has arrived: another tab may have saved in the meantime.
    let mut last_saves = state.annotations.lock();
    let base = current(last_saves.get(&key))?;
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
        last_saves.insert(key, save);
    }
    Ok(())
}

pub fn is_complete_pdf(file: &mut std::fs::File) -> std::io::Result<bool> {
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
pub async fn discard(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<DiscardQuery>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    if query.uuid.as_deref().is_some_and(|u| u != book.uuid) {
        return (
            StatusCode::CONFLICT,
            "This is now a different book in the library. Reload the page.",
        )
            .into_response();
    }
    let mut last_saves = state.annotations.lock();
    let Some(copy) = state.annotations.copy_of(book) else {
        // Already discarded elsewhere.
        return StatusCode::OK.into_response();
    };
    if query.v.as_deref() != Some(copy.version.as_str()) {
        return (
            StatusCode::CONFLICT,
            "The annotations were changed somewhere else. Reload the page to see the current version.",
        )
            .into_response();
    }
    match state.annotations.remove(book) {
        Ok(()) => {
            last_saves.remove(&(book.id, book.uuid.clone()));
            StatusCode::OK.into_response()
        }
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

/// Whether the annotated copy starts with every byte of the book's PDF in the library. `None` if
/// there is no copy or no such PDF.
///
/// This reads both files, so the answer is kept until one of them changes.
pub async fn copy_starts_with_library_pdf(state: &Arc<AppState>, book: &Book) -> Option<bool> {
    let format = book.preferred_readable_format()?;
    if format.format != "PDF" {
        return None;
    }
    let target = book.resolve_format_path(&state.config.calibre_dir, format)?;
    let copy = state.annotations.copy_of(book)?;
    let stamp = file_stamp(&target).ok()?;
    let key = (book.id, book.uuid.clone());
    if let Some(known) = state.annotations.known_comparison(&key, &copy.version, stamp) {
        return Some(known);
    }
    let result = tokio::task::spawn_blocking(move || starts_with_file(&copy.path, &target))
        .await
        .ok()?
        .ok()?;
    state
        .annotations
        .remember_comparison(key, copy.version, stamp, result);
    Some(result)
}

/// Whether `copy` begins with every byte of `original`, so that replacing the original loses nothing.
fn starts_with_file(copy: &std::path::Path, original: &std::path::Path) -> std::io::Result<bool> {
    let mut copy = std::fs::File::open(copy)?;
    let mut original = std::fs::File::open(original)?;
    if copy.metadata()?.len() < original.metadata()?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = original.read(&mut a)?;
        if n == 0 {
            return Ok(true);
        }
        copy.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

fn file_stamp(path: &std::path::Path) -> std::io::Result<FileStamp> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.modified()?, meta.len()))
}

/// Write the annotated copy over the book's PDF in the library. Only on request, only when enabled.
///
/// If the copy starts with every byte of the library's present PDF, replacing it loses nothing.
/// Otherwise (for example, another device wrote back different annotations, or the book was
/// replaced with a new edition), a plain request is refused with `409`; when `keep_previous=true`,
/// Librarian first saves a synced backup of the library's present PDF in `DATA_DIR/library-backups`.
pub async fn write_back(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<WriteBackQuery>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    if !state.config.annotation_write_back {
        return (
            StatusCode::FORBIDDEN,
            "Writing into the library is turned off (ANNOTATION_WRITE_BACK).",
        )
            .into_response();
    }
    if query.uuid.as_deref() != Some(book.uuid.as_str()) {
        return (
            StatusCode::CONFLICT,
            "This is now a different book in the library. Reload the page.",
        )
            .into_response();
    }
    if book.is_local() {
        return (StatusCode::CONFLICT, "This book is not in the Calibre library.").into_response();
    }
    let Some(format) = book.preferred_readable_format() else {
        return (StatusCode::CONFLICT, "This book has no readable format.").into_response();
    };
    if format.format != "PDF" {
        return (
            StatusCode::CONFLICT,
            "Only books whose own file is a PDF can get their annotations written back.",
        )
            .into_response();
    }
    let Some(target) = book.resolve_format_path(&state.config.calibre_dir, format) else {
        return (StatusCode::CONFLICT, "The book's PDF is missing in the library.").into_response();
    };

    let book_owned = book.clone();
    let state_owned = Arc::clone(&state);
    let written = tokio::task::spawn_blocking(move || {
        replace_in_library(&state_owned, &book_owned, &query, &target)
    })
    .await;

    match written {
        Ok(Ok(WriteBackStatus::Written)) => [("HX-Refresh", "true")].into_response(),
        Ok(Ok(WriteBackStatus::NoCopy)) => (
            StatusCode::CONFLICT,
            "There are no annotations to write back any more.",
        )
            .into_response(),
        Ok(Ok(WriteBackStatus::StaleVersion)) => (
            StatusCode::CONFLICT,
            "The annotations were changed somewhere else. Reload the page to see the current version.",
        )
            .into_response(),
        Ok(Ok(WriteBackStatus::Changed)) => (
            StatusCode::CONFLICT,
            "The library's PDF has changed and is not contained in this annotated copy. Reload \
             the page to review before replacing it.",
        )
            .into_response(),
        Ok(Err(err)) => {
            error!(book_id, error = %format!("{err:#}"), "cannot write annotations into the library");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Not written: {err:#}")).into_response()
        }
        Err(err) => {
            error!(book_id, error = %err, "write-back task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Write-back failed").into_response()
        }
    }
}

enum WriteBackStatus {
    Written,
    NoCopy,
    StaleVersion,
    Changed,
}

/// Replace the book's PDF in the library, `target`, with the annotated copy.
///
/// Comparing and copying whole books takes a while, so that happens before taking the lock that
/// every save needs. Under the lock, it only checks that both files are still the same ones.
fn replace_in_library(
    state: &AppState,
    book: &Book,
    query: &WriteBackQuery,
    target: &std::path::Path,
) -> anyhow::Result<WriteBackStatus> {
    let annotations = &state.annotations;
    let find_copy = || match annotations.copy_of(book) {
        None => Err(WriteBackStatus::NoCopy),
        Some(copy) if query.v.as_deref() != Some(copy.version.as_str()) => {
            Err(WriteBackStatus::StaleVersion)
        }
        Some(copy) => Ok(copy),
    };
    let copy = match find_copy() {
        Ok(copy) => copy,
        Err(status) => return Ok(status),
    };
    let stamp = file_stamp(target)?;
    let lossless = starts_with_file(&copy.path, target)?;
    if !lossless && !query.keep_previous {
        return Ok(WriteBackStatus::Changed);
    }

    // First the file in the library, so that no backup is made if it can't be written.
    let new_file = annotations
        .new_library_file(target)
        .context("cannot write into the library folder")?;
    std::fs::copy(&copy.path, new_file.path())
        .context("cannot copy the annotated PDF into the library")?;
    std::fs::File::open(new_file.path())?.sync_all()?;
    let backup = if lossless {
        None
    } else {
        let backup = annotations.prepare_backup(target);
        Some(backup.context("cannot save a backup of the library's present PDF")?)
    };

    let mut last_saves = annotations.lock();
    if let Err(status) = find_copy() {
        return Ok(status);
    }
    // A sync client or another device may have replaced the library's file in the meantime.
    if file_stamp(target)? != stamp {
        return Ok(WriteBackStatus::Changed);
    }
    let backup = backup
        .map(|file| annotations.keep_backup(book, file))
        .transpose()
        .context("cannot save a backup of the library's present PDF")?;
    if let Err(err) = std::fs::rename(new_file.path(), target) {
        if let Some(name) = &backup {
            annotations.remove_backup(name);
        }
        return Err(err).context("cannot replace the library's PDF");
    }
    let dir = target.parent().context("the book has no folder")?;
    std::fs::File::open(dir)?.sync_all()?;

    if let Err(err) = annotations.remove(book) {
        error!(book_id = book.id, error = %format!("{err:#}"), "wrote back, but cannot remove the copy");
    }
    last_saves.remove(&(book.id, book.uuid.clone()));
    info!(
        book_id = book.id,
        path = %target.display(),
        backup = backup.as_deref().unwrap_or("none"),
        "wrote annotations into the library"
    );
    Ok(WriteBackStatus::Written)
}

fn current_version(state: &AppState, book: &Book) -> Json<serde_json::Value> {
    Json(match state.readable_pdf(book) {
        Some(pdf) => serde_json::json!({
            "version": pdf.version,
            "annotated": pdf.annotated,
            "source": pdf.source,
            "uuid": book.uuid,
        }),
        // It has to be converted again.
        None => serde_json::json!({
            "version": "",
            "annotated": false,
            "source": state.annotations.source_of(book),
            "uuid": book.uuid,
        }),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use axum::body::{Body, Bytes};
    use axum::http::{Request, StatusCode};
    use http_body_util::{BodyExt, Full, Limited};
    use rusqlite::Connection;
    use tokio::io::AsyncWriteExt;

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

    async fn discard_url(app: &TestApp, book: i64) -> String {
        let page = app.get(&format!("/books/{book}")).await.text();
        let url = page
            .split("hx-delete=\"")
            .skip(1)
            .map(|s| s.split('"').next().unwrap())
            .find(|url| url.contains("annotated.pdf"))
            .unwrap();
        url.replace("&amp;", "&")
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
        let url = discard_url(&app, 1).await;
        let discarded = app.htmx("DELETE", &url).await;
        assert_eq!(discarded.status, StatusCode::OK);
        assert_eq!(pdf(&app, 1).await, SAMPLE_PDF);
        assert!(!app.get("/books/1").await.text().contains("Annotations"));
    }

    #[tokio::test]
    async fn discard_on_an_outdated_page_does_not_discard_newer_annotations() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        reader.save(b"%%EOF first").await;
        let stale_discard = discard_url(&app, 1).await;

        // Another device saves newer annotations.
        assert_eq!(reader.save(NOTE).await.status, StatusCode::OK);
        let refused = app.htmx("DELETE", &stale_discard).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(pdf(&app, 1).await, [SAMPLE_PDF, NOTE].concat());

        // Missing version is also refused while a copy exists.
        let missing = app.htmx("DELETE", "/api/books/1/annotated.pdf").await;
        assert_eq!(missing.status, StatusCode::CONFLICT);

        // Reloading gets the current version and succeeds.
        let fresh_discard = discard_url(&app, 1).await;
        assert_eq!(
            app.htmx("DELETE", &fresh_discard).await.status,
            StatusCode::OK
        );
        assert_eq!(pdf(&app, 1).await, SAMPLE_PDF);
    }

    #[tokio::test]
    async fn save_is_refused_if_book_id_now_means_another_book() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        Connection::open(app.dir.join("library/metadata.db"))
            .unwrap()
            .execute("UPDATE books SET uuid = 'uuid-other' WHERE id = 1", [])
            .unwrap();
        app.state.catalog.reload();

        let refused = reader.save(NOTE).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(refused.json()["uuid"], "uuid-other");
        assert_eq!(names_in(&app.dir.join("data/annotated")), [""; 0]);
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
        let url = discard_url(&app, 1).await;
        app.htmx("DELETE", &url).await;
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
        let req = Request::put("/api/books/1/annotated.pdf?base=outdated&uuid=uuid-1");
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
    async fn a_tab_can_go_on_when_the_answer_to_removing_everything_was_lost() {
        let app = TestApp::new(&[]);
        let mut tab = app.open(1).await;
        let opened = tab.version.clone();
        tab.save(NOTE).await;
        let annotated = tab.version.clone();
        tab.save(b"").await;

        tab.version = annotated;
        assert_eq!(tab.save(b"").await.status, StatusCode::OK);
        assert_eq!(tab.version, opened);

        // The first save arrives again, too late: the annotation stays removed.
        tab.saves_sent = 0;
        assert_eq!(tab.save(NOTE).await.status, StatusCode::CONFLICT);
        assert_eq!(pdf(&app, 1).await, SAMPLE_PDF);
    }

    /// Pages from before saves had a UUID answer a conflict by sending the whole book at once.
    #[tokio::test]
    async fn a_page_from_before_the_update_is_not_told_about_a_conflict() {
        let app = TestApp::new(&[]);
        let version = app.open(1).await.version;
        let uri = format!("/api/books/1/annotated.pdf?base={version}&offset=0");
        let req = Request::put(uri).body(Body::from([SAMPLE_PDF, NOTE].concat()));
        let refused = app.send(req.unwrap()).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST);
        assert!(refused.text().contains("reload the page"));
        assert_eq!(pdf(&app, 1).await, SAMPLE_PDF);
    }

    #[tokio::test]
    async fn an_upload_past_the_limit_is_read_to_its_end() {
        let (mut browser, upload) = tokio::io::duplex(10);
        let stream = tokio_util::io::ReaderStream::with_capacity(upload, 10);
        let mut body = Limited::new(Body::from_stream(stream), 25);
        let sending = tokio::spawn(async move { browser.write_all(&[0; 1000]).await });
        super::read_to_end(&mut body).await;
        assert!(sending.await.unwrap().is_ok(), "all of it was accepted");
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

    async fn write_back_url(app: &TestApp, book: i64) -> Option<String> {
        let page = app.get(&format!("/books/{book}")).await.text();
        page.split("hx-post=\"")
            .skip(1)
            .map(|s| s.split('"').next().unwrap())
            .find(|url| url.contains("write-back"))
            .map(|url| url.replace("&amp;", "&"))
    }

    #[tokio::test]
    async fn write_back_is_off_by_default() {
        let app = TestApp::new(&[]);
        let mut reader = app.open(1).await;
        reader.save(NOTE).await;

        assert!(write_back_url(&app, 1).await.is_none());
        let url = format!(
            "/api/books/1/annotated.pdf/write-back?v={}&uuid=uuid-1",
            reader.version
        );
        let res = app.htmx("POST", &url).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN);
        assert_eq!(app.get("/books/1/download/PDF").await.body, SAMPLE_PDF);
    }

    #[tokio::test]
    async fn write_back_replaces_library_pdf_when_copy_starts_with_it() {
        let app = TestApp::new(&[("ANNOTATION_WRITE_BACK", "true")]);
        let mut reader = app.open(1).await;
        reader.save(NOTE).await;

        let url = write_back_url(&app, 1).await.unwrap();
        assert!(!url.contains("keep_previous"));

        // Stale version is refused.
        let stale = "/api/books/1/annotated.pdf/write-back?v=old&uuid=uuid-1";
        assert_eq!(app.htmx("POST", stale).await.status, StatusCode::CONFLICT);

        // Wrong UUID is refused.
        let wrong_uuid = format!(
            "/api/books/1/annotated.pdf/write-back?v={}&uuid=other",
            reader.version
        );
        assert_eq!(
            app.htmx("POST", &wrong_uuid).await.status,
            StatusCode::CONFLICT
        );

        let written = app.htmx("POST", &url).await;
        assert_eq!(written.status, StatusCode::OK);
        assert_eq!(written.header("hx-refresh"), Some("true"));

        let expected = [SAMPLE_PDF, NOTE].concat();
        assert_eq!(app.get("/books/1/download/PDF").await.body, expected);
        assert_eq!(pdf(&app, 1).await, expected);
        assert_eq!(names_in(&app.dir.join("data/annotated")), [""; 0]);
        assert_eq!(names_in(&app.dir.join("data/library-backups")), [""; 0]);
    }

    #[tokio::test]
    async fn write_back_never_destroys_another_devices_annotations() {
        let app = TestApp::new(&[("ANNOTATION_WRITE_BACK", "true")]);
        let mut device_a = app.open(1).await;
        let mut device_b = app.open(1).await;

        // Device A annotates and writes back to the library.
        device_a.save(NOTE).await;
        let url_a = write_back_url(&app, 1).await.unwrap();
        assert_eq!(app.htmx("POST", &url_a).await.status, StatusCode::OK);
        let after_a = [SAMPLE_PDF, NOTE].concat();
        assert_eq!(app.get("/books/1/download/PDF").await.body, after_a);

        // Device B had the original open, tries to save -> 409 conflict, then chooses "Keep mine".
        let conflict = device_b.save(LATE).await;
        assert_eq!(conflict.status, StatusCode::CONFLICT);
        device_b.version = conflict.json()["version"].as_str().unwrap().to_owned();
        assert_eq!(device_b.save_all(LATE).await.status, StatusCode::OK);

        // Plain write-back MUST be refused because Device B's copy doesn't start with Device A's PDF.
        let plain_url = format!(
            "/api/books/1/annotated.pdf/write-back?v={}&uuid=uuid-1",
            device_b.version
        );
        assert_eq!(
            app.htmx("POST", &plain_url).await.status,
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.get("/books/1/download/PDF").await.body,
            after_a,
            "Device A's annotations in the library are untouched"
        );

        // The detail page offers "Write Back & Keep Previous PDF" (with keep_previous=true).
        let backup_url = write_back_url(&app, 1).await.unwrap();
        assert!(backup_url.contains("keep_previous=true"));
        let res = app.htmx("POST", &backup_url).await;
        assert_eq!(res.status, StatusCode::OK);

        // Library now has Device B's PDF, AND Device A's PDF is preserved and downloadable.
        assert_eq!(
            app.get("/books/1/download/PDF").await.body,
            [SAMPLE_PDF, LATE].concat()
        );
        let backups = names_in(&app.dir.join("data/library-backups"));
        assert_eq!(backups.len(), 1);
        let download = app.get(&format!("/books/1/backups/{}", backups[0])).await;
        assert_eq!(download.status, StatusCode::OK);
        assert_eq!(download.body, after_a, "Device A's PDF was preserved");

        // Detail page links to the preserved previous PDF.
        let detail = app.get("/books/1").await.text();
        assert!(detail.contains("Previous Library PDFs"));
        assert!(detail.contains(&format!("/books/1/backups/{}", backups[0])));
    }

    #[tokio::test]
    async fn a_failed_write_back_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;

        let app = TestApp::new(&[("ANNOTATION_WRITE_BACK", "true")]);
        let mut reader = app.open(1).await;
        reader.save(NOTE).await;
        write_original(&app, b"%PDF-1.7 second edition");
        let url = write_back_url(&app, 1).await.unwrap();
        assert!(url.contains("keep_previous=true"));

        let folder = app.dir.join("library/Jane Doe/Quantum Notes (1)");
        let allow = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&folder, mode).unwrap();
        };
        allow(0o555);
        let is_root = std::fs::write(folder.join("probe"), "").is_ok();
        let res = app.htmx("POST", &url).await;
        allow(0o755);
        if is_root {
            return; // may write everywhere
        }
        assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(names_in(&folder), ["notes.pdf"]);
        for dir in ["data/library-backups", "data/pending-write-backs"] {
            assert_eq!(names_in(&app.dir.join(dir)), [""; 0], "{dir}");
        }

        // It works once the folder can be written.
        assert_eq!(app.htmx("POST", &url).await.status, StatusCode::OK);
        assert_eq!(names_in(&folder), ["notes.pdf"]);
        assert_eq!(names_in(&app.dir.join("data/library-backups")).len(), 1);
        assert_eq!(names_in(&app.dir.join("data/pending-write-backs")), [""; 0]);
    }

    #[tokio::test]
    async fn write_back_is_only_for_books_of_the_library() {
        let app = TestApp::new(&[("ANNOTATION_WRITE_BACK", "true")]);
        let add = Request::post("/api/books?filename=added.pdf");
        let added = app.send(add.body(Body::from(SAMPLE_PDF)).unwrap()).await;
        let (id, uuid) = (added.json()["id"].as_i64().unwrap(), added.json()["uuid"].clone());
        app.open(id).await.save(NOTE).await;

        assert!(write_back_url(&app, id).await.is_none());
        let url = format!("/api/books/{id}/annotated.pdf/write-back?uuid={}", uuid.as_str().unwrap());
        assert_eq!(app.htmx("POST", &url).await.status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn write_back_is_refused_for_non_pdf_books() {
        let app = TestApp::new(&[("ANNOTATION_WRITE_BACK", "true")]);
        app.get("/read/2").await;
        app.wait_until_converted(2).await;
        let mut reader = app.open(2).await;
        reader.save(NOTE).await;

        assert!(write_back_url(&app, 2).await.is_none());
        let url = format!(
            "/api/books/2/annotated.pdf/write-back?v={}&uuid=uuid-2",
            reader.version
        );
        assert_eq!(app.htmx("POST", &url).await.status, StatusCode::CONFLICT);
    }
}
