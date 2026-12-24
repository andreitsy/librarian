use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, Row};
use serde::Serialize;
use tracing::{info, warn};

use crate::metadata;
use crate::state::{Override, StateStore};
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
            self.authors.join(" & ")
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
    /// The books, with the changes that were made to their metadata in Librarian.
    pub books: Vec<Book>,
    pub by_id: HashMap<i64, usize>,
    /// The changed books as they are in Calibre.
    originals: HashMap<i64, Book>,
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
            originals: HashMap::new(),
            formats: BTreeMap::new(),
            authors: Vec::new(),
            tags: Vec::new(),
            series: Vec::new(),
        }
    }

    pub fn get_book(&self, id: i64) -> Option<&Book> {
        self.by_id.get(&id).and_then(|&idx| self.books.get(idx))
    }

    /// A book as it is in Calibre.
    pub fn get_original(&self, id: i64) -> Option<&Book> {
        self.originals.get(&id).or_else(|| self.get_book(id))
    }

    /// Lay these changes over Calibre's metadata, instead of the ones from before.
    fn set_overrides(&mut self, overrides: &[Override]) {
        for (id, original) in self.originals.drain() {
            self.books[self.by_id[&id]] = original;
        }
        for change in overrides {
            let id = change.book_id;
            let Some(book) = self.by_id.get(&id).map(|&idx| &mut self.books[idx]) else {
                continue;
            };
            // In another library, the same ID is another book.
            if book.uuid != change.book_uuid {
                continue;
            }
            self.originals.entry(id).or_insert_with(|| book.clone());
            if let Err(error) = metadata::set(book, &change.field, &change.value) {
                warn!(book_id = id, %error, "ignoring an unusable change to a book's metadata");
            }
        }
        for id in self.originals.keys() {
            let book = &mut self.books[self.by_id[id]];
            book.search_blob = search_blob(book);
        }

        self.authors = count_facets(self.books.iter().flat_map(|b| &b.authors));
        self.tags = count_facets(self.books.iter().flat_map(|b| &b.tags));
        self.series = count_facets(self.books.iter().filter_map(|b| b.series.as_ref()));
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
    /// The version of the file that `snapshot` was read from, or `None` while it can't be read.
    last_stamp: Option<FileStamp>,
    /// Why the file can't be read. Kept so that a lasting problem is logged only once.
    last_error: Option<String>,
    last_checked: Instant,
}

#[derive(Clone)]
pub struct CatalogStore {
    metadata_db: PathBuf,
    state: StateStore,
    refresh_interval: Duration,
    inner: Arc<RwLock<InnerCatalog>>,
}

impl CatalogStore {
    pub fn new(metadata_db: PathBuf, state: StateStore, refresh_secs: u64) -> Self {
        let store = Self {
            metadata_db,
            state,
            refresh_interval: Duration::from_secs(refresh_secs.max(1)),
            inner: Arc::new(RwLock::new(InnerCatalog {
                snapshot: Arc::new(CatalogSnapshot::empty()),
                last_stamp: None,
                last_error: None,
                last_checked: Instant::now(),
            })),
        };
        store.refresh();
        store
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
        self.refresh()
    }

    /// Load the library if its file has changed. While the file can't be read, the last known books
    /// stay available, marked as not readable, and every check tries again.
    fn refresh(&self) -> Arc<CatalogSnapshot> {
        let stamp = read_file_stamp(&self.metadata_db);
        let mut guard = self.inner.write().expect("catalog rwlock poisoned");
        guard.last_checked = Instant::now();

        if matches!(stamp, Ok(stamp) if guard.last_stamp == Some(stamp)) {
            return Arc::clone(&guard.snapshot);
        }
        let loaded = stamp.and_then(|stamp| {
            let mut snap = load_snapshot(&self.metadata_db)?;
            let book_uuids: Vec<(i64, String)> = snap
                .books
                .iter()
                .map(|b| (b.id, b.uuid.clone()))
                .collect();
            if let Err(err) = self.state.backfill_book_uuids(&book_uuids) {
                warn!(error = %format!("{err:#}"), "failed to backfill book UUIDs in state.db");
            }
            snap.set_overrides(&self.state.list_overrides()?);
            Ok((stamp, snap))
        });
        match loaded {
            Ok((stamp, snap)) => {
                info!(
                    books = snap.books.len(),
                    db = %self.metadata_db.display(),
                    "loaded Calibre catalog snapshot"
                );
                guard.snapshot = Arc::new(snap);
                guard.last_stamp = Some(stamp);
                guard.last_error = None;
            }
            Err(err) => {
                let error = format!("{err:#}");
                if guard.last_error.as_ref() != Some(&error) {
                    warn!(%error, "cannot read the Calibre library; keeping the last known books");
                }
                if guard.snapshot.readable {
                    Arc::make_mut(&mut guard.snapshot).readable = false;
                }
                guard.last_stamp = None;
                guard.last_error = Some(error);
            }
        }
        Arc::clone(&guard.snapshot)
    }

    /// Read the library again, as after a change in Calibre.
    #[cfg(test)]
    pub fn reload(&self) {
        self.inner.write().unwrap().last_stamp = None;
        self.refresh();
    }

    /// Show changes to the metadata of books that were just saved or discarded.
    pub fn update_overrides(&self) -> Result<()> {
        let mut guard = self.inner.write().expect("catalog rwlock poisoned");
        let overrides = self.state.list_overrides()?;
        Arc::make_mut(&mut guard.snapshot).set_overrides(&overrides);
        Ok(())
    }
}

fn read_file_stamp(path: &Path) -> Result<FileStamp> {
    // Opening the file also notices lost permissions, which its size and time don't show.
    let meta = std::fs::File::open(path)
        .and_then(|file| file.metadata())
        .with_context(|| format!("cannot open {}", path.display()))?;
    anyhow::ensure!(meta.is_file(), "{} is not a file", path.display());
    let dur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    Ok(FileStamp {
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

/// Call `f` for every row of a query. A row with an unusable value is skipped, but a query that fails
/// is an error: ignoring it would make books look as if they had no authors or files.
fn for_each_row(
    conn: &Connection,
    what: &str,
    sql: &str,
    mut f: impl FnMut(&Row) -> rusqlite::Result<()>,
) -> Result<()> {
    let failed = || format!("failed to read {what}");
    let mut stmt = conn.prepare(sql).with_context(failed)?;
    let mut rows = stmt.query([]).with_context(failed)?;
    while let Some(row) = rows.next().with_context(failed)? {
        if let Err(error) = f(row) {
            warn!(%error, "skipping an entry with an unusable value while reading {what}");
        }
    }
    Ok(())
}

fn load_snapshot(metadata_db: &Path) -> Result<CatalogSnapshot> {
    let uri = sqlite_ro_uri(metadata_db);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&uri, flags)
        .with_context(|| format!("failed to open Calibre DB read-only: {}", metadata_db.display()))?;

    let mut books = Vec::new();
    let mut by_id = HashMap::new();
    for_each_row(
        &conn,
        "books",
        "SELECT id, COALESCE(uuid, ''), COALESCE(title, ''), COALESCE(sort, ''),
                COALESCE(author_sort, ''), COALESCE(series_index, 1.0),
                COALESCE(pubdate, ''),
                COALESCE(path, ''), COALESCE(has_cover, 0)
         FROM books
         ORDER BY id DESC",
        |row| {
            let id = row.get(0)?;
            books.push(Book {
                id,
                uuid: row.get(1)?,
                title: row.get(2)?,
                title_sort: row.get(3)?,
                author_sort: row.get(4)?,
                authors: Vec::new(),
                tags: Vec::new(),
                series: None,
                series_index: row.get(5)?,
                publisher: None,
                languages: Vec::new(),
                rating: None,
                pubdate: row.get(6)?,
                path: row.get(7)?,
                has_cover: row.get::<_, i64>(8)? != 0,
                comment_text: String::new(),
                identifiers: Vec::new(),
                formats: Vec::new(),
                search_blob: String::new(),
            });
            by_id.insert(id, books.len() - 1);
            Ok(())
        },
    )?;

    for_each_row(
        &conn,
        "authors",
        "SELECT bal.book, a.name
         FROM books_authors_link bal
         JOIN authors a ON a.id = bal.author
         ORDER BY bal.id",
        |row| {
            let name: String = row.get(1)?;
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                // Calibre stores a comma inside an author's name as a pipe.
                books[idx].authors.push(name.replace('|', ","));
            }
            Ok(())
        },
    )?;

    for_each_row(
        &conn,
        "tags",
        "SELECT btl.book, t.name
         FROM books_tags_link btl
         JOIN tags t ON t.id = btl.tag
         ORDER BY t.name",
        |row| {
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                books[idx].tags.push(row.get(1)?);
            }
            Ok(())
        },
    )?;

    for_each_row(
        &conn,
        "series",
        "SELECT bsl.book, s.name
         FROM books_series_link bsl
         JOIN series s ON s.id = bsl.series",
        |row| {
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                books[idx].series = Some(row.get(1)?);
            }
            Ok(())
        },
    )?;

    for_each_row(
        &conn,
        "publishers",
        "SELECT bpl.book, p.name
         FROM books_publishers_link bpl
         JOIN publishers p ON p.id = bpl.publisher",
        |row| {
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                books[idx].publisher = Some(row.get(1)?);
            }
            Ok(())
        },
    )?;

    for_each_row(
        &conn,
        "languages",
        "SELECT bll.book, l.lang_code
         FROM books_languages_link bll
         JOIN languages l ON l.id = bll.lang_code",
        |row| {
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                books[idx].languages.push(row.get(1)?);
            }
            Ok(())
        },
    )?;

    // Calibre stores ratings as 0..10 in steps of 2.
    for_each_row(
        &conn,
        "ratings",
        "SELECT brl.book, r.rating
         FROM books_ratings_link brl
         JOIN ratings r ON r.id = brl.rating",
        |row| {
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                books[idx].rating = Some((row.get::<_, i64>(1)? / 2).clamp(0, 5));
            }
            Ok(())
        },
    )?;

    for_each_row(
        &conn,
        "comments",
        "SELECT book, text FROM comments WHERE text IS NOT NULL",
        |row| {
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                books[idx].comment_text = strip_html_to_text(&row.get::<_, String>(1)?);
            }
            Ok(())
        },
    )?;

    for_each_row(
        &conn,
        "identifiers",
        "SELECT book, type, val FROM identifiers",
        |row| {
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                books[idx].identifiers.push(BookIdentifier {
                    id_type: row.get(1)?,
                    value: row.get(2)?,
                });
            }
            Ok(())
        },
    )?;

    let mut format_counts: BTreeMap<String, usize> = BTreeMap::new();
    for_each_row(
        &conn,
        "formats",
        "SELECT book, UPPER(format), name, COALESCE(uncompressed_size, 0)
         FROM data
         ORDER BY format",
        |row| {
            let format: String = row.get(1)?;
            let name = row.get(2)?;
            let size = u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0);
            if let Some(&idx) = by_id.get(&row.get(0)?) {
                *format_counts.entry(format.clone()).or_insert(0) += 1;
                books[idx].formats.push(BookFormat { format, name, size });
            }
            Ok(())
        },
    )?;

    for book in &mut books {
        book.search_blob = search_blob(book);
    }

    Ok(CatalogSnapshot {
        readable: true,
        books,
        by_id,
        formats: format_counts,
        ..CatalogSnapshot::empty()
    })
}

/// Everything that a search looks through, prepared once to keep searching fast.
fn search_blob(book: &Book) -> String {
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
    blob.to_lowercase()
}

/// How many books there are for each name, the most frequent first.
fn count_facets<'a>(names: impl Iterator<Item = &'a String>) -> Vec<FacetCount> {
    let mut counts: HashMap<&String, usize> = HashMap::new();
    for name in names {
        *counts.entry(name).or_insert(0) += 1;
    }
    let mut list: Vec<FacetCount> = counts
        .into_iter()
        .map(|(name, count)| FacetCount {
            name: name.clone(),
            count,
        })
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
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::test_support::{TestDir, CALIBRE_SCHEMA};

    #[test]
    fn strips_html_comments_cleanly() {
        let raw = "<p>Hello &amp; <b>world</b>!</p><p>Second paragraph<br/>line 2</p>";
        assert_eq!(strip_html_to_text(raw), "Hello & world!\n\nSecond paragraph\n\nline 2");
    }

    #[test]
    fn loads_mock_calibre_db_read_only() {
        let dir = TestDir::new();
        let db_path = dir.join("metadata.db");
        Connection::open(&db_path)
            .unwrap()
            .execute_batch(&format!(
                "{CALIBRE_SCHEMA}
                 INSERT INTO books VALUES (1, 'Квантовая механика', 'Квантовая механика', '2026-01-01', '2004-01-01', 3.0, 'Landau', 'Landau/QM (1)', 'uuid-1', 1);
                 INSERT INTO authors VALUES (1, 'Л. Д. Ландау');
                 INSERT INTO books_authors_link VALUES (1, 1, 1);
                 INSERT INTO tags VALUES (1, 'Physics');
                 INSERT INTO books_tags_link VALUES (1, 1, 1);
                 INSERT INTO data VALUES (1, 1, 'DJVU', 123456, 'qm');"
            ))
            .unwrap();

        let store = CatalogStore::new(db_path.clone(), empty_state(&dir), 5);
        let snap = store.snapshot();
        assert!(snap.readable);
        assert_eq!(snap.books.len(), 1);
        let book = snap.get_book(1).unwrap();
        assert_eq!(book.title, "Квантовая механика");
        assert_eq!(book.authors, vec!["Л. Д. Ландау"]);
        assert!(matches_query(book, "ландау physics djvu"));
        assert_eq!(book.preferred_readable_format().unwrap().format, "DJVU");
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn set_len(path: &Path, len: u64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_len(len).unwrap();
    }

    fn library_with_one_book() -> (TestDir, PathBuf) {
        let dir = TestDir::new();
        let db = dir.join("metadata.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(CALIBRE_SCHEMA).unwrap();
        conn.execute("INSERT INTO books (id, title) VALUES (1, 'Notes')", [])
            .unwrap();
        (dir, db)
    }

    fn empty_state(dir: &Path) -> StateStore {
        StateStore::open(&dir.join("state.db")).unwrap()
    }

    /// A store that looks at the file on every call.
    fn eager_store(db: &Path) -> CatalogStore {
        let state = empty_state(db.parent().unwrap());
        let mut store = CatalogStore::new(db.to_path_buf(), state, 1);
        store.refresh_interval = Duration::ZERO;
        store
    }

    // Changing permissions leaves the size and modification time of the file as they were.
    #[test]
    fn loads_the_library_once_it_becomes_readable() {
        let (_dir, db) = library_with_one_book();
        set_mode(&db, 0o000);
        let store = eager_store(&db);
        assert!(!store.snapshot().readable);

        set_mode(&db, 0o644);
        let snap = store.snapshot();
        assert!(snap.readable);
        assert_eq!(snap.books.len(), 1);
    }

    #[test]
    fn keeps_the_books_but_reports_a_library_it_can_no_longer_read() {
        let (_dir, db) = library_with_one_book();
        let store = eager_store(&db);
        let intact = std::fs::read(&db).unwrap();

        let breakages: [(&str, &dyn Fn()); 3] = [
            ("missing", &|| std::fs::remove_file(&db).unwrap()),
            ("no permission", &|| set_mode(&db, 0o000)),
            ("cut short", &|| set_len(&db, 4096)),
        ];
        for (problem, break_it) in breakages {
            break_it();
            let snap = store.snapshot();
            assert!(!snap.readable, "{problem}");
            assert_eq!(snap.books.len(), 1, "{problem}");

            let _ = std::fs::remove_file(&db);
            std::fs::write(&db, &intact).unwrap();
            assert!(store.snapshot().readable, "repaired after: {problem}");
        }
    }

    #[test]
    fn a_table_that_cannot_be_read_is_not_taken_for_an_empty_one() {
        let (_dir, db) = library_with_one_book();
        let store = eager_store(&db);
        let change = |sql| Connection::open(&db).unwrap().execute_batch(sql).unwrap();

        change("INSERT INTO data VALUES (1, 1, 'PDF', 9, 'notes'), (2, 1, 'EPUB', 9, x'ff')");
        let snap = store.snapshot();
        assert!(snap.readable, "one unusable value only costs its own row");
        assert_eq!(snap.books[0].formats.len(), 1);

        change("DROP TABLE data");
        let snap = store.snapshot();
        assert!(!snap.readable);
        assert_eq!(snap.books[0].formats.len(), 1, "known formats stay");
    }
}
