use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use tracing::{info, warn};

use crate::time_util::{format_bytes, now_rfc3339};

#[derive(Clone, Debug, Serialize)]
pub struct BookFormat {
    pub format: String,
    pub name: String,
    pub size: u64,
}

impl BookFormat {
    pub fn size_human(&self) -> String {
        format_bytes(self.size)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BookIdentifier {
    pub id_type: String,
    pub value: String,
}

#[derive(Clone, Debug)]
pub struct Book {
    pub id: i64,
    pub uuid: String,
    pub title: String,
    pub title_sort: String,
    pub author_sort: String,
    pub authors: Vec<String>,
    pub tags: Vec<String>,
    pub series: Option<String>,
    pub series_index: f64,
    pub publisher: Option<String>,
    pub languages: Vec<String>,
    pub rating: Option<i64>,
    pub pubdate: String,
    pub path: String,
    pub has_cover: bool,
    pub comment_text: String,
    pub identifiers: Vec<BookIdentifier>,
    pub formats: Vec<BookFormat>,
    pub search_blob: String,
}

impl Book {
    pub fn authors_display(&self) -> String {
        if self.authors.is_empty() {
            "Unknown Author".to_string()
        } else {
            self.authors.join(", ")
        }
    }

    /// Preferred format for in-browser PDF reading:
    /// PDF (native) > DJVU > EPUB > FB2 > PS.
    pub fn preferred_readable_format(&self) -> Option<&BookFormat> {
        const PRIORITY: &[&str] = &["PDF", "DJVU", "EPUB", "FB2", "PS"];
        for wanted in PRIORITY {
            if let Some(fmt) = self.formats.iter().find(|f| f.format == *wanted) {
                return Some(fmt);
            }
        }
        None
    }

    pub fn primary_format_label(&self) -> String {
        self.preferred_readable_format()
            .or_else(|| self.formats.first())
            .map(|f| f.format.clone())
            .unwrap_or_else(|| "NONE".to_string())
    }

    pub fn resolve_format_path(&self, calibre_dir: &Path, fmt: &BookFormat) -> Option<PathBuf> {
        let dir = calibre_dir.join(&self.path);
        let lower_ext = fmt.format.to_lowercase();
        let candidate = dir.join(format!("{}.{}", fmt.name, lower_ext));
        if candidate.is_file() {
            return Some(candidate);
        }
        let upper_candidate = dir.join(format!("{}.{}", fmt.name, fmt.format));
        if upper_candidate.is_file() {
            return Some(upper_candidate);
        }
        // Fallback: scan book folder for matching extension in case of filename normalization mismatch
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                        if ext.eq_ignore_ascii_case(&lower_ext) {
                            return Some(p);
                        }
                    }
                }
            }
        }
        None
    }

    pub fn cover_path(&self, calibre_dir: &Path) -> Option<PathBuf> {
        if !self.has_cover {
            return None;
        }
        let p = calibre_dir.join(&self.path).join("cover.jpg");
        if p.is_file() {
            Some(p)
        } else {
            None
        }
    }

    pub fn pub_year(&self) -> String {
        if self.pubdate.len() >= 4 {
            let y = &self.pubdate[..4];
            if y != "0101" && y.chars().all(|c| c.is_ascii_digit()) {
                return y.to_string();
            }
        }
        String::new()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FacetCount {
    pub name: String,
    pub count: usize,
}

#[derive(Clone, Debug)]
pub struct CatalogSnapshot {
    pub readable: bool,
    pub loaded_at: String,
    pub books: Vec<Book>,
    pub by_id: HashMap<i64, usize>,
    pub formats: BTreeMap<String, usize>,
    pub authors: Vec<FacetCount>,
    pub tags: Vec<FacetCount>,
    pub series: Vec<FacetCount>,
}

impl CatalogSnapshot {
    pub fn empty() -> Self {
        Self {
            readable: false,
            loaded_at: now_rfc3339(),
            books: Vec::new(),
            by_id: HashMap::new(),
            formats: BTreeMap::new(),
            authors: Vec::new(),
            tags: Vec::new(),
            series: Vec::new(),
        }
    }

    pub fn get_book(&self, id: i64) -> Option<&Book> {
        self.by_id.get(&id).and_then(|&idx| self.books.get(idx))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
}

struct InnerCatalog {
    snapshot: Arc<CatalogSnapshot>,
    last_stamp: Option<FileStamp>,
    last_checked: Instant,
}

#[derive(Clone)]
pub struct CatalogStore {
    metadata_db: PathBuf,
    refresh_interval: Duration,
    inner: Arc<RwLock<InnerCatalog>>,
}

impl CatalogStore {
    pub fn new(metadata_db: PathBuf, refresh_secs: u64) -> Self {
        let stamp = read_file_stamp(&metadata_db);
        let snapshot = match load_snapshot(&metadata_db) {
            Ok(snap) => {
                info!(
                    books = snap.books.len(),
                    db = %metadata_db.display(),
                    "loaded Calibre catalog snapshot"
                );
                Arc::new(snap)
            }
            Err(err) => {
                warn!(
                    error = %err,
                    db = %metadata_db.display(),
                    "Calibre metadata.db unavailable at startup; starting in degraded mode"
                );
                Arc::new(CatalogSnapshot::empty())
            }
        };

        Self {
            metadata_db,
            refresh_interval: Duration::from_secs(refresh_secs.max(1)),
            inner: Arc::new(RwLock::new(InnerCatalog {
                snapshot,
                last_stamp: stamp,
                last_checked: Instant::now(),
            })),
        }
    }

    /// Return the current catalog snapshot, hot-reloading transparently if `metadata.db`
    /// changed on disk (checked at most once every `refresh_interval`).
    pub fn snapshot(&self) -> Arc<CatalogSnapshot> {
        {
            let guard = self.inner.read().expect("catalog rwlock poisoned");
            if guard.last_checked.elapsed() < self.refresh_interval {
                return Arc::clone(&guard.snapshot);
            }
        }

        let current_stamp = read_file_stamp(&self.metadata_db);
        let mut guard = self.inner.write().expect("catalog rwlock poisoned");
        guard.last_checked = Instant::now();

        if current_stamp != guard.last_stamp {
            match current_stamp {
                Some(_) => match load_snapshot(&self.metadata_db) {
                    Ok(snap) => {
                        info!(
                            books = snap.books.len(),
                            db = %self.metadata_db.display(),
                            "reloaded Calibre catalog after metadata.db update"
                        );
                        guard.snapshot = Arc::new(snap);
                        guard.last_stamp = current_stamp;
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to reload Calibre metadata.db; keeping previous snapshot");
                    }
                },
                None => {
                    warn!(db = %self.metadata_db.display(), "Calibre metadata.db disappeared; marking degraded");
                    guard.snapshot = Arc::new(CatalogSnapshot::empty());
                    guard.last_stamp = None;
                }
            }
        }

        Arc::clone(&guard.snapshot)
    }
}

fn read_file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let dur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    Some(FileStamp {
        mtime_secs: dur.as_secs(),
        mtime_nanos: dur.subsec_nanos(),
        size: meta.len(),
    })
}

fn sqlite_ro_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let escaped = raw.replace('%', "%25").replace('?', "%3F").replace('#', "%23");
    format!("file:{escaped}?mode=ro&immutable=1")
}

fn load_snapshot(metadata_db: &Path) -> Result<CatalogSnapshot> {
    if !metadata_db.is_file() {
        anyhow::bail!("metadata.db not found at {}", metadata_db.display());
    }

    let uri = sqlite_ro_uri(metadata_db);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&uri, flags)
        .with_context(|| format!("failed to open Calibre DB read-only: {}", metadata_db.display()))?;

    // 1. Load books
    let mut books = Vec::new();
    let mut by_id = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, COALESCE(uuid, ''), COALESCE(title, ''), COALESCE(sort, ''),
                    COALESCE(author_sort, ''), COALESCE(series_index, 1.0),
                    COALESCE(pubdate, ''),
                    COALESCE(path, ''), COALESCE(has_cover, 0)
             FROM books
             ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let uuid: String = row.get(1)?;
            let title: String = row.get(2)?;
            let title_sort: String = row.get(3)?;
            let author_sort: String = row.get(4)?;
            let series_index: f64 = row.get(5)?;
            let pubdate: String = row.get(6)?;
            let path: String = row.get(7)?;
            let has_cover: i64 = row.get(8)?;
            Ok(Book {
                id,
                uuid,
                title,
                title_sort,
                author_sort,
                authors: Vec::new(),
                tags: Vec::new(),
                series: None,
                series_index,
                publisher: None,
                languages: Vec::new(),
                rating: None,
                pubdate,
                path,
                has_cover: has_cover != 0,
                comment_text: String::new(),
                identifiers: Vec::new(),
                formats: Vec::new(),
                search_blob: String::new(),
            })
        })?;
        for row in rows {
            let book = row?;
            by_id.insert(book.id, books.len());
            books.push(book);
        }
    }

    // 2. Authors
    let mut author_counts: HashMap<String, usize> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT bal.book, a.name
         FROM books_authors_link bal
         JOIN authors a ON a.id = bal.author
         ORDER BY bal.id",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for item in rows.flatten() {
                if let Some(&idx) = by_id.get(&item.0) {
                    *author_counts.entry(item.1.clone()).or_insert(0) += 1;
                    books[idx].authors.push(item.1);
                }
            }
        }
    }

    // 3. Tags
    let mut tag_counts: HashMap<String, usize> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT btl.book, t.name
         FROM books_tags_link btl
         JOIN tags t ON t.id = btl.tag
         ORDER BY t.name",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for item in rows.flatten() {
                if let Some(&idx) = by_id.get(&item.0) {
                    *tag_counts.entry(item.1.clone()).or_insert(0) += 1;
                    books[idx].tags.push(item.1);
                }
            }
        }
    }

    // 4. Series
    let mut series_counts: HashMap<String, usize> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT bsl.book, s.name
         FROM books_series_link bsl
         JOIN series s ON s.id = bsl.series",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for item in rows.flatten() {
                if let Some(&idx) = by_id.get(&item.0) {
                    *series_counts.entry(item.1.clone()).or_insert(0) += 1;
                    books[idx].series = Some(item.1);
                }
            }
        }
    }

    // 5. Publishers
    if let Ok(mut stmt) = conn.prepare(
        "SELECT bpl.book, p.name
         FROM books_publishers_link bpl
         JOIN publishers p ON p.id = bpl.publisher",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for item in rows.flatten() {
                if let Some(&idx) = by_id.get(&item.0) {
                    books[idx].publisher = Some(item.1);
                }
            }
        }
    }

    // 6. Languages
    if let Ok(mut stmt) = conn.prepare(
        "SELECT bll.book, l.lang_code
         FROM books_languages_link bll
         JOIN languages l ON l.id = bll.lang_code",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for item in rows.flatten() {
                if let Some(&idx) = by_id.get(&item.0) {
                    books[idx].languages.push(item.1);
                }
            }
        }
    }

    // 7. Ratings (Calibre stores 0..10 in steps of 2 -> convert to 0..5)
    if let Ok(mut stmt) = conn.prepare(
        "SELECT brl.book, r.rating
         FROM books_ratings_link brl
         JOIN ratings r ON r.id = brl.rating",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
            for item in rows.flatten() {
                if let Some(&idx) = by_id.get(&item.0) {
                    books[idx].rating = Some((item.1 / 2).clamp(0, 5));
                }
            }
        }
    }

    // 8. Comments (strip HTML tags safely for plain-text rendering)
    if let Ok(mut stmt) = conn.prepare("SELECT book, text FROM comments WHERE text IS NOT NULL") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for item in rows.flatten() {
                if let Some(&idx) = by_id.get(&item.0) {
                    books[idx].comment_text = strip_html_to_text(&item.1);
                }
            }
        }
    }

    // 9. Identifiers
    if let Ok(mut stmt) = conn.prepare("SELECT book, type, val FROM identifiers") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (book_id, id_type, value) in rows.flatten() {
                if let Some(&idx) = by_id.get(&book_id) {
                    books[idx].identifiers.push(BookIdentifier { id_type, value });
                }
            }
        }
    }

    // 10. Formats (`data` table)
    let mut format_counts: BTreeMap<String, usize> = BTreeMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT book, UPPER(format), name, COALESCE(uncompressed_size, 0)
         FROM data
         ORDER BY format",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        }) {
            for (book_id, format, name, size) in rows.flatten() {
                if let Some(&idx) = by_id.get(&book_id) {
                    *format_counts.entry(format.clone()).or_insert(0) += 1;
                    books[idx].formats.push(BookFormat {
                        format,
                        name,
                        size: u64::try_from(size).unwrap_or(0),
                    });
                }
            }
        }
    }

    // Build pre-normalized search blobs for sub-millisecond search
    for book in &mut books {
        let mut blob = String::with_capacity(256);
        blob.push_str(&book.title);
        blob.push(' ');
        blob.push_str(&book.author_sort);
        for a in &book.authors {
            blob.push(' ');
            blob.push_str(a);
        }
        for t in &book.tags {
            blob.push(' ');
            blob.push_str(t);
        }
        if let Some(s) = &book.series {
            blob.push(' ');
            blob.push_str(s);
        }
        if let Some(p) = &book.publisher {
            blob.push(' ');
            blob.push_str(p);
        }
        for id in &book.identifiers {
            blob.push(' ');
            blob.push_str(&id.value);
        }
        for f in &book.formats {
            blob.push(' ');
            blob.push_str(&f.format);
        }
        book.search_blob = blob.to_lowercase();
    }

    let authors = to_sorted_facets(author_counts);
    let tags = to_sorted_facets(tag_counts);
    let series = to_sorted_facets(series_counts);

    Ok(CatalogSnapshot {
        readable: true,
        loaded_at: now_rfc3339(),
        books,
        by_id,
        formats: format_counts,
        authors,
        tags,
        series,
    })
}

fn to_sorted_facets(map: HashMap<String, usize>) -> Vec<FacetCount> {
    let mut list: Vec<FacetCount> = map
        .into_iter()
        .map(|(name, count)| FacetCount { name, count })
        .collect();
    list.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    list
}

/// Convert Calibre HTML book comments into safe clean plain text (preserving paragraph breaks).
pub fn strip_html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();

    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag_buf.clear();
            }
            '>' => {
                in_tag = false;
                let t = tag_buf.trim().to_ascii_lowercase();
                if t.starts_with("br") || t.starts_with("/p") || t.starts_with("/div") || t.starts_with("/li") {
                    if !out.ends_with("\n\n") {
                        out.push('\n');
                    }
                }
            }
            _ if in_tag => {
                if tag_buf.len() < 16 {
                    tag_buf.push(ch);
                }
            }
            _ => out.push(ch),
        }
    }

    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Check if a book's `search_blob` matches all whitespace-separated query tokens.
pub fn matches_query(book: &Book, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    q.split_whitespace().all(|tok| book.search_blob.contains(tok))
}

/// Read source file `(mtime_secs, size)` for cache invalidation.
pub fn file_mtime_and_size(path: &Path) -> Result<(i64, u64)> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?;
    let mtime = meta
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    Ok((mtime, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_html_comments_cleanly() {
        let raw = "<p>Hello &amp; <b>world</b>!</p><p>Second paragraph<br/>line 2</p>";
        assert_eq!(strip_html_to_text(raw), "Hello & world!\n\nSecond paragraph\n\nline 2");
    }

    #[test]
    fn loads_mock_calibre_db_read_only() {
        let dir = std::env::temp_dir().join(format!("librarian-calibre-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("metadata.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, sort TEXT, timestamp TEXT, pubdate TEXT, series_index REAL, author_sort TEXT, path TEXT, uuid TEXT, has_cover INTEGER);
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
                 CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);

                 INSERT INTO books VALUES (1, 'Квантовая механика', 'Квантовая механика', '2026-01-01', '2004-01-01', 3.0, 'Landau', 'Landau/QM (1)', 'uuid-1', 1);
                 INSERT INTO authors VALUES (1, 'Л. Д. Ландау');
                 INSERT INTO books_authors_link VALUES (1, 1, 1);
                 INSERT INTO tags VALUES (1, 'Physics');
                 INSERT INTO books_tags_link VALUES (1, 1, 1);
                 INSERT INTO data VALUES (1, 1, 'DJVU', 123456, 'qm');",
            )
            .unwrap();
        }

        let store = CatalogStore::new(db_path.clone(), 5);
        let snap = store.snapshot();
        assert!(snap.readable);
        assert_eq!(snap.books.len(), 1);
        let book = snap.get_book(1).unwrap();
        assert_eq!(book.title, "Квантовая механика");
        assert_eq!(book.authors, vec!["Л. Д. Ландау"]);
        assert!(matches_query(book, "ландау physics djvu"));
        assert_eq!(book.preferred_readable_format().unwrap().format, "DJVU");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
