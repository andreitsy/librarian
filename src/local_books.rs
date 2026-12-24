//! Writable book store managed directly by Librarian under `DATA_DIR/books/`.
//!
//! Keeps the Calibre directory strictly read-only while allowing books to be added,
//! augmented with extra formats/covers, or removed via the CLI and HTTP API.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use tracing::warn;

use crate::annotations::AnnotatedPdfs;
use crate::calibre::{Book, BookFormat, CatalogStore};
use crate::metadata;
use crate::routes::files::sanitize_filename;
use crate::state::{LocalBookFormatRecord, LocalBookRecord, StateStore};
use crate::temp_files::{remove_leftovers, TempPath};
use crate::time_util::now_rfc3339;

/// Minimum ID allocated for Librarian-managed local books so they stay well clear of Calibre IDs.
pub const LOCAL_BOOK_ID_FLOOR: i64 = 1_000_000;

#[derive(Clone, Debug, Default)]
pub struct NewLocalBook {
    pub title: Option<String>,
    pub authors: Option<String>,
    pub tags: Option<String>,
    pub series: Option<String>,
    pub series_index: Option<f64>,
    pub publisher: Option<String>,
    pub pubdate: Option<String>,
    pub languages: Option<String>,
    pub rating: Option<i64>,
    pub description: Option<String>,
    pub format: Option<String>,
    pub filename: Option<String>,
}

pub fn books_root(data_dir: &Path) -> PathBuf {
    data_dir.join("books")
}

/// Remove what was left when Librarian was stopped while a book was uploaded or copied.
pub fn remove_interrupted_uploads(data_dir: &Path) {
    remove_leftovers(&books_root(data_dir));
}

pub fn book_dir(data_dir: &Path, book_id: i64) -> PathBuf {
    books_root(data_dir).join(book_id.to_string())
}

/// Normalize and validate an ebook format label (e.g. `pdf` -> `PDF`).
pub fn normalize_format(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_start_matches('.').to_ascii_uppercase();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 12
            && trimmed.bytes().all(|b| b.is_ascii_alphanumeric()),
        "invalid format {raw:?}"
    );
    Ok(trimmed)
}

/// Infer `(format, filename_stem)` from an explicit format override and a source filename.
pub fn resolve_format_and_stem(
    explicit_format: Option<&str>,
    source_name: Option<&str>,
) -> Result<(String, String)> {
    let path = source_name.map(Path::new);
    let ext = path
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let format = match explicit_format.map(str::trim).filter(|s| !s.is_empty()) {
        Some(f) => normalize_format(f)?,
        None => match ext {
            Some(e) => normalize_format(e)?,
            None => bail!("could not determine book format; pass --format (e.g. PDF, DJVU, EPUB)"),
        },
    };

    let raw_stem = path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("book");
    let stem = sanitize_filename(raw_stem, 0);
    Ok((format, stem))
}

/// Add a brand-new book to `DATA_DIR/books/<id>/` from an already-staged temporary file.
pub fn add_book_from_staged(
    data_dir: &Path,
    catalog: &CatalogStore,
    state: &StateStore,
    staged_file: TempPath,
    meta: &NewLocalBook,
    staged_cover: Option<TempPath>,
) -> Result<Book> {
    let (format, stem) =
        resolve_format_and_stem(meta.format.as_deref(), meta.filename.as_deref())?;

    let title_raw = meta
        .title
        .as_deref()
        .map(|s| metadata::tidy("title", s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| stem.clone());

    // Build a temporary Book and validate/normalize every metadata field via `metadata::set`.
    let mut draft = Book::empty_local(0, String::new(), PathBuf::new());
    metadata::set(&mut draft, "title", &title_raw)?;
    if let Some(authors) = meta.authors.as_deref() {
        metadata::set(&mut draft, "authors", &metadata::tidy("authors", authors))?;
    }
    if let Some(tags) = meta.tags.as_deref() {
        metadata::set(&mut draft, "tags", &metadata::tidy("tags", tags))?;
    }
    if let Some(series) = meta.series.as_deref() {
        metadata::set(&mut draft, "series", &metadata::tidy("series", series))?;
    }
    if let Some(idx) = meta.series_index {
        ensure!(idx.is_finite(), "series_index must be a finite number");
        draft.series_index = idx;
    }
    if let Some(rating) = meta.rating {
        ensure!((1..=5).contains(&rating), "rating must be 1 to 5 stars");
        draft.rating = Some(rating);
    }
    if let Some(desc) = meta.description.as_deref() {
        metadata::set(
            &mut draft,
            "description",
            &metadata::tidy("description", desc),
        )?;
    }

    let file_size = std::fs::metadata(&*staged_file)?.len();
    ensure!(file_size > 0, "book file is empty");

    let snap = catalog.snapshot();
    let max_existing = snap.books.iter().map(|b| b.id).max().unwrap_or(0);
    let min_id = LOCAL_BOOK_ID_FLOOR.max(max_existing + 1);
    let book_id = state.reserve_local_book_id(min_id)?;

    let dir = book_dir(data_dir, book_id);
    std::fs::create_dir_all(books_root(data_dir))?;
    // Fails if the folder exists: whatever is in there belongs to another book.
    std::fs::create_dir(&dir)
        .with_context(|| format!("cannot create local book directory {}", dir.display()))?;

    let ext = format.to_ascii_lowercase();
    let file_stem = sanitize_filename(&stem, book_id);
    let dest_path = dir.join(format!("{file_stem}.{ext}"));
    let place_files = || -> Result<bool> {
        move_into_place(&staged_file, &dest_path)?;
        match &staged_cover {
            Some(cover) if std::fs::metadata(&**cover)?.len() > 0 => {
                move_into_place(cover, &dir.join("cover.jpg"))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    };
    let has_cover = match place_files() {
        Ok(has_cover) => has_cover,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }
    };

    let now = now_rfc3339();
    let uuid = generate_local_uuid(book_id);
    let publisher = meta
        .publisher
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let languages = meta
        .languages
        .as_deref()
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let pubdate = meta
        .pubdate
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();

    let record = LocalBookRecord {
        id: book_id,
        uuid,
        title: draft.title.clone(),
        title_sort: draft.title_sort.clone(),
        authors: metadata::get(&draft, "authors"),
        author_sort: draft.author_sort.clone(),
        tags: metadata::get(&draft, "tags"),
        series: draft.series.clone(),
        series_index: draft.series_index,
        publisher,
        languages,
        rating: draft.rating,
        pubdate,
        comment_text: draft.comment_text.clone(),
        has_cover,
        created_at: now.clone(),
        updated_at: now,
    };
    let fmt_record = LocalBookFormatRecord {
        format,
        filename: file_stem,
        size: file_size,
    };

    if let Err(err) = state.insert_local_book(&record, &fmt_record) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(err);
    }

    catalog.reload_now();
    catalog
        .snapshot()
        .get_book(book_id)
        .cloned()
        .context("newly added local book missing from catalog")
}

/// Add a new book from a local filesystem path (copying into `DATA_DIR/books/<id>/`).
pub fn add_book_from_file(
    data_dir: &Path,
    catalog: &CatalogStore,
    state: &StateStore,
    source_file: &Path,
    meta: &NewLocalBook,
    cover_file: Option<&Path>,
) -> Result<Book> {
    ensure!(
        source_file.is_file(),
        "book file not found: {}",
        source_file.display()
    );
    let root = books_root(data_dir);
    std::fs::create_dir_all(&root)?;

    let staged = TempPath::new_in(&root)?;
    std::fs::copy(source_file, &*staged)
        .with_context(|| format!("failed to copy {}", source_file.display()))?;

    let staged_cover = match cover_file {
        Some(path) => {
            ensure!(path.is_file(), "cover file not found: {}", path.display());
            let tmp = TempPath::new_in(&root)?;
            std::fs::copy(path, &*tmp)
                .with_context(|| format!("failed to copy cover {}", path.display()))?;
            Some(tmp)
        }
        None => None,
    };

    let mut effective = meta.clone();
    if effective.filename.is_none() {
        effective.filename = source_file
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned);
    }

    add_book_from_staged(data_dir, catalog, state, staged, &effective, staged_cover)
}

/// Attach or replace a format file on an existing Librarian-managed local book.
pub fn add_format_to_local_book(
    data_dir: &Path,
    catalog: &CatalogStore,
    state: &StateStore,
    book_id: i64,
    staged_file: TempPath,
    explicit_format: Option<&str>,
    source_name: Option<&str>,
) -> Result<Book> {
    let snap = catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        bail!("book #{book_id} not found");
    };
    ensure!(
        book.is_local(),
        "book #{book_id} belongs to the read-only Calibre library; cannot attach formats to it"
    );

    let (format, stem) = resolve_format_and_stem(explicit_format, source_name)?;
    let dir = book_dir(data_dir, book_id);
    std::fs::create_dir_all(&dir)?;

    let file_size = std::fs::metadata(&*staged_file)?.len();
    ensure!(file_size > 0, "book file is empty");

    let file_stem = sanitize_filename(&stem, book_id);
    let ext = format.to_ascii_lowercase();
    move_into_place(&staged_file, &dir.join(format!("{file_stem}.{ext}")))?;

    let previous = state.upsert_local_book_format(
        book_id,
        &LocalBookFormatRecord {
            format,
            filename: file_stem.clone(),
            size: file_size,
        },
    )?;
    if let Some(name) = previous.filter(|name| *name != file_stem) {
        let old = dir.join(format!("{name}.{ext}"));
        if let Err(error) = std::fs::remove_file(&old) {
            warn!(book_id, %error, path = %old.display(), "cannot remove the replaced file");
        }
    }

    catalog.reload_now();
    catalog
        .snapshot()
        .get_book(book_id)
        .cloned()
        .context("updated local book missing from catalog")
}

/// Set or replace the cover image of a Librarian-managed local book.
pub fn set_local_book_cover(
    data_dir: &Path,
    catalog: &CatalogStore,
    state: &StateStore,
    book_id: i64,
    staged_cover: TempPath,
) -> Result<()> {
    let snap = catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        bail!("book #{book_id} not found");
    };
    ensure!(
        book.is_local(),
        "book #{book_id} belongs to the read-only Calibre library; cannot replace its cover"
    );

    let cover_size = std::fs::metadata(&*staged_cover)?.len();
    ensure!(cover_size > 0, "cover file is empty");

    let dir = book_dir(data_dir, book_id);
    std::fs::create_dir_all(&dir)?;
    move_into_place(&staged_cover, &dir.join("cover.jpg"))?;
    state.set_local_book_has_cover(book_id, true)?;
    catalog.reload_now();
    Ok(())
}

/// Remove a Librarian-managed local book and all associated local state/files.
/// Strictly refuses to touch Calibre books.
pub fn remove_local_book(
    data_dir: &Path,
    pdf_cache_dir: &Path,
    catalog: &CatalogStore,
    state: &StateStore,
    annotations: &AnnotatedPdfs,
    book_id: i64,
) -> Result<()> {
    let snap = catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        bail!("book #{book_id} not found");
    };
    ensure!(
        book.is_local(),
        "book #{book_id} belongs to the read-only Calibre library and cannot be removed"
    );

    let _ = annotations.remove(book);
    if let Ok(Some(cache_file)) = state.delete_pdf_cache(book_id) {
        let _ = std::fs::remove_file(pdf_cache_dir.join(cache_file));
    }

    let deleted = state.delete_local_book(book_id, &book.uuid)?;
    ensure!(deleted, "local book #{book_id} was already removed");

    let dir = book_dir(data_dir, book_id);
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }

    catalog.reload_now();
    Ok(())
}

/// Convert a stored `LocalBookRecord` + formats into a catalog `Book`.
pub fn record_to_book(
    data_dir: &Path,
    rec: LocalBookRecord,
    fmts: Vec<LocalBookFormatRecord>,
) -> Book {
    let dir = book_dir(data_dir, rec.id);
    let mut book = Book::empty_local(rec.id, rec.uuid, dir);
    let _ = metadata::set(&mut book, "title", &rec.title);
    if !rec.title_sort.is_empty() {
        book.title_sort = rec.title_sort;
    }
    if !rec.authors.is_empty() {
        let _ = metadata::set(&mut book, "authors", &rec.authors);
    }
    if !rec.author_sort.is_empty() {
        book.author_sort = rec.author_sort;
    }
    if !rec.tags.is_empty() {
        let _ = metadata::set(&mut book, "tags", &rec.tags);
    }
    book.series = rec.series;
    book.series_index = rec.series_index;
    book.publisher = rec.publisher;
    book.languages = rec
        .languages
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    book.rating = rec.rating;
    book.pubdate = rec.pubdate;
    book.has_cover = rec.has_cover;
    book.comment_text = rec.comment_text;
    book.formats = fmts
        .into_iter()
        .map(|f| BookFormat {
            format: f.format,
            name: f.filename,
            size: f.size,
        })
        .collect();
    book
}

fn move_into_place(src: &Path, dst: &Path) -> Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(src, dst)?;
            let _ = std::fs::remove_file(src);
            Ok(())
        }
    }
}

fn generate_local_uuid(book_id: i64) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_i64(book_id);
    hasher.write_u64(seq);
    hasher.write_u128(nanos);
    let rand_bits = hasher.finish();
    format!("librarian-{book_id:x}-{nanos:x}-{rand_bits:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{names_in, TestApp, TestDir, SAMPLE_PDF};

    #[tokio::test]
    async fn local_book_lifecycle_and_readonly_calibre_protection() {
        let app = TestApp::new(&[]);
        let incoming = app.dir.join("incoming.pdf");
        let extra = app.dir.join("incoming.epub");
        let cover = app.dir.join("cover.jpg");
        std::fs::write(&incoming, SAMPLE_PDF).unwrap();
        std::fs::write(&extra, b"PK\x03\x04fake-epub").unwrap();
        std::fs::write(&cover, b"\xff\xd8\xff\xd9").unwrap();

        let meta = NewLocalBook {
            title: Some("Local Quantum Guide".into()),
            authors: Some("Ada Lovelace & Alan Turing".into()),
            tags: Some("Computing, Physics".into()),
            series: Some("Classics".into()),
            series_index: Some(2.0),
            publisher: Some("Self Published".into()),
            pubdate: Some("2025".into()),
            languages: Some("eng".into()),
            rating: Some(5),
            description: Some("Added directly via Librarian.".into()),
            ..Default::default()
        };

        let added = add_book_from_file(
            &app.state.config.data_dir,
            &app.state.catalog,
            &app.state.state,
            &incoming,
            &meta,
            Some(&cover),
        )
        .unwrap();
        assert!(added.id >= LOCAL_BOOK_ID_FLOOR);
        assert!(added.is_local());
        assert_eq!(added.title, "Local Quantum Guide");
        assert_eq!(added.authors, vec!["Ada Lovelace", "Alan Turing"]);
        assert_eq!(added.tags, vec!["Computing", "Physics"]);
        assert_eq!(added.series.as_deref(), Some("Classics"));
        assert_eq!(added.rating, Some(5));
        assert!(added.has_cover);

        // Attach a second format to the local book.
        let staged_extra = TempPath::new_in(&books_root(&app.state.config.data_dir)).unwrap();
        std::fs::copy(&extra, &*staged_extra).unwrap();
        let updated = add_format_to_local_book(
            &app.state.config.data_dir,
            &app.state.catalog,
            &app.state.state,
            added.id,
            staged_extra,
            None,
            Some("incoming.epub"),
        )
        .unwrap();
        assert_eq!(updated.formats.len(), 2);

        // Local book is visible in Web UI pages, download, PDF stream, and cover endpoints.
        assert_eq!(
            app.get(&format!("/books/{}", added.id)).await.status,
            axum::http::StatusCode::OK
        );
        assert_eq!(
            app.get(&format!("/books/{}/file.pdf", added.id)).await.body,
            SAMPLE_PDF
        );
        assert_eq!(
            app.get(&format!("/books/{}/download/EPUB", added.id))
                .await
                .body,
            b"PK\x03\x04fake-epub"
        );
        assert_eq!(
            app.get(&format!("/books/{}/cover", added.id)).await.body,
            b"\xff\xd8\xff\xd9"
        );

        // Removing a Calibre book is strictly refused.
        let err = remove_local_book(
            &app.state.config.data_dir,
            &app.state.config.pdf_cache_dir,
            &app.state.catalog,
            &app.state.state,
            &app.state.annotations,
            1,
        )
        .unwrap_err();
        assert!(err.to_string().contains("read-only Calibre"));

        // Removing the local book cleans up DB and disk.
        remove_local_book(
            &app.state.config.data_dir,
            &app.state.config.pdf_cache_dir,
            &app.state.catalog,
            &app.state.state,
            &app.state.annotations,
            added.id,
        )
        .unwrap();
        assert!(app.state.catalog.snapshot().get_book(added.id).is_none());
        assert!(!book_dir(&app.state.config.data_dir, added.id).exists());
    }

    #[test]
    fn books_added_at_the_same_time_all_keep_their_files() {
        let dir = TestDir::new();
        let data_dir = dir.join("data");
        let src = dir.join("in.pdf");
        std::fs::write(&src, SAMPLE_PDF).unwrap();
        StateStore::open(&data_dir.join("state.db")).unwrap();
        // Each with its own database connection, like the server and commands next to it.
        let add_some = || {
            let state = StateStore::open(&data_dir.join("state.db")).unwrap();
            let db = dir.join("no-calibre/metadata.db");
            let catalog = CatalogStore::new(db, data_dir.clone(), state.clone(), 1);
            for _ in 0..10 {
                let meta = NewLocalBook::default();
                add_book_from_file(&data_dir, &catalog, &state, &src, &meta, None).unwrap();
            }
            catalog
        };
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(add_some);
            }
        });

        let state = StateStore::open(&data_dir.join("state.db")).unwrap();
        let books = state.list_local_books().unwrap();
        assert_eq!(books.len(), 40);
        for (book, _) in &books {
            let file = book_dir(&data_dir, book.id).join("in.pdf");
            assert_eq!(std::fs::read(file).unwrap(), SAMPLE_PDF, "book {}", book.id);
        }

        let newest = books[0].0.clone();
        assert!(state.delete_local_book(newest.id, &newest.uuid).unwrap());
        assert_eq!(state.reserve_local_book_id(0).unwrap(), newest.id + 1);
    }

    #[test]
    fn a_start_removes_interrupted_uploads_but_no_books() {
        let dir = TestDir::new();
        let root = books_root(&dir);
        std::fs::create_dir_all(book_dir(&dir, 1_000_000)).unwrap();
        std::fs::write(book_dir(&dir, 1_000_000).join("a.pdf"), SAMPLE_PDF).unwrap();
        let upload = TempPath::new_in(&root).unwrap();
        std::fs::write(&*upload, b"%PDF-").unwrap();
        std::mem::forget(upload);

        remove_interrupted_uploads(&dir);
        assert_eq!(names_in(&root), ["1000000"]);
        assert_eq!(names_in(&book_dir(&dir, 1_000_000)), ["a.pdf"]);
    }

    #[tokio::test]
    async fn a_replaced_format_leaves_no_old_file() {
        let app = TestApp::new(&[]);
        let post = async |uri: &str, body: &'static [u8]| {
            let req = axum::http::Request::post(uri);
            app.send(req.body(axum::body::Body::from(body)).unwrap())
                .await
                .json()
        };
        let id = post("/api/books?filename=one.pdf", SAMPLE_PDF).await["id"].clone();
        let formats = format!("/api/books/{id}/formats");
        post(&format!("{formats}?filename=one.epub"), b"epub").await;
        let dir = book_dir(&app.state.config.data_dir, id.as_i64().unwrap());

        for (name, new) in [("two.pdf", &b"%PDF- new"[..]), ("two.pdf", b"%PDF- newer")] {
            post(&format!("{formats}?filename={name}"), new).await;
            let mut names = names_in(&dir);
            names.sort();
            assert_eq!(names, ["one.epub", "two.pdf"]);
            let shown = app.get(&format!("/books/{id}/download/PDF")).await;
            assert_eq!(shown.body, new);
        }
    }

    #[test]
    fn separate_catalog_store_detects_local_book_via_state_revision_and_works_without_calibre() {
        let dir = TestDir::new();
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let state = StateStore::open(&data_dir.join("state.db")).unwrap();
        let missing_calibre_db = dir.join("no-calibre/metadata.db");

        // Two separate CatalogStore handles pointing at the same state.db (simulating server + CLI).
        let server_catalog =
            CatalogStore::new(missing_calibre_db.clone(), data_dir.clone(), state.clone(), 1);
        let cli_catalog = CatalogStore::new(missing_calibre_db, data_dir.clone(), state.clone(), 1);
        assert!(!server_catalog.snapshot().readable);
        assert!(server_catalog.snapshot().books.is_empty());

        let src = dir.join("standalone.pdf");
        std::fs::write(&src, SAMPLE_PDF).unwrap();
        let added = add_book_from_file(
            &data_dir,
            &cli_catalog,
            &state,
            &src,
            &NewLocalBook {
                title: Some("Standalone Book".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();

        // Reloading the server catalog sees the new local book via state_db catalog_revision.
        server_catalog.reload();
        let snap = server_catalog.snapshot();
        assert_eq!(snap.books.len(), 1);
        assert_eq!(snap.get_book(added.id).unwrap().title, "Standalone Book");
    }
}
