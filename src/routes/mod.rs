pub mod api;
pub mod files;
pub mod pages;

use std::sync::Arc;

use axum::extract::Request;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::HeaderValue;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::calibre::CatalogStore;
use crate::config::Config;
use crate::converter::PdfConverter;
use crate::state::StateStore;

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub catalog: CatalogStore,
    pub state: StateStore,
    pub converter: PdfConverter,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let base_path = state.config.base_path.clone();
    let static_dir = state.config.static_dir.clone();
    let pdfjs_dir = state.config.pdfjs_dir.clone();

    let pdfjs_service = Router::new()
        .fallback_service(ServeDir::new(pdfjs_dir))
        .layer(middleware::from_fn(fix_static_headers));

    let static_service = Router::new()
        .fallback_service(ServeDir::new(static_dir))
        .layer(middleware::from_fn(fix_static_headers));

    // Books are sent exactly as stored. Compressing them would drop `Content-Length` and
    // `Accept-Ranges`, and PDF.js would have to download a whole book before showing a page.
    let media = Router::new()
        .route("/books/{id}/file.pdf", get(files::stream_pdf))
        .route("/books/{id}/cover", get(files::serve_cover))
        .route("/books/{id}/download/{format}", get(files::download_original));

    let routes = Router::new()
        // Pages (Askama SSR + HTMX)
        .route("/", get(pages::home))
        .route("/books", get(pages::books_list))
        .route("/books/{id}", get(pages::book_detail))
        .route("/authors", get(pages::browse_authors))
        .route("/tags", get(pages::browse_tags))
        .route("/series", get(pages::browse_series))
        .route("/read/{id}", get(pages::reader))
        .route("/read/{id}/status", get(pages::conversion_status))
        // State & Telemetry API
        .route("/healthz", get(api::healthz))
        .route("/api/status", get(api::api_status))
        .route(
            "/api/books/{id}/progress",
            get(api::get_progress)
                .put(api::put_progress)
                .post(api::put_progress),
        )
        .route("/api/books/{id}/finished", post(api::toggle_finished))
        .route(
            "/api/books/{id}/bookmarks",
            get(api::list_bookmarks).post(api::add_bookmark),
        )
        .route("/api/bookmarks/{bookmark_id}", delete(api::delete_bookmark))
        .route("/api/books/{id}/favorite", post(api::toggle_favorite))
        // Static assets (PDF.js mounted before /static so PDFJS_DIR can point anywhere)
        .nest("/static/pdfjs", pdfjs_service)
        .nest("/static", static_service)
        .layer(CompressionLayer::new())
        .merge(media)
        .with_state(state);

    let app = if base_path.is_empty() {
        routes
    } else {
        Router::new()
            .route("/healthz", get(api::healthz))
            .nest(&base_path, routes)
    };

    app.layer(TraceLayer::new_for_http())
}

/// Ensure `.mjs` files always carry `text/javascript; charset=utf-8` for Mozilla PDF.js ES modules,
/// and have browsers check static files for updates. The pages and scripts of one release belong
/// together: a new page with a cached old script leaves the reader blank.
async fn fix_static_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_ascii_lowercase();
    let is_mjs = path.ends_with(".mjs");
    let is_wasm = path.ends_with(".wasm");
    let mut res = next.run(req).await;

    if res.status().is_success() {
        if is_mjs {
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            );
        } else if is_wasm {
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/wasm"),
            );
        }
        res.headers_mut()
            .entry(CACHE_CONTROL)
            .or_insert_with(|| HeaderValue::from_static("no-cache"));
    }
    res
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};

    use crate::test_support::TestApp;

    #[tokio::test]
    async fn serves_every_page_of_the_library() {
        let app = TestApp::new(&[]);
        for uri in [
            "/",
            "/books",
            "/books/1",
            "/authors",
            "/tags",
            "/series",
            "/read/1",
            "/books/1/file.pdf",
            "/books/1/cover",
            "/books/1/download/PDF",
            "/api/status",
            "/healthz",
            "/static/css/app.css",
            "/static/pdfjs/web/viewer.html",
        ] {
            assert_eq!(app.get(uri).await.status, StatusCode::OK, "GET {uri}");
        }
        assert_eq!(app.get("/books/99").await.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn serves_pages_under_base_path() {
        let app = TestApp::new(&[("BASE_PATH", "/library")]);
        for uri in ["/healthz", "/library/healthz", "/library", "/library/books"] {
            assert_eq!(app.get(uri).await.status, StatusCode::OK, "GET {uri}");
        }
    }

    #[tokio::test]
    async fn browsers_check_static_files_for_updates() {
        let app = TestApp::new(&[]);
        for uri in ["/static/js/reader.js", "/static/pdfjs/web/viewer.html"] {
            let first = app.get(uri).await;
            assert_eq!(first.header("cache-control"), Some("no-cache"), "{uri}");

            let since = first.header("last-modified").unwrap();
            let again = Request::get(uri).header("if-modified-since", since);
            let again = app.send(again.body(Body::empty()).unwrap()).await;
            assert_eq!(again.status, StatusCode::NOT_MODIFIED, "{uri}");
        }
    }
}
