pub mod annotations;
pub mod api;
pub mod files;
pub mod metadata;
pub mod notes;
pub mod pages;

use std::sync::Arc;

use axum::extract::Request;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::annotations::AnnotatedPdfs;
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
    pub annotations: AnnotatedPdfs,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let base_path = state.config.base_path.clone();
    let static_dir = state.config.static_dir.clone();
    let pdfjs_dir = state.config.pdfjs_dir.clone();

    // PDF.js has its own route, so that PDFJS_DIR can point anywhere.
    let static_files = Router::new()
        .nest_service("/static/pdfjs", ServeDir::new(pdfjs_dir))
        .nest_service("/static", ServeDir::new(static_dir))
        .layer(middleware::from_fn(fix_static_headers));

    // Books are sent exactly as stored. Compressing them would drop `Content-Length` and
    // `Accept-Ranges`, and PDF.js would have to download a whole book before showing a page.
    let media = Router::new()
        .route("/books/{id}/file.pdf", get(files::stream_pdf))
        .route("/books/{id}/annotated.pdf", get(files::download_annotated))
        .route("/books/{id}/backups/{filename}", get(files::download_backup))
        .route("/books/{id}/cover", get(files::serve_cover))
        .route("/books/{id}/download/{format}", get(files::download_original));

    let routes = Router::new()
        // Pages (Askama SSR + HTMX)
        .route("/", get(pages::home))
        .route("/books", get(pages::books_list))
        .route("/books/{id}", get(pages::book_detail))
        .route(
            "/books/{id}/edit",
            get(metadata::form)
                .post(metadata::save)
                .delete(metadata::discard),
        )
        .route("/books/{id}/notes", post(notes::add))
        .route("/books/{id}/notes.md", get(notes::export))
        .route(
            "/books/{id}/notes/{note_id}",
            put(notes::update).delete(notes::delete),
        )
        .route("/authors", get(pages::browse_authors))
        .route("/tags", get(pages::browse_tags))
        .route("/series", get(pages::browse_series))
        .route("/read/{id}", get(pages::reader))
        .route("/read/{id}/status", get(pages::conversion_status))
        // State & Telemetry API
        .route("/healthz", get(api::healthz))
        .route("/api/status", get(api::api_status))
        .route("/api/authors", get(api::list_authors_api))
        .route("/api/tags", get(api::list_tags_api))
        .route("/api/series", get(api::list_series_api))
        .route("/api/annotations", get(api::list_annotations_api))
        .route("/api/books", get(api::list_books_api).post(api::add_book_api))
        .route(
            "/api/books/{id}",
            get(api::get_book_api).delete(api::delete_book_api),
        )
        .route("/api/books/{id}/formats", post(api::add_book_format_api))
        .route("/api/books/{id}/cover", put(api::set_book_cover_api))
        .route(
            "/api/books/{id}/metadata",
            get(api::get_metadata_api)
                .put(api::put_metadata_api)
                .delete(api::delete_metadata_api),
        )
        .route(
            "/api/books/{id}/convert",
            get(api::get_convert_api).post(api::start_convert_api),
        )
        .route(
            "/api/books/{id}/notes",
            get(api::list_notes_api).post(api::add_note_api),
        )
        .route(
            "/api/books/{id}/notes/{note_id}",
            put(api::update_note_api).delete(api::delete_note_api),
        )
        .route(
            "/api/books/{id}/progress",
            get(api::get_progress)
                .put(api::put_progress)
                .post(api::put_progress)
                .delete(api::delete_progress),
        )
        .route("/api/books/{id}/finished", post(api::toggle_finished))
        .route(
            "/api/books/{id}/annotated.pdf",
            put(annotations::save).delete(annotations::discard),
        )
        .route(
            "/api/books/{id}/annotated.pdf/write-back",
            post(annotations::write_back),
        )
        .route("/api/books/{id}/pdf-version", get(annotations::version))
        .route(
            "/api/books/{id}/bookmarks",
            get(api::list_bookmarks).post(api::add_bookmark),
        )
        .route("/api/bookmarks/{bookmark_id}", delete(api::delete_bookmark))
        .route(
            "/api/books/{id}/favorite",
            post(api::toggle_favorite).put(api::set_favorite_api),
        )
        .merge(static_files);

    let app = if base_path.is_empty() {
        routes.layer(CompressionLayer::new()).merge(media)
    } else {
        // Nesting serves the home page at `/prefix` only, but links to it end in a slash.
        Router::new()
            .route("/healthz", get(api::healthz))
            .route(&format!("{base_path}/"), get(pages::home))
            .nest(&base_path, routes)
            .layer(CompressionLayer::new())
            .nest(&base_path, media)
    };

    app.with_state(state)
        .layer(middleware::from_fn(refuse_other_websites))
        .layer(TraceLayer::new_for_http())
}

/// Any website can make a browser send requests to Librarian, for example with a form that submits
/// itself. Browsers say where a request comes from, so don't let those change anything.
async fn refuse_other_websites(req: Request, next: Next) -> Response {
    let site = req.headers().get("sec-fetch-site");
    if site.is_some_and(|site| site == "cross-site") && !req.method().is_safe() {
        return (StatusCode::FORBIDDEN, "Not allowed from another website").into_response();
    }
    next.run(req).await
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

    /// Every local address on a page, including those of scripts, images and HTMX requests.
    fn links(html: &str) -> Vec<String> {
        let mut links = Vec::new();
        for attribute in ["href=\"", "src=\"", "hx-get=\"", "action=\""] {
            for rest in html.split(attribute).skip(1) {
                let link = rest.split(['"', '#']).next().unwrap();
                let link = link.replace("&amp;", "&");
                if let Some((_, book)) = link.split_once("viewer.html?file=") {
                    let book = book.replace("%2F", "/").replace("%3F", "?");
                    links.push(book.replace("%3D", "="));
                }
                links.push(link);
            }
        }
        links
    }

    #[tokio::test]
    async fn every_link_on_every_page_works() {
        for base in ["", "/library"] {
            let app = TestApp::new(&[("BASE_PATH", base)]);
            let notes = format!("{base}/books/1/notes");
            app.send_form("POST", &notes, "body=x&page=3").await;
            let mut found = vec![format!("{base}/")];
            let mut next = 0;
            while let Some(uri) = found.get(next).cloned() {
                next += 1;
                let res = app.get(&uri).await;
                assert_eq!(res.status, StatusCode::OK, "GET {uri}");
                if res.header("content-type") == Some("text/html; charset=utf-8") {
                    for link in links(&res.text()) {
                        if !found.contains(&link) {
                            found.push(link);
                        }
                    }
                }
            }
            for page in ["/tags", "/read/1", "/books/1/file.pdf", "/read/2/status"] {
                let uri = format!("{base}{page}");
                assert!(found.contains(&uri), "no link to {uri}");
            }
        }
    }

    #[tokio::test]
    async fn other_websites_cannot_change_anything() {
        let app = TestApp::new(&[]);
        for (site, status) in [
            ("cross-site", StatusCode::FORBIDDEN),
            ("same-origin", StatusCode::OK),
        ] {
            let click = Request::post("/api/books/1/favorite").header("sec-fetch-site", site);
            let click = app.send(click.body(Body::empty()).unwrap()).await;
            assert_eq!(click.status, status, "{site}");

            let link = Request::get("/books/1").header("sec-fetch-site", site);
            let link = app.send(link.body(Body::empty()).unwrap()).await;
            assert_eq!(link.status, StatusCode::OK, "{site}");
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
