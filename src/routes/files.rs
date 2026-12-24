use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use tower_http::services::ServeFile;

use crate::covers::render_placeholder_svg;
use crate::routes::AppState;
use crate::time_util::url_encode;

/// Stream native PDF or cached converted PDF with full RFC 7233 `Range` (`206 Partial Content`) support.
pub async fn stream_pdf(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    req: Request<Body>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    let Some(pdf_path) = state.converter.ready_pdf_path(book) else {
        return (
            StatusCode::CONFLICT,
            "PDF is not ready yet; open /read/{id} to trigger conversion",
        )
            .into_response();
    };

    let filename = format!("{}.pdf", sanitize_filename(&book.title, book.id));
    match ServeFile::new(&pdf_path).try_call(req).await {
        Ok(res) => {
            let mut res = res.into_response();
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
            if let Some(cd) = content_disposition("inline", &filename) {
                res.headers_mut().insert(CONTENT_DISPOSITION, cd);
            }
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            );
            res
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to stream PDF").into_response(),
    }
}

/// Serve Calibre `cover.jpg`, cached thumbnail, or deterministic SVG placeholder cover.
pub async fn serve_cover(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    req: Request<Body>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    let cover_file = book
        .cover_path(&state.config.calibre_dir)
        .or_else(|| {
            let cached = state.config.cover_cache_dir.join(format!("{book_id}.jpg"));
            cached.is_file().then_some(cached)
        });

    if let Some(path) = cover_file {
        if let Ok(res) = ServeFile::new(path).try_call(req).await {
            let mut res = res.into_response();
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            );
            return res;
        }
    }

    let svg = render_placeholder_svg(book);
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (CACHE_CONTROL, "public, max-age=86400"),
        ],
        svg,
    )
        .into_response()
}

/// Download any original format stored in the Calibre library.
pub async fn download_original(
    State(state): State<Arc<AppState>>,
    Path((book_id, format)): Path<(i64, String)>,
    req: Request<Body>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    let upper = format.to_ascii_uppercase();
    let Some(fmt) = book.formats.iter().find(|f| f.format == upper) else {
        return (StatusCode::NOT_FOUND, "Requested format not found").into_response();
    };

    let Some(file_path) = book.resolve_format_path(&state.config.calibre_dir, fmt) else {
        return (StatusCode::NOT_FOUND, "File missing on disk").into_response();
    };

    let filename = format!(
        "{}.{}",
        sanitize_filename(&book.title, book.id),
        fmt.format.to_lowercase()
    );

    match ServeFile::new(&file_path).try_call(req).await {
        Ok(res) => {
            let mut res = res.into_response();
            if let Some(cd) = content_disposition("attachment", &filename) {
                res.headers_mut().insert(CONTENT_DISPOSITION, cd);
            }
            res
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to serve file").into_response(),
    }
}

fn sanitize_filename(title: &str, fallback_id: i64) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\n' | '\r' => '_',
            _ => c,
        })
        .take(120)
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        format!("book-{fallback_id}")
    } else {
        cleaned
    }
}

fn content_disposition(kind: &str, utf8_filename: &str) -> Option<HeaderValue> {
    let ascii_fallback: String = utf8_filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = url_encode(utf8_filename);
    let val = format!(r#"{kind}; filename="{ascii_fallback}"; filename*=UTF-8''{encoded}"#);
    HeaderValue::from_str(&val).ok()
}
