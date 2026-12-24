//! A throwaway Calibre library with a router over it, for tests that send real requests.

use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use rusqlite::Connection;
use tower::ServiceExt;

use crate::annotations::AnnotatedPdfs;
use crate::calibre::CatalogStore;
use crate::config::{CliAction, Config};
use crate::converter::PdfConverter;
use crate::routes::{build_router, AppState};
use crate::state::StateStore;

/// The part of Calibre's schema that Librarian reads.
pub const CALIBRE_SCHEMA: &str = "
    CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, sort TEXT, timestamp TEXT, pubdate TEXT, series_index REAL, author_sort TEXT, path TEXT, uuid TEXT, has_cover INTEGER);
    CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
    CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
    CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
    CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
    CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
    CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
    CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT);
    CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);
    CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
    CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
    CREATE TABLE ratings (id INTEGER PRIMARY KEY, rating INTEGER);
    CREATE TABLE books_ratings_link (id INTEGER PRIMARY KEY, book INTEGER, rating INTEGER);
    CREATE TABLE comments (id INTEGER PRIMARY KEY, book INTEGER, text TEXT);
    CREATE TABLE identifiers (id INTEGER PRIMARY KEY, book INTEGER, type TEXT, val TEXT);
    CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);";

/// Book 1 is a PDF with two authors. Book 2 is a PostScript file, which has to be converted first.
const SAMPLE_BOOKS: &str = "
    INSERT INTO books VALUES (1, 'Quantum Notes', 'Quantum Notes', '', '2004-01-01', 1.0, 'Doe, Jane', 'Jane Doe/Quantum Notes (1)', 'uuid-1', 0);
    INSERT INTO books VALUES (2, 'Old Preprint', 'Old Preprint', '', '1999-01-01', 1.0, 'Smith, John', 'John Smith/Old Preprint (2)', 'uuid-2', 0);
    INSERT INTO authors VALUES (1, 'Doe| Jane'), (2, 'John Smith');
    INSERT INTO books_authors_link (book, author) VALUES (1, 1), (1, 2), (2, 2);
    INSERT INTO tags VALUES (1, 'Physics');
    INSERT INTO books_tags_link (book, tag) VALUES (1, 1);
    INSERT INTO data (book, format, uncompressed_size, name) VALUES (1, 'PDF', 0, 'notes'), (2, 'PS', 0, 'preprint');";

pub const SAMPLE_PDF: &[u8] =
    b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n";

/// A directory that is deleted when the test ends.
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("librarian-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The names of the files in a folder, sorted. None if there is no such folder.
pub fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

pub struct TestApp {
    pub dir: TestDir,
    pub state: Arc<AppState>,
    router: Router,
}

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl TestResponse {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

impl TestApp {
    /// Start over the sample library. `env` overrides settings by their environment variable names.
    pub fn new(env: &[(&str, &str)]) -> Self {
        let dir = TestDir::new();
        let library = dir.join("library");
        for (folder, file) in [
            ("Jane Doe/Quantum Notes (1)", "notes.pdf"),
            ("John Smith/Old Preprint (2)", "preprint.ps"),
        ] {
            std::fs::create_dir_all(library.join(folder)).unwrap();
            std::fs::write(library.join(folder).join(file), SAMPLE_PDF).unwrap();
        }
        Connection::open(library.join("metadata.db"))
            .unwrap()
            .execute_batch(&format!("{CALIBRE_SCHEMA}{SAMPLE_BOOKS}"))
            .unwrap();

        let pdfjs = dir.join("pdfjs");
        std::fs::create_dir_all(pdfjs.join("web")).unwrap();
        std::fs::write(pdfjs.join("web/viewer.html"), "viewer").unwrap();

        let path = |p: &Path| p.to_string_lossy().into_owned();
        let mut vars: HashMap<String, String> = HashMap::from([
            ("CALIBRE_DIR".into(), path(&library)),
            ("DATA_DIR".into(), path(&dir.join("data"))),
            (
                "STATIC_DIR".into(),
                concat!(env!("CARGO_MANIFEST_DIR"), "/static").into(),
            ),
            ("PDFJS_DIR".into(), path(&pdfjs)),
            // Called as `cp <source> <output>`, which is all a stand-in converter has to do.
            ("PS2PDF_BIN".into(), "cp".into()),
        ]);
        vars.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));

        let CliAction::Run(config) = Config::from_args_and_env(&[], &vars).unwrap() else {
            panic!("expected Run");
        };
        let config = *config;
        let state_store = StateStore::open(&config.state_db).unwrap();
        let state = Arc::new(AppState {
            catalog: CatalogStore::new(
                config.metadata_db.clone(),
                config.data_dir.clone(),
                state_store.clone(),
                config.catalog_refresh_secs,
            ),
            converter: PdfConverter::new(config.clone(), state_store.clone()),
            annotations: AnnotatedPdfs::new(
                &config.data_dir,
                &config.calibre_dir,
                state_store.clone(),
            ),
            state: state_store,
            config,
        });
        let router = build_router(Arc::clone(&state));
        Self { dir, state, router }
    }

    /// Bind this test router to an ephemeral loopback port for end-to-end HTTP client tests.
    pub async fn start_http_server(&self) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = self.router.clone();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}"), handle)
    }

    pub async fn send(&self, req: Request<Body>) -> TestResponse {
        let res = self.router.clone().oneshot(req).await.unwrap();
        TestResponse {
            status: res.status(),
            headers: res.headers().clone(),
            body: to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        }
    }

    pub async fn get(&self, uri: &str) -> TestResponse {
        self.send(Request::get(uri).body(Body::empty()).unwrap())
            .await
    }

    /// Send the request HTMX makes for an element on the page.
    pub async fn htmx(&self, method: &str, uri: &str) -> TestResponse {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("hx-request", "true")
            .body(Body::empty())
            .unwrap();
        self.send(req).await
    }

    pub async fn send_json(&self, method: &str, uri: &str, json: &str) -> TestResponse {
        self.send_body(method, uri, "application/json", json).await
    }

    pub async fn send_form(&self, method: &str, uri: &str, form: &str) -> TestResponse {
        self.send_body(method, uri, "application/x-www-form-urlencoded", form)
            .await
    }

    async fn send_body(&self, method: &str, uri: &str, kind: &str, body: &str) -> TestResponse {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", kind)
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.send(req).await
    }

    /// Open a book in the reader.
    pub async fn open(&self, book_id: i64) -> Reader<'_> {
        let page = self.get(&format!("/read/{book_id}")).await.text();
        let attribute = |name: &str| {
            let (_, value) = page.split_once(&format!("{name}=\"")).unwrap();
            value.split_once('"').unwrap().0.to_owned()
        };
        let pdf = self.get(&format!("/books/{book_id}/file.pdf")).await;
        static NEXT_TAB: AtomicU32 = AtomicU32::new(0);
        Reader {
            app: self,
            book_id,
            uuid: attribute("data-book-uuid"),
            tab: NEXT_TAB.fetch_add(1, Ordering::Relaxed),
            saves_sent: 0,
            version: attribute("data-pdf-version"),
            source: attribute("data-pdf-source"),
            pdf: pdf.body,
        }
    }

    /// Poll the status endpoint like the conversion page does, until it asks for a reload.
    pub async fn wait_until_converted(&self, book_id: i64) {
        for _ in 0..200 {
            let status = self.get(&format!("/read/{book_id}/status")).await;
            if status.header("hx-refresh") == Some("true") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("book {book_id} was not converted");
    }
}

/// A book that is open in the reader. It keeps what it knew when it was opened, like
/// `annotations.js` does.
pub struct Reader<'a> {
    app: &'a TestApp,
    book_id: i64,
    pub uuid: String,
    tab: u32,
    pub saves_sent: u32,
    pub version: String,
    pub source: String,
    pub pdf: Vec<u8>,
}

impl Reader<'_> {
    /// Save what PDF.js has added to the end of the PDF.
    pub async fn save(&mut self, added: &[u8]) -> TestResponse {
        self.send(self.pdf.len(), added).await
    }

    /// Save the whole PDF.
    pub async fn save_all(&mut self, added: &[u8]) -> TestResponse {
        self.send(0, &[&self.pdf, added].concat()).await
    }

    pub async fn send(&mut self, offset: usize, body: &[u8]) -> TestResponse {
        self.saves_sent += 1;
        let uri = format!(
            "/api/books/{}/annotated.pdf?base={}&offset={offset}&source={}&uuid={}&tab={}&number={}",
            self.book_id,
            self.version,
            self.source,
            crate::time_util::url_encode(&self.uuid),
            self.tab,
            self.saves_sent
        );
        let req = Request::put(uri).body(Body::from(body.to_vec())).unwrap();
        let res = self.app.send(req).await;
        if res.status == StatusCode::OK {
            self.version = res.json()["version"].as_str().unwrap().to_owned();
        }
        res
    }
}
