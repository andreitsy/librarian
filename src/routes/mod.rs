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
        // Media & Range-capable PDF streaming
        .route("/books/{id}/file.pdf", get(files::stream_pdf))
        .route("/books/{id}/cover", get(files::serve_cover))
        .route("/books/{id}/download/{format}", get(files::download_original))
        // State & Telemetry API
        .route("/healthz", get(api::healthz))
        .route("/api/status", get(api::api_status))
        .route(
            "/api/books/{id}/progress",
            get(api::get_progress)
                .put(api::put_progress)
                .post(api::put_progress),
        )
        .route(
            "/api/books/{id}/bookmarks",
            get(api::list_bookmarks).post(api::add_bookmark),
        )
        .route("/api/bookmarks/{bookmark_id}", delete(api::delete_bookmark))
        .route("/api/books/{id}/favorite", post(api::toggle_favorite))
        // Static assets (PDF.js mounted before /static so PDFJS_DIR can point anywhere)
        .nest("/static/pdfjs", pdfjs_service)
        .nest("/static", static_service)
        .with_state(state);

    let app = if base_path.is_empty() {
        routes
    } else {
        Router::new()
            .route("/healthz", get(api::healthz))
            .nest(&base_path, routes)
    };

    app.layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
}

/// Ensure `.mjs` files always carry `text/javascript; charset=utf-8` for Mozilla PDF.js ES modules,
/// and apply reasonable browser caching to static assets.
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
            .or_insert_with(|| HeaderValue::from_static("public, max-age=3600"));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use crate::config::CliAction;

    #[test]
    fn router_builds_cleanly_at_root_and_with_base_path() {
        let dir = std::env::temp_dir().join(format!("librarian-router-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        for base in ["", "/books"] {
            let mut env = HashMap::new();
            env.insert("DATA_DIR".into(), dir.to_string_lossy().to_string());
            env.insert("BASE_PATH".into(), base.into());
            let CliAction::Run(config) = Config::from_args_and_env(&[], &env).unwrap() else {
                panic!("expected Run");
            };
            let catalog = CatalogStore::new(config.metadata_db.clone(), 5);
            let state_store = StateStore::open(&config.state_db).unwrap();
            let converter = PdfConverter::new(config.clone(), state_store.clone());
            let _router = build_router(Arc::new(AppState {
                config,
                catalog,
                state: state_store,
                converter,
            }));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
