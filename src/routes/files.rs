use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use tower_http::services::ServeFile;

use crate::covers::render_placeholder_svg;
use crate::routes::AppState;
use crate::time_util::url_encode;

#[derive(Deserialize)]
pub struct PdfQuery {
    /// The version that the reader has opened.
    v: Option<String>,
}

/// Stream the annotated copy, the native PDF or the cached conversion of a book, with full RFC 7233
/// `Range` (`206 Partial Content`) support.
pub async fn stream_pdf(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<PdfQuery>,
    req: Request<Body>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    // The reader loads a book in parts, and parts of different versions don't make a PDF.
    let (pdf, status, message) = match &query.v {
        Some(version) => (
            state.pdf_with_version(book, version),
            StatusCode::GONE,
            "This version of the PDF is no longer there",
        ),
        None => (
            state.readable_pdf(book),
            StatusCode::CONFLICT,
            "PDF is not ready yet; open /read/{id} to trigger conversion",
        ),
    };
    let Some(pdf) = pdf else {
        return (status, [(CACHE_CONTROL, "no-store")], message).into_response();
    };

    let filename = format!("{}.pdf", sanitize_filename(&book.title, book.id));
    let mut res = serve_pdf(&pdf.path, "inline", &filename, req).await;

    // The PDF changes when annotations are saved. An address that names a version always means the
    // same content, any other has to be checked again each time.
    let cache = if query.v.is_some() && res.status().is_success() {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    res
}

pub async fn download_annotated(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    req: Request<Body>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let Some(pdf) = state.annotations.copy_of(book) else {
        return (StatusCode::NOT_FOUND, "This book has no annotations").into_response();
    };
    let title = sanitize_filename(&book.title, book.id);
    serve_pdf(
        &pdf.path,
        "attachment",
        &format!("{title} (annotated).pdf"),
        req,
    )
    .await
}

pub async fn download_backup(
    State(state): State<Arc<AppState>>,
    Path((book_id, filename)): Path<(i64, String)>,
    req: Request<Body>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let Some(path) = state.annotations.backup_path(book, &filename) else {
        return (StatusCode::NOT_FOUND, "Backup not found").into_response();
    };
    let title = sanitize_filename(&book.title, book.id);
    serve_pdf(
        &path,
        "attachment",
        &format!("{title} (previous).pdf"),
        req,
    )
    .await
}

async fn serve_pdf(
    path: &std::path::Path,
    disposition: &str,
    filename: &str,
    req: Request<Body>,
) -> Response {
    match ServeFile::new(path).try_call(req).await {
        Ok(res) => {
            let mut res = res.into_response();
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
            if let Some(cd) = content_disposition(disposition, filename) {
                res.headers_mut().insert(CONTENT_DISPOSITION, cd);
            }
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
            // It shows the title and the authors, which can be edited.
            (CACHE_CONTROL, "no-cache"),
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

pub fn sanitize_filename(title: &str, fallback_id: i64) -> String {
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

pub fn content_disposition(kind: &str, utf8_filename: &str) -> Option<HeaderValue> {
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

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};

    use crate::test_support::{TestApp, SAMPLE_PDF};

    #[tokio::test]
    async fn books_are_sent_uncompressed_and_by_range() {
        let app = TestApp::new(&[]);
        let get = |uri: &str| Request::get(uri).header("accept-encoding", "gzip");

        for uri in ["/books/1/file.pdf", "/books/1/download/PDF"] {
            let res = app.send(get(uri).body(Body::empty()).unwrap()).await;
            assert_eq!(res.header("content-encoding"), None, "{uri}");
            assert_eq!(res.header("accept-ranges"), Some("bytes"), "{uri}");
            let length = SAMPLE_PDF.len().to_string();
            assert_eq!(res.header("content-length"), Some(&*length), "{uri}");
            assert_eq!(res.body, SAMPLE_PDF, "{uri}");
        }

        let part = get("/books/1/file.pdf").header("range", "bytes=0-4");
        let part = app.send(part.body(Body::empty()).unwrap()).await;
        assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.body, b"%PDF-");

        let page = app.send(get("/books/1").body(Body::empty()).unwrap()).await;
        assert_eq!(page.header("content-encoding"), Some("gzip"));
    }
}
