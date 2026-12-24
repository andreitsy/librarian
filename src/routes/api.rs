use std::collections::BTreeMap;
use std::sync::Arc;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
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
}

#[derive(Deserialize)]
pub struct BookmarkCreate {
    pub page: i64,
    #[serde(default)]
    pub label: String,
}

pub async fn healthz() -> &'static str {
    "ok\n"
}

pub async fn api_status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    let snap = state.catalog.snapshot();
    let (in_progress_count, favorites_count, cache_stats) =
        state.state.stats().unwrap_or_default();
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
    match state.state.get_progress(book_id) {
        Ok(Some(progress)) => Json(progress).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "no progress"}))).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn put_progress(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<ProgressUpdate>,
) -> Response {
    let snap = state.catalog.snapshot();
    let book_uuid = snap
        .get_book(book_id)
        .map(|b| b.uuid.clone())
        .unwrap_or_default();

    match state.state.upsert_progress(
        book_id,
        &book_uuid,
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
    match state.state.toggle_finished(book_id) {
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
    match state.state.list_bookmarks(book_id) {
        Ok(items) => Json(items).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn add_bookmark(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<BookmarkCreate>,
) -> Response {
    match state.state.add_bookmark(book_id, payload.page, &payload.label) {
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

pub async fn toggle_favorite(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    let is_fav = match state.state.toggle_favorite(book_id) {
        Ok(v) => v,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    if headers.contains_key("hx-request") {
        let base = &state.config.base_path;
        let active_cls = if is_fav { " is-fav" } else { "" };
        let star = if is_fav { "★" } else { "☆" };
        let title = if is_fav {
            "Remove from favorites"
        } else {
            "Add to favorites"
        };
        let html = format!(
            r#"<button class="fav-btn{active_cls}" hx-post="{base}/api/books/{book_id}/favorite" hx-swap="outerHTML" title="{title}" aria-label="{title}">{star}</button>"#
        );
        return Html(html).into_response();
    }

    Json(serde_json::json!({ "book_id": book_id, "favorite": is_fav })).into_response()
}

#[cfg(test)]
mod tests {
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
}
