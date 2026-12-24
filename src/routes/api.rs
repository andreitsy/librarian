use std::collections::BTreeMap;
use std::sync::Arc;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::routes::pages::render_template;
use crate::routes::AppState;
use crate::time_util::format_bytes;

#[derive(Serialize)]
pub struct StatusResponse {
    pub status: &'static str,
    pub version: &'static str,
    pub calibre_readable: bool,
    pub catalog_loaded_at: String,
    pub books_total: usize,
    pub formats: BTreeMap<String, usize>,
    pub in_progress_count: usize,
    pub favorites_count: usize,
    pub cached_pdfs: usize,
    pub cache_bytes: u64,
    pub cache_human: String,
    pub active_conversions: usize,
    pub max_concurrent_conversions: usize,
    pub pdfjs_available: bool,
}

#[derive(Deserialize)]
pub struct ProgressUpdate {
    pub current_page: i64,
    pub total_pages: Option<i64>,
    pub zoom: Option<String>,
    pub is_finished: Option<bool>,
    #[serde(default)]
    pub book_uuid: Option<String>,
}

#[derive(Deserialize)]
pub struct BookmarkCreate {
    pub page: i64,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub book_uuid: Option<String>,
}

pub async fn healthz() -> &'static str {
    "ok\n"
}

pub async fn api_status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    let snap = state.catalog.snapshot();
    let (in_progress_count, favorites_count, cache_stats) =
        state.state.stats(&snap).unwrap_or_default();
    let pdfjs_available = state.config.pdfjs_dir.join("web/viewer.html").is_file();
    let active_conversions = state.converter.active_count();

    Json(StatusResponse {
        status: if snap.readable { "running" } else { "degraded" },
        version: env!("CARGO_PKG_VERSION"),
        calibre_readable: snap.readable,
        catalog_loaded_at: snap.loaded_at.clone(),
        books_total: snap.books.len(),
        formats: snap.formats.clone(),
        in_progress_count,
        favorites_count,
        cached_pdfs: cache_stats.cached_pdfs,
        cache_bytes: cache_stats.cache_bytes,
        cache_human: format_bytes(cache_stats.cache_bytes),
        active_conversions,
        max_concurrent_conversions: state.config.max_concurrent_conversions,
        pdfjs_available,
    })
}

pub async fn get_progress(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    match state.state.get_progress(book_id, &book.uuid) {
        Ok(Some(progress)) => Json(progress).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "no progress"})),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn put_progress(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<ProgressUpdate>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    if payload.book_uuid.as_deref().is_some_and(|u| u != book.uuid) {
        return (StatusCode::CONFLICT, "Book UUID mismatch").into_response();
    }

    match state.state.upsert_progress(
        book_id,
        &book.uuid,
        payload.current_page,
        payload.total_pages,
        payload.zoom.as_deref(),
        payload.is_finished,
    ) {
        Ok(progress) => Json(progress).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Template)]
#[template(
    source = r#"{% import "macros.html" as ui %}{% call ui::finished_control(base_path, id, is_finished) %}"#,
    ext = "html"
)]
struct FinishedControl<'a> {
    base_path: &'a str,
    id: i64,
    is_finished: bool,
}

pub async fn toggle_finished(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    match state.state.toggle_finished(book_id, &book.uuid) {
        Ok(is_finished) => render_template(FinishedControl {
            base_path: &state.config.base_path,
            id: book_id,
            is_finished,
        }),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn list_bookmarks(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    match state.state.list_bookmarks(book_id, &book.uuid) {
        Ok(items) => Json(items).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn add_bookmark(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<BookmarkCreate>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    if payload.book_uuid.as_deref().is_some_and(|u| u != book.uuid) {
        return (StatusCode::CONFLICT, "Book UUID mismatch").into_response();
    }
    match state
        .state
        .add_bookmark(book_id, &book.uuid, payload.page, &payload.label)
    {
        Ok(bm) => (StatusCode::CREATED, Json(bm)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn delete_bookmark(
    State(state): State<Arc<AppState>>,
    Path(bookmark_id): Path<i64>,
) -> Response {
    match state.state.delete_bookmark(bookmark_id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Default, Deserialize)]
pub struct FavoriteQuery {
    #[serde(default)]
    pub variant: String,
}

#[derive(Template)]
#[template(
    source = r#"{% import "macros.html" as ui %}{% call ui::favorite_button(base_path, id, is_favorite, variant) %}"#,
    ext = "html"
)]
struct FavoriteButton<'a> {
    base_path: &'a str,
    id: i64,
    is_favorite: bool,
    variant: &'a str,
}

pub async fn toggle_favorite(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<FavoriteQuery>,
    headers: HeaderMap,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let is_favorite = match state.state.toggle_favorite(book_id, &book.uuid) {
        Ok(v) => v,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    if headers.contains_key("hx-request") {
        return render_template(FavoriteButton {
            base_path: &state.config.base_path,
            id: book_id,
            is_favorite,
            variant: &query.variant,
        });
    }

    Json(serde_json::json!({ "book_id": book_id, "favorite": is_favorite })).into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use rusqlite::Connection;

    use crate::test_support::TestApp;

    #[tokio::test]
    async fn a_finished_book_can_go_back_to_continue_reading() {
        let app = TestApp::new(&[]);
        let last_page = r#"{"current_page": 9, "total_pages": 9}"#;
        app.send_json("PUT", "/api/books/1/progress", last_page)
            .await;
        let shelf = "Continue Reading";
        assert!(!app.get("/").await.text().contains(shelf));
        let book = app.get("/books/1").await.text();
        assert!(book.contains("Mark as unfinished"));

        let button = app.send_json("POST", "/api/books/1/finished", "").await;
        assert!(button.text().contains("Mark as finished"));
        assert!(app.get("/").await.text().contains(shelf));
    }

    #[tokio::test]
    async fn favorite_button_keeps_its_place_on_each_page() {
        let app = TestApp::new(&[]);
        for (page, class) in [
            ("/", "fav-btn"),
            ("/books/1", "fav-btn fav-btn-wide"),
            ("/read/1", "fav-btn reader-fav"),
        ] {
            let html = app.get(page).await.text();
            let mut buttons = html.split("<button");
            let button = buttons.find(|b| b.contains("/favorite")).unwrap();
            assert!(button.contains(&format!("class=\"{class}\"")), "{page}");

            // Click it twice, following the address in the markup, as HTMX would.
            let url = button.split("hx-post=\"").nth(1).unwrap();
            let url = url.split('"').next().unwrap();
            let on = app.htmx("POST", url).await.text();
            assert!(on.contains(&format!("class=\"{class} is-fav\"")), "{page}");
            let off = app.htmx("POST", url).await.text();
            assert!(off.contains(&format!("class=\"{class}\"")), "{page}");
        }
    }

    #[tokio::test]
    async fn progress_bookmarks_and_favorites_follow_book_uuid() {
        let app = TestApp::new(&[]);
        app.send_json(
            "PUT",
            "/api/books/1/progress",
            r#"{"current_page": 5, "total_pages": 10}"#,
        )
        .await;
        app.send_json(
            "POST",
            "/api/books/1/bookmarks",
            r#"{"page": 5, "label": "Important"}"#,
        )
        .await;
        app.htmx("POST", "/api/books/1/favorite").await;

        let counts = async || {
            let status = app.get("/api/status").await.json();
            (status["in_progress_count"].clone(), status["favorites_count"].clone())
        };
        assert_eq!(counts().await, (1.into(), 1.into()));
        assert!(app.get("/").await.text().contains("Continue Reading"));
        assert!(app.get("/books/1").await.text().contains("Important"));
        assert!(app.get("/books/1").await.text().contains("Page 5"));

        // Book #1 in metadata.db becomes a different book.
        Connection::open(app.dir.join("library/metadata.db"))
            .unwrap()
            .execute("UPDATE books SET uuid = 'other-book' WHERE id = 1", [])
            .unwrap();
        app.state.catalog.reload();

        assert!(!app.get("/").await.text().contains("Continue Reading"));
        assert_eq!(counts().await, (0.into(), 0.into()));
        assert_eq!(app.get("/api/books/1/progress").await.status, StatusCode::NOT_FOUND);
        assert_eq!(app.get("/api/books/1/bookmarks").await.json().as_array().unwrap().len(), 0);
        let detail = app.get("/books/1").await.text();
        assert!(!detail.contains("Important"));
        assert!(!detail.contains("is-fav"));

        // Stale tab with old UUID is refused.
        let stale_prog = app
            .send_json(
                "PUT",
                "/api/books/1/progress",
                r#"{"current_page": 6, "book_uuid": "uuid-1"}"#,
            )
            .await;
        assert_eq!(stale_prog.status, StatusCode::CONFLICT);
    }
}
