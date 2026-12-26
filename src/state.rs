use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::calibre::CatalogSnapshot;
use crate::time_util::{format_rfc3339, now_rfc3339};

const CURRENT_SCHEMA_VERSION: i64 = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadingProgress {
    pub book_id: i64,
    pub book_uuid: String,
    pub current_page: i64,
    pub total_pages: Option<i64>,
    pub zoom: String,
    pub is_finished: bool,
    pub updated_at: String,
}

impl ReadingProgress {
    pub fn percent(&self) -> u8 {
        match self.total_pages {
            Some(total) if total > 0 => {
                let pct = ((self.current_page.max(0) as f64 / total as f64) * 100.0).round();
                pct.clamp(0.0, 100.0) as u8
            }
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: i64,
    pub book_id: i64,
    pub page: i64,
    pub label: String,
    pub created_at: String,
}

/// A comment on a book or on one of its pages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Note {
    pub id: i64,
    pub page: Option<i64>,
    /// Markdown.
    pub body: String,
    pub updated_at: String,
    /// Monotonic revision, bumped on every change so stale edits/deletes are refused even within
    /// the same second.
    pub version: i64,
}

impl Note {
    pub fn seen(&self) -> String {
        self.version.to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteNoteResult {
    Deleted,
    NotFound,
    Conflict,
}

/// A book added directly to Librarian (stored under `DATA_DIR/books/<id>/`), keeping Calibre `:ro`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalBookRecord {
    pub id: i64,
    pub uuid: String,
    pub title: String,
    pub title_sort: String,
    pub authors: String,
    pub author_sort: String,
    pub tags: String,
    pub series: Option<String>,
    pub series_index: f64,
    pub publisher: Option<String>,
    pub languages: String,
    pub rating: Option<i64>,
    pub pubdate: String,
    pub comment_text: String,
    pub has_cover: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// A format file attached to a Librarian-managed local book.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalBookFormatRecord {
    pub format: String,
    pub filename: String,
    pub size: u64,
}

/// A field of a book's metadata that has another value than in Calibre. See `metadata.rs`.
#[derive(Clone, Debug)]
pub struct Override {
    pub book_id: i64,
    pub book_uuid: String,
    pub field: String,
    pub value: String,
}

#[derive(Clone, Debug)]
pub struct PdfCacheEntry {
    pub source_format: String,
    pub source_mtime: i64,
    pub source_size: u64,
    pub cache_filename: String,
}

/// Which book, and which version of its file, an annotated copy was made from.
#[derive(Clone, Debug)]
pub struct AnnotatedPdf {
    pub book_uuid: String,
    pub source: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CacheStats {
    pub cached_pdfs: usize,
    pub cache_bytes: u64,
}

#[derive(Clone)]
pub struct StateStore {
    conn: Arc<Mutex<Connection>>,
}

impl StateStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let mut conn = Connection::open(path)
            .with_context(|| format!("failed to open state DB at {}", path.display()))?;

        // FULL ensures every committed write is synced to disk before Librarian says "Saved".
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )?;

        migrate(&mut conn)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Fill in `book_uuid` on rows migrated from older versions where `book_uuid` was not stored
    /// and could not be inferred from other tables in `state.db`.
    pub fn backfill_book_uuids(&self, books: &[(i64, String)]) -> Result<()> {
        if books.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let needs_backfill: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM notes WHERE book_uuid = '')
                 OR EXISTS(SELECT 1 FROM bookmarks WHERE book_uuid = '')
                 OR EXISTS(SELECT 1 FROM favorites WHERE book_uuid = '')
                 OR EXISTS(SELECT 1 FROM reading_progress WHERE book_uuid = '')
                 OR EXISTS(SELECT 1 FROM metadata_overrides WHERE book_uuid = '')
                 OR EXISTS(SELECT 1 FROM annotated_pdfs WHERE book_uuid = '')",
            [],
            |r| r.get::<_, i64>(0).map(|v| v != 0),
        )?;
        if !needs_backfill {
            return Ok(());
        }

        let tx = conn.transaction()?;
        for (book_id, uuid) in books {
            if uuid.is_empty() {
                continue;
            }
            tx.execute(
                "UPDATE notes SET book_uuid = ?2 WHERE book_id = ?1 AND book_uuid = ''",
                params![book_id, uuid],
            )?;
            tx.execute(
                "UPDATE bookmarks SET book_uuid = ?2 WHERE book_id = ?1 AND book_uuid = ''",
                params![book_id, uuid],
            )?;
            for table in [
                "favorites",
                "reading_progress",
                "metadata_overrides",
                "annotated_pdfs",
            ] {
                tx.execute(
                    &format!(
                        "UPDATE OR IGNORE {table} SET book_uuid = ?2 WHERE book_id = ?1 AND book_uuid = ''"
                    ),
                    params![book_id, uuid],
                )?;
                tx.execute(
                    &format!("DELETE FROM {table} WHERE book_id = ?1 AND book_uuid = ''"),
                    params![book_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_progress(&self, book_id: i64, book_uuid: &str) -> Result<Option<ReadingProgress>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.query_row(
            "SELECT book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at
             FROM reading_progress WHERE book_id = ?1 AND book_uuid = ?2",
            params![book_id, book_uuid],
            row_to_progress,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn get_all_progress(&self) -> Result<HashMap<(i64, String), ReadingProgress>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at
             FROM reading_progress",
        )?;
        let rows = stmt.query_map([], row_to_progress)?;
        let mut out = HashMap::new();
        for row in rows {
            let p = row?;
            out.insert((p.book_id, p.book_uuid.clone()), p);
        }
        Ok(out)
    }

    #[cfg(test)]
    pub fn get_continue_reading(&self, limit: usize) -> Result<Vec<ReadingProgress>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at
             FROM reading_progress
             WHERE is_finished = 0
             ORDER BY updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_progress)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_progress(
        &self,
        book_id: i64,
        book_uuid: &str,
        current_page: i64,
        total_pages: Option<i64>,
        zoom: Option<&str>,
        is_finished: Option<bool>,
    ) -> Result<ReadingProgress> {
        let now = now_rfc3339();
        let page = current_page.max(1);
        let conn = self.conn.lock().expect("state db mutex poisoned");

        let existing = conn
            .query_row(
                "SELECT book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at
                 FROM reading_progress WHERE book_id = ?1 AND book_uuid = ?2",
                params![book_id, book_uuid],
                row_to_progress,
            )
            .optional()?;

        let resolved_total = total_pages.or_else(|| existing.as_ref().and_then(|e| e.total_pages));
        let resolved_zoom = zoom
            .filter(|z| !z.trim().is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| existing.as_ref().map(|e| e.zoom.clone()))
            .unwrap_or_else(|| "page-width".to_string());
        // Arriving at the last page finishes a book, and leaving it again undoes that. Anywhere else
        // the flag was set by hand, so page turns don't touch it.
        let at_end = |page: i64, total: Option<i64>| total.is_some_and(|t| t > 1 && page >= t);
        let was_at_end = existing
            .as_ref()
            .is_some_and(|e| at_end(e.current_page, e.total_pages));
        let is_at_end = at_end(page, resolved_total);
        let resolved_finished = is_finished.unwrap_or(if is_at_end == was_at_end {
            existing.as_ref().is_some_and(|e| e.is_finished)
        } else {
            is_at_end
        });

        conn.execute(
            "INSERT INTO reading_progress (book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(book_id, book_uuid) DO UPDATE SET
                 current_page = excluded.current_page,
                 total_pages = COALESCE(excluded.total_pages, reading_progress.total_pages),
                 zoom = excluded.zoom,
                 is_finished = excluded.is_finished,
                 updated_at = excluded.updated_at",
            params![
                book_id,
                book_uuid,
                page,
                resolved_total,
                resolved_zoom,
                i64::from(resolved_finished),
                now,
            ],
        )?;

        Ok(ReadingProgress {
            book_id,
            book_uuid: book_uuid.to_string(),
            current_page: page,
            total_pages: resolved_total,
            zoom: resolved_zoom,
            is_finished: resolved_finished,
            updated_at: now,
        })
    }

    /// Mark a book as finished, or as still being read. Returns the new value.
    pub fn toggle_finished(&self, book_id: i64, book_uuid: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let finished: Option<i64> = conn
            .query_row(
                "UPDATE reading_progress SET is_finished = 1 - is_finished
                 WHERE book_id = ?1 AND book_uuid = ?2 RETURNING is_finished",
                params![book_id, book_uuid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(finished == Some(1))
    }

    /// Forget the reading progress, as if the book had never been opened.
    pub fn delete_progress(&self, book_id: i64, book_uuid: &str) -> Result<()> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "DELETE FROM reading_progress WHERE book_id = ?1 AND book_uuid = ?2",
            params![book_id, book_uuid],
        )?;
        Ok(())
    }

    pub fn get_annotated_pdf(&self, book_id: i64, book_uuid: &str) -> Result<Option<AnnotatedPdf>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.query_row(
            "SELECT book_uuid, source FROM annotated_pdfs WHERE book_id = ?1 AND book_uuid = ?2",
            params![book_id, book_uuid],
            |r| {
                Ok(AnnotatedPdf {
                    book_uuid: r.get(0)?,
                    source: r.get(1)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_annotated_pdfs(&self) -> Result<Vec<(i64, AnnotatedPdf)>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare("SELECT book_id, book_uuid, source FROM annotated_pdfs")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                AnnotatedPdf {
                    book_uuid: r.get(1)?,
                    source: r.get(2)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_annotated_pdf(&self, book_id: i64, pdf: &AnnotatedPdf) -> Result<()> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO annotated_pdfs (book_id, book_uuid, source)
             VALUES (?1, ?2, ?3)",
            params![book_id, pdf.book_uuid, pdf.source],
        )?;
        Ok(())
    }

    pub fn delete_annotated_pdf(&self, book_id: i64, book_uuid: &str) -> Result<()> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "DELETE FROM annotated_pdfs WHERE book_id = ?1 AND book_uuid = ?2",
            params![book_id, book_uuid],
        )?;
        Ok(())
    }

    pub fn catalog_revision(&self) -> Result<i64> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let rev: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'catalog_revision'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(rev.and_then(|s| s.parse().ok()).unwrap_or(0))
    }

    /// Reserve an ID of at least `min_id` for a new book. No other process gets the same one, and it
    /// isn't given out again after the book is removed.
    pub fn reserve_local_book_id(&self, min_id: i64) -> Result<i64> {
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let last: i64 = tx.query_row(
            "SELECT MAX(COALESCE((SELECT MAX(id) FROM local_books), 0),
                        COALESCE((SELECT CAST(value AS INTEGER) FROM meta
                                  WHERE key = 'last_local_book_id'), 0))",
            [],
            |r| r.get(0),
        )?;
        let id = min_id.max(last + 1);
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_local_book_id', ?1)",
            params![id.to_string()],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn list_local_books(&self) -> Result<Vec<(LocalBookRecord, Vec<LocalBookFormatRecord>)>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, uuid, title, title_sort, authors, author_sort, tags, series,
                    series_index, publisher, languages, rating, pubdate, comment_text,
                    has_cover, created_at, updated_at
             FROM local_books
             ORDER BY id DESC",
        )?;
        let books: Vec<LocalBookRecord> = stmt
            .query_map([], |r| {
                Ok(LocalBookRecord {
                    id: r.get(0)?,
                    uuid: r.get(1)?,
                    title: r.get(2)?,
                    title_sort: r.get(3)?,
                    authors: r.get(4)?,
                    author_sort: r.get(5)?,
                    tags: r.get(6)?,
                    series: r.get(7)?,
                    series_index: r.get(8)?,
                    publisher: r.get(9)?,
                    languages: r.get(10)?,
                    rating: r.get(11)?,
                    pubdate: r.get(12)?,
                    comment_text: r.get(13)?,
                    has_cover: r.get::<_, i64>(14)? != 0,
                    created_at: r.get(15)?,
                    updated_at: r.get(16)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);

        let mut fmt_stmt = conn.prepare(
            "SELECT book_id, format, filename, size
             FROM local_book_formats
             ORDER BY format ASC",
        )?;
        let mut fmts_by_book: HashMap<i64, Vec<LocalBookFormatRecord>> = HashMap::new();
        let rows = fmt_stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                LocalBookFormatRecord {
                    format: r.get(1)?,
                    filename: r.get(2)?,
                    size: r.get::<_, i64>(3)?.max(0) as u64,
                },
            ))
        })?;
        for row in rows {
            let (bid, fmt) = row?;
            fmts_by_book.entry(bid).or_default().push(fmt);
        }

        Ok(books
            .into_iter()
            .map(|b| {
                let fmts = fmts_by_book.remove(&b.id).unwrap_or_default();
                (b, fmts)
            })
            .collect())
    }

    pub fn insert_local_book(
        &self,
        book: &LocalBookRecord,
        format: &LocalBookFormatRecord,
    ) -> Result<()> {
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO local_books (
                id, uuid, title, title_sort, authors, author_sort, tags, series,
                series_index, publisher, languages, rating, pubdate, comment_text,
                has_cover, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                book.id,
                book.uuid,
                book.title,
                book.title_sort,
                book.authors,
                book.author_sort,
                book.tags,
                book.series,
                book.series_index,
                book.publisher,
                book.languages,
                book.rating,
                book.pubdate,
                book.comment_text,
                i64::from(book.has_cover),
                book.created_at,
                book.updated_at,
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO local_book_formats (book_id, format, filename, size)
             VALUES (?1, ?2, ?3, ?4)",
            params![book.id, format.format, format.filename, format.size as i64],
        )?;
        bump_catalog_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Returns the name of the file that this one replaces.
    pub fn upsert_local_book_format(
        &self,
        book_id: i64,
        format: &LocalBookFormatRecord,
    ) -> Result<Option<String>> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = tx
            .query_row(
                "SELECT filename FROM local_book_formats WHERE book_id = ?1 AND format = ?2",
                params![book_id, format.format],
                |r| r.get(0),
            )
            .optional()?;
        tx.execute(
            "INSERT OR REPLACE INTO local_book_formats (book_id, format, filename, size)
             VALUES (?1, ?2, ?3, ?4)",
            params![book_id, format.format, format.filename, format.size as i64],
        )?;
        tx.execute(
            "UPDATE local_books SET updated_at = ?2 WHERE id = ?1",
            params![book_id, now],
        )?;
        bump_catalog_revision(&tx)?;
        tx.commit()?;
        Ok(previous)
    }

    pub fn set_local_book_has_cover(&self, book_id: i64, has_cover: bool) -> Result<()> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE local_books SET has_cover = ?2, updated_at = ?3 WHERE id = ?1",
            params![book_id, i64::from(has_cover), now],
        )?;
        bump_catalog_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_local_book(&self, book_id: i64, book_uuid: &str) -> Result<bool> {
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let tx = conn.transaction()?;
        let deleted = tx.execute(
            "DELETE FROM local_books WHERE id = ?1 AND uuid = ?2",
            params![book_id, book_uuid],
        )?;
        if deleted > 0 {
            for table in [
                "reading_progress",
                "bookmarks",
                "notes",
                "favorites",
                "metadata_overrides",
                "annotated_pdfs",
            ] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE book_id = ?1 AND book_uuid = ?2"),
                    params![book_id, book_uuid],
                )?;
            }
            tx.execute("DELETE FROM pdf_cache WHERE book_id = ?1", params![book_id])?;
            bump_catalog_revision(&tx)?;
        }
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn list_bookmarks(&self, book_id: i64, book_uuid: &str) -> Result<Vec<Bookmark>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, book_id, page, label, created_at
             FROM bookmarks
             WHERE book_id = ?1 AND book_uuid = ?2
             ORDER BY page ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![book_id, book_uuid], |r| {
            Ok(Bookmark {
                id: r.get(0)?,
                book_id: r.get(1)?,
                page: r.get(2)?,
                label: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn add_bookmark(
        &self,
        book_id: i64,
        book_uuid: &str,
        page: i64,
        label: &str,
    ) -> Result<Bookmark> {
        let now = now_rfc3339();
        let page = page.max(1);
        let clean_label = label.trim().to_string();
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "INSERT INTO bookmarks (book_id, book_uuid, page, label, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![book_id, book_uuid, page, clean_label, now],
        )?;
        let id = conn.last_insert_rowid();
        Ok(Bookmark {
            id,
            book_id,
            page,
            label: clean_label,
            created_at: now,
        })
    }

    pub fn delete_bookmark(&self, bookmark_id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let n = conn.execute("DELETE FROM bookmarks WHERE id = ?1", params![bookmark_id])?;
        Ok(n > 0)
    }

    /// Notes on the book as a whole come first, then those on its pages.
    pub fn list_notes(&self, book_id: i64, book_uuid: &str) -> Result<Vec<Note>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, page, body, updated_at, version FROM notes
             WHERE book_id = ?1 AND book_uuid = ?2 ORDER BY page, id",
        )?;
        let rows = stmt.query_map(params![book_id, book_uuid], |r| {
            Ok(Note {
                id: r.get(0)?,
                page: r.get(1)?,
                body: r.get(2)?,
                updated_at: r.get(3)?,
                version: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn get_note(&self, book_id: i64, book_uuid: &str, id: i64) -> Result<Option<Note>> {
        Ok(self
            .list_notes(book_id, book_uuid)?
            .into_iter()
            .find(|note| note.id == id))
    }

    pub fn add_note(
        &self,
        book_id: i64,
        book_uuid: &str,
        page: Option<i64>,
        body: String,
    ) -> Result<Note> {
        let now = now_rfc3339();
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "INSERT INTO notes (book_id, book_uuid, page, body, created_at, updated_at, version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, 1)",
            params![book_id, book_uuid, page, body, now],
        )?;
        Ok(Note {
            id: conn.last_insert_rowid(),
            page,
            body,
            updated_at: now,
            version: 1,
        })
    }

    /// Change a note that was last seen at `seen`. Returns `None`, and leaves the note alone, if
    /// it was changed again or deleted since then.
    pub fn update_note(
        &self,
        book_id: i64,
        book_uuid: &str,
        id: i64,
        seen: &str,
        page: Option<i64>,
        body: String,
    ) -> Result<Option<Note>> {
        let Ok(seen_version) = seen.parse::<i64>() else {
            return Ok(None);
        };
        let now = now_rfc3339();
        let next_version = seen_version.saturating_add(1);
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let changed = conn.execute(
            "UPDATE notes SET page = ?5, body = ?6, updated_at = ?7, version = ?8
             WHERE id = ?2 AND book_id = ?1 AND book_uuid = ?3 AND version = ?4",
            params![
                book_id,
                id,
                book_uuid,
                seen_version,
                page,
                body,
                now,
                next_version
            ],
        )?;
        Ok((changed == 1).then_some(Note {
            id,
            page,
            body,
            updated_at: now,
            version: next_version,
        }))
    }

    /// Delete a note only if it is still at `seen`. If it was changed since then, refuse without
    /// deleting so newer text written on another device is not lost.
    pub fn delete_note(
        &self,
        book_id: i64,
        book_uuid: &str,
        id: i64,
        seen: &str,
    ) -> Result<DeleteNoteResult> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        if let Ok(seen_version) = seen.parse::<i64>() {
            let deleted = conn.execute(
                "DELETE FROM notes WHERE id = ?1 AND book_id = ?2 AND book_uuid = ?3 AND version = ?4",
                params![id, book_id, book_uuid, seen_version],
            )?;
            if deleted == 1 {
                return Ok(DeleteNoteResult::Deleted);
            }
        }
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM notes WHERE id = ?1 AND book_id = ?2 AND book_uuid = ?3",
                params![id, book_id, book_uuid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(if exists.is_some() {
            DeleteNoteResult::Conflict
        } else {
            DeleteNoteResult::NotFound
        })
    }

    pub fn list_overrides(&self) -> Result<Vec<Override>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT book_id, book_uuid, field, value FROM metadata_overrides")?;
        let rows = stmt.query_map([], |r| {
            Ok(Override {
                book_id: r.get(0)?,
                book_uuid: r.get(1)?,
                field: r.get(2)?,
                value: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Give fields of a book another value, or go back to Calibre's where the value is `None`.
    pub fn set_overrides(
        &self,
        book_id: i64,
        book_uuid: &str,
        fields: &[(&str, Option<String>)],
    ) -> Result<()> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let tx = conn.transaction()?;
        for (field, value) in fields {
            match value {
                Some(value) => tx.execute(
                    "INSERT OR REPLACE INTO metadata_overrides
                         (book_id, book_uuid, field, value, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![book_id, book_uuid, field, value, now],
                )?,
                None => tx.execute(
                    "DELETE FROM metadata_overrides
                     WHERE book_id = ?1 AND book_uuid = ?2 AND field = ?3",
                    params![book_id, book_uuid, field],
                )?,
            };
        }
        bump_catalog_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_overrides(&self, book_id: i64, book_uuid: &str) -> Result<()> {
        let mut conn = self.conn.lock().expect("state db mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM metadata_overrides WHERE book_id = ?1 AND book_uuid = ?2",
            params![book_id, book_uuid],
        )?;
        bump_catalog_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_favorites(&self) -> Result<HashSet<(i64, String)>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare("SELECT book_id, book_uuid FROM favorites")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut set = HashSet::new();
        for row in rows {
            set.insert(row?);
        }
        Ok(set)
    }

    pub fn is_favorite(&self, book_id: i64, book_uuid: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM favorites WHERE book_id = ?1 AND book_uuid = ?2",
                params![book_id, book_uuid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn toggle_favorite(&self, book_id: i64, book_uuid: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM favorites WHERE book_id = ?1 AND book_uuid = ?2",
                params![book_id, book_uuid],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            conn.execute(
                "DELETE FROM favorites WHERE book_id = ?1 AND book_uuid = ?2",
                params![book_id, book_uuid],
            )?;
            Ok(false)
        } else {
            conn.execute(
                "INSERT INTO favorites (book_id, book_uuid, created_at) VALUES (?1, ?2, ?3)",
                params![book_id, book_uuid, now_rfc3339()],
            )?;
            Ok(true)
        }
    }

    pub fn set_favorite(&self, book_id: i64, book_uuid: &str, favorite: bool) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        if favorite {
            conn.execute(
                "INSERT OR IGNORE INTO favorites (book_id, book_uuid, created_at) VALUES (?1, ?2, ?3)",
                params![book_id, book_uuid, now_rfc3339()],
            )?;
            Ok(true)
        } else {
            conn.execute(
                "DELETE FROM favorites WHERE book_id = ?1 AND book_uuid = ?2",
                params![book_id, book_uuid],
            )?;
            Ok(false)
        }
    }

    pub fn delete_pdf_cache(&self, book_id: i64) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let filename: Option<String> = conn
            .query_row(
                "SELECT cache_filename FROM pdf_cache WHERE book_id = ?1",
                params![book_id],
                |r| r.get(0),
            )
            .optional()?;
        if filename.is_some() {
            conn.execute("DELETE FROM pdf_cache WHERE book_id = ?1", params![book_id])?;
        }
        Ok(filename)
    }

    pub fn get_pdf_cache(&self, book_id: i64) -> Result<Option<PdfCacheEntry>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.query_row(
            "SELECT source_format, source_mtime, source_size, cache_filename
             FROM pdf_cache WHERE book_id = ?1",
            params![book_id],
            |r| {
                Ok(PdfCacheEntry {
                    source_format: r.get(0)?,
                    source_mtime: r.get(1)?,
                    source_size: r.get::<_, i64>(2)?.max(0) as u64,
                    cache_filename: r.get(3)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Note that a converted PDF is in use. The reader asks for a book in many small parts, and each
    /// change waits for the disk, so this is only accurate to a minute.
    pub fn touch_pdf_cache(&self, book_id: i64) -> Result<()> {
        let now = SystemTime::now();
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "UPDATE pdf_cache SET last_accessed_at = ?1
             WHERE book_id = ?2 AND last_accessed_at NOT BETWEEN ?3 AND ?1",
            params![
                format_rfc3339(now),
                book_id,
                format_rfc3339(now - Duration::from_secs(60)),
            ],
        )?;
        Ok(())
    }

    pub fn upsert_pdf_cache(
        &self,
        book_id: i64,
        source_format: &str,
        source_mtime: i64,
        source_size: u64,
        cache_filename: &str,
        pdf_size: u64,
    ) -> Result<()> {
        let now = now_rfc3339();
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "INSERT INTO pdf_cache (book_id, source_format, source_mtime, source_size, cache_filename, pdf_size, created_at, last_accessed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(book_id) DO UPDATE SET
                 source_format = excluded.source_format,
                 source_mtime = excluded.source_mtime,
                 source_size = excluded.source_size,
                 cache_filename = excluded.cache_filename,
                 pdf_size = excluded.pdf_size,
                 last_accessed_at = excluded.last_accessed_at",
            params![
                book_id,
                source_format,
                source_mtime,
                source_size as i64,
                cache_filename,
                pdf_size as i64,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn evict_pdf_cache_lru(&self, cache_dir: &Path, max_mib: u64, keep_book_id: i64) -> Result<()> {
        if max_mib == 0 {
            return Ok(());
        }
        let max_bytes = max_mib.saturating_mul(1024 * 1024);
        let conn = self.conn.lock().expect("state db mutex poisoned");

        let mut total_bytes: u64 = conn
            .query_row("SELECT COALESCE(SUM(pdf_size), 0) FROM pdf_cache", [], |r| {
                r.get::<_, i64>(0)
            })?
            .max(0) as u64;

        if total_bytes <= max_bytes {
            return Ok(());
        }

        let mut stmt = conn.prepare(
            "SELECT book_id, cache_filename, pdf_size
             FROM pdf_cache
             WHERE book_id != ?1
             ORDER BY last_accessed_at ASC",
        )?;
        let candidates: Vec<(i64, String, u64)> = stmt
            .query_map(params![keep_book_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?.max(0) as u64,
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);

        for (bid, filename, size) in candidates {
            if total_bytes <= max_bytes {
                break;
            }
            let _ = std::fs::remove_file(cache_dir.join(&filename));
            conn.execute("DELETE FROM pdf_cache WHERE book_id = ?1", params![bid])?;
            total_bytes = total_bytes.saturating_sub(size);
            info!(book_id = bid, filename, "evicted LRU cached PDF");
        }
        Ok(())
    }

    /// Books in progress, favorites and the PDF cache. Only counts books that are in the library:
    /// an ID can also have entries from books that had it before.
    pub fn stats(&self, books: &CatalogSnapshot) -> Result<(usize, usize, CacheStats)> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let count = |sql: &str| -> Result<usize> {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query([])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                let (id, uuid): (i64, String) = (row.get(0)?, row.get(1)?);
                count += usize::from(books.get_book(id).is_some_and(|book| book.uuid == uuid));
            }
            Ok(count)
        };
        let in_progress =
            count("SELECT book_id, book_uuid FROM reading_progress WHERE is_finished = 0")?;
        let favorites = count("SELECT book_id, book_uuid FROM favorites")?;
        let (cached_pdfs, cache_bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(pdf_size), 0) FROM pdf_cache",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((
            in_progress,
            favorites,
            CacheStats {
                cached_pdfs: cached_pdfs.max(0) as usize,
                cache_bytes: cache_bytes.max(0) as u64,
            },
        ))
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current > CURRENT_SCHEMA_VERSION {
        bail!(
            "state.db schema version {current} is newer than supported ({CURRENT_SCHEMA_VERSION})"
        );
    }

    type MigrationStep = (i64, fn(&Transaction<'_>) -> Result<()>);
    let steps: &[MigrationStep] = &[
        (1, migrate_v1_initial_schema),
        (2, migrate_v2_book_uuids_and_note_version),
        (3, migrate_v3_local_books),
    ];

    for &(target, step) in steps {
        if current < target {
            // The CLI and the server can open the database at the same time.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now_at: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if now_at >= target {
                continue;
            }
            step(&tx).with_context(|| format!("failed to migrate state.db to version {target}"))?;
            tx.pragma_update(None, "user_version", target)?;
            tx.commit()?;
            info!(schema_version = target, "migrated state.db");
        }
    }

    Ok(())
}

fn migrate_v1_initial_schema(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS reading_progress (
             book_id       INTEGER PRIMARY KEY,
             book_uuid     TEXT NOT NULL,
             current_page  INTEGER NOT NULL DEFAULT 1,
             total_pages   INTEGER,
             zoom          TEXT NOT NULL DEFAULT 'page-width',
             is_finished   INTEGER NOT NULL DEFAULT 0,
             updated_at    TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_progress_updated ON reading_progress(updated_at DESC);

         CREATE TABLE IF NOT EXISTS bookmarks (
             id            INTEGER PRIMARY KEY AUTOINCREMENT,
             book_id       INTEGER NOT NULL,
             page          INTEGER NOT NULL,
             label         TEXT NOT NULL DEFAULT '',
             created_at    TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_bookmarks_book ON bookmarks(book_id, page, id);

         CREATE TABLE IF NOT EXISTS notes (
             id            INTEGER PRIMARY KEY AUTOINCREMENT,
             book_id       INTEGER NOT NULL,
             page          INTEGER,
             body          TEXT NOT NULL,
             created_at    TEXT NOT NULL,
             updated_at    TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_notes_book ON notes(book_id, page, id);

         CREATE TABLE IF NOT EXISTS metadata_overrides (
             book_id       INTEGER NOT NULL,
             field         TEXT NOT NULL,
             value         TEXT NOT NULL,
             book_uuid     TEXT NOT NULL,
             updated_at    TEXT NOT NULL,
             PRIMARY KEY (book_id, field)
         );

         CREATE TABLE IF NOT EXISTS favorites (
             book_id       INTEGER PRIMARY KEY,
             created_at    TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS pdf_cache (
             book_id          INTEGER PRIMARY KEY,
             source_format    TEXT NOT NULL,
             source_mtime     INTEGER NOT NULL,
             source_size      INTEGER NOT NULL,
             cache_filename   TEXT NOT NULL,
             pdf_size         INTEGER NOT NULL,
             created_at       TEXT NOT NULL,
             last_accessed_at TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS annotated_pdfs (
             book_id       INTEGER PRIMARY KEY,
             book_uuid     TEXT NOT NULL,
             source        TEXT NOT NULL
         );",
    )?;
    Ok(())
}

fn migrate_v2_book_uuids_and_note_version(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE reading_progress_v2 (
             book_id       INTEGER NOT NULL,
             book_uuid     TEXT NOT NULL,
             current_page  INTEGER NOT NULL DEFAULT 1,
             total_pages   INTEGER,
             zoom          TEXT NOT NULL DEFAULT 'page-width',
             is_finished   INTEGER NOT NULL DEFAULT 0,
             updated_at    TEXT NOT NULL,
             PRIMARY KEY (book_id, book_uuid)
         );
         INSERT INTO reading_progress_v2
             (book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at)
         SELECT book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at
         FROM reading_progress;
         DROP TABLE reading_progress;
         ALTER TABLE reading_progress_v2 RENAME TO reading_progress;
         CREATE INDEX idx_progress_updated ON reading_progress(updated_at DESC);

         CREATE TABLE metadata_overrides_v2 (
             book_id       INTEGER NOT NULL,
             book_uuid     TEXT NOT NULL,
             field         TEXT NOT NULL,
             value         TEXT NOT NULL,
             updated_at    TEXT NOT NULL,
             PRIMARY KEY (book_id, book_uuid, field)
         );
         INSERT INTO metadata_overrides_v2 (book_id, book_uuid, field, value, updated_at)
         SELECT book_id, book_uuid, field, value, updated_at
         FROM metadata_overrides;
         DROP TABLE metadata_overrides;
         ALTER TABLE metadata_overrides_v2 RENAME TO metadata_overrides;

         CREATE TABLE annotated_pdfs_v2 (
             book_id       INTEGER NOT NULL,
             book_uuid     TEXT NOT NULL,
             source        TEXT NOT NULL,
             PRIMARY KEY (book_id, book_uuid)
         );
         INSERT INTO annotated_pdfs_v2 (book_id, book_uuid, source)
         SELECT book_id, book_uuid, source
         FROM annotated_pdfs;
         DROP TABLE annotated_pdfs;
         ALTER TABLE annotated_pdfs_v2 RENAME TO annotated_pdfs;

         CREATE TABLE favorites_v2 (
             book_id       INTEGER NOT NULL,
             book_uuid     TEXT NOT NULL,
             created_at    TEXT NOT NULL,
             PRIMARY KEY (book_id, book_uuid)
         );
         INSERT INTO favorites_v2 (book_id, book_uuid, created_at)
         SELECT f.book_id,
                COALESCE(
                    (SELECT rp.book_uuid FROM reading_progress rp WHERE rp.book_id = f.book_id AND rp.book_uuid != '' LIMIT 1),
                    (SELECT ap.book_uuid FROM annotated_pdfs ap WHERE ap.book_id = f.book_id AND ap.book_uuid != '' LIMIT 1),
                    (SELECT mo.book_uuid FROM metadata_overrides mo WHERE mo.book_id = f.book_id AND mo.book_uuid != '' LIMIT 1),
                    ''
                ),
                f.created_at
         FROM favorites f;
         DROP TABLE favorites;
         ALTER TABLE favorites_v2 RENAME TO favorites;

         ALTER TABLE bookmarks ADD COLUMN book_uuid TEXT NOT NULL DEFAULT '';
         UPDATE bookmarks
         SET book_uuid = COALESCE(
             (SELECT rp.book_uuid FROM reading_progress rp WHERE rp.book_id = bookmarks.book_id AND rp.book_uuid != '' LIMIT 1),
             (SELECT ap.book_uuid FROM annotated_pdfs ap WHERE ap.book_id = bookmarks.book_id AND ap.book_uuid != '' LIMIT 1),
             (SELECT mo.book_uuid FROM metadata_overrides mo WHERE mo.book_id = bookmarks.book_id AND mo.book_uuid != '' LIMIT 1),
             ''
         )
         WHERE book_uuid = '';
         DROP INDEX IF EXISTS idx_bookmarks_book;
         CREATE INDEX idx_bookmarks_book ON bookmarks(book_id, book_uuid, page, id);

         ALTER TABLE notes ADD COLUMN book_uuid TEXT NOT NULL DEFAULT '';
         ALTER TABLE notes ADD COLUMN version INTEGER NOT NULL DEFAULT 1;
         UPDATE notes
         SET book_uuid = COALESCE(
             (SELECT rp.book_uuid FROM reading_progress rp WHERE rp.book_id = notes.book_id AND rp.book_uuid != '' LIMIT 1),
             (SELECT ap.book_uuid FROM annotated_pdfs ap WHERE ap.book_id = notes.book_id AND ap.book_uuid != '' LIMIT 1),
             (SELECT mo.book_uuid FROM metadata_overrides mo WHERE mo.book_id = notes.book_id AND mo.book_uuid != '' LIMIT 1),
             ''
         )
         WHERE book_uuid = '';
         DROP INDEX IF EXISTS idx_notes_book;
         CREATE INDEX idx_notes_book ON notes(book_id, book_uuid, page, id);",
    )?;
    Ok(())
}

/// Books added to Librarian itself, and a counter that tells other processes that the catalog changed.
fn migrate_v3_local_books(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
             key           TEXT PRIMARY KEY,
             value         TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS local_books (
             id            INTEGER PRIMARY KEY,
             uuid          TEXT NOT NULL UNIQUE,
             title         TEXT NOT NULL,
             title_sort    TEXT NOT NULL,
             authors       TEXT NOT NULL DEFAULT '',
             author_sort   TEXT NOT NULL DEFAULT '',
             tags          TEXT NOT NULL DEFAULT '',
             series        TEXT,
             series_index  REAL NOT NULL DEFAULT 1.0,
             publisher     TEXT,
             languages     TEXT NOT NULL DEFAULT '',
             rating        INTEGER,
             pubdate       TEXT NOT NULL DEFAULT '',
             comment_text  TEXT NOT NULL DEFAULT '',
             has_cover     INTEGER NOT NULL DEFAULT 0,
             created_at    TEXT NOT NULL,
             updated_at    TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS local_book_formats (
             book_id       INTEGER NOT NULL REFERENCES local_books(id) ON DELETE CASCADE,
             format        TEXT NOT NULL,
             filename      TEXT NOT NULL,
             size          INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (book_id, format)
         );",
    )?;
    Ok(())
}

fn bump_catalog_revision(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('catalog_revision', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        [],
    )?;
    Ok(())
}

fn row_to_progress(r: &rusqlite::Row<'_>) -> rusqlite::Result<ReadingProgress> {
    Ok(ReadingProgress {
        book_id: r.get(0)?,
        book_uuid: r.get(1)?,
        current_page: r.get(2)?,
        total_pages: r.get(3)?,
        zoom: r.get(4)?,
        is_finished: r.get::<_, i64>(5)? != 0,
        updated_at: r.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    #[test]
    fn progress_bookmarks_and_favorites_roundtrip() {
        let dir = TestDir::new();
        let store = StateStore::open(&dir.join("state.db")).unwrap();

        let p = store
            .upsert_progress(42, "uuid-42", 15, Some(100), Some("1.25"), None)
            .unwrap();
        assert_eq!(p.current_page, 15);
        assert_eq!(p.percent(), 15);
        assert!(!p.is_finished);

        let bm = store
            .add_bookmark(42, "uuid-42", 15, "Key theorem")
            .unwrap();
        assert_eq!(store.list_bookmarks(42, "uuid-42").unwrap().len(), 1);
        assert!(store.list_bookmarks(42, "other-uuid").unwrap().is_empty());
        assert!(store.delete_bookmark(bm.id).unwrap());
        assert!(store.list_bookmarks(42, "uuid-42").unwrap().is_empty());

        assert!(store.toggle_favorite(42, "uuid-42").unwrap());
        assert!(store.is_favorite(42, "uuid-42").unwrap());
        assert!(!store.is_favorite(42, "other-uuid").unwrap());
        assert!(!store.toggle_favorite(42, "uuid-42").unwrap());
    }

    #[test]
    fn finished_follows_the_last_page_unless_set_by_hand() {
        let dir = TestDir::new();
        let store = StateStore::open(&dir.join("state.db")).unwrap();
        let turn_to = |page| {
            let saved = store.upsert_progress(1, "uuid-1", page, Some(100), None, None);
            saved.unwrap().is_finished
        };

        assert!(!turn_to(99));
        assert!(turn_to(100), "reaching the last page finishes the book");
        assert!(!turn_to(99), "leaving it again does not");

        assert!(store.toggle_finished(1, "uuid-1").unwrap());
        assert!(turn_to(98), "a book finished by hand stays finished");
        assert!(store.get_continue_reading(8).unwrap().is_empty());
        assert!(!store.toggle_finished(1, "uuid-1").unwrap());
        assert_eq!(store.get_continue_reading(8).unwrap().len(), 1);

        assert!(turn_to(100));
        assert!(!store.toggle_finished(1, "uuid-1").unwrap());
        assert!(!turn_to(100), "reopening the last page keeps the choice");
    }

    #[test]
    fn use_of_the_cache_is_noted_once_a_minute() {
        let dir = TestDir::new();
        let store = StateStore::open(&dir.join("state.db")).unwrap();
        store.upsert_pdf_cache(1, "PS", 0, 0, "1.pdf", 10).unwrap();
        let changes = || store.conn.lock().unwrap().total_changes();
        let set = |time: &str| {
            let conn = store.conn.lock().unwrap();
            conn.execute("UPDATE pdf_cache SET last_accessed_at = ?1", [time])
                .unwrap();
        };

        let before = changes();
        store.touch_pdf_cache(1).unwrap();
        assert_eq!(changes(), before, "it was just used");
        // Long ago, or when the clock was wrong
        for time in ["2020-01-01T00:00:00Z", "2999-01-01T00:00:00Z"] {
            set(time);
            let before = changes();
            store.touch_pdf_cache(1).unwrap();
            assert_eq!(changes(), before + 1, "{time}");
        }
    }

    #[test]
    fn uses_full_synchronous_durability_and_sets_user_version() {
        let dir = TestDir::new();
        let store = StateStore::open(&dir.join("state.db")).unwrap();
        let conn = store.conn.lock().unwrap();
        let sync: i64 = conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2, "PRAGMA synchronous should be FULL (2)");
        let ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn keeps_data_of_different_uuids_with_same_book_id_apart() {
        let dir = TestDir::new();
        let store = StateStore::open(&dir.join("state.db")).unwrap();

        store
            .upsert_progress(1, "uuid-a", 10, Some(100), None, None)
            .unwrap();
        store
            .upsert_progress(1, "uuid-b", 50, Some(200), None, None)
            .unwrap();
        assert_eq!(
            store.get_progress(1, "uuid-a").unwrap().unwrap().current_page,
            10
        );
        assert_eq!(
            store.get_progress(1, "uuid-b").unwrap().unwrap().current_page,
            50
        );

        store.add_note(1, "uuid-a", None, "Note A".into()).unwrap();
        store.add_note(1, "uuid-b", None, "Note B".into()).unwrap();
        assert_eq!(store.list_notes(1, "uuid-a").unwrap()[0].body, "Note A");
        assert_eq!(store.list_notes(1, "uuid-b").unwrap()[0].body, "Note B");

        store
            .set_overrides(1, "uuid-a", &[("title", Some("Title A".into()))])
            .unwrap();
        store
            .set_overrides(1, "uuid-b", &[("title", Some("Title B".into()))])
            .unwrap();
        store.delete_overrides(1, "uuid-b").unwrap();
        let remaining = store.list_overrides().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].book_uuid, "uuid-a");
        assert_eq!(remaining[0].value, "Title A");

        store.toggle_favorite(1, "uuid-a").unwrap();
        assert!(store.is_favorite(1, "uuid-a").unwrap());
        assert!(!store.is_favorite(1, "uuid-b").unwrap());
        store.toggle_favorite(1, "uuid-b").unwrap();
        store.toggle_favorite(1, "uuid-b").unwrap();
        assert!(store.is_favorite(1, "uuid-a").unwrap());

        store
            .set_annotated_pdf(
                1,
                &AnnotatedPdf {
                    book_uuid: "uuid-a".into(),
                    source: "PDF-1-10".into(),
                },
            )
            .unwrap();
        store
            .set_annotated_pdf(
                1,
                &AnnotatedPdf {
                    book_uuid: "uuid-b".into(),
                    source: "PDF-2-20".into(),
                },
            )
            .unwrap();
        assert_eq!(
            store.get_annotated_pdf(1, "uuid-a").unwrap().unwrap().source,
            "PDF-1-10"
        );
        assert_eq!(
            store.get_annotated_pdf(1, "uuid-b").unwrap().unwrap().source,
            "PDF-2-20"
        );
    }

    #[test]
    fn migrates_legacy_unversioned_database_and_backfills_uuids() {
        let dir = TestDir::new();
        let db_path = dir.join("state.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE reading_progress (
                     book_id INTEGER PRIMARY KEY, book_uuid TEXT NOT NULL,
                     current_page INTEGER NOT NULL DEFAULT 1, total_pages INTEGER,
                     zoom TEXT NOT NULL DEFAULT 'page-width', is_finished INTEGER NOT NULL DEFAULT 0,
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE bookmarks (
                     id INTEGER PRIMARY KEY AUTOINCREMENT, book_id INTEGER NOT NULL,
                     page INTEGER NOT NULL, label TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL
                 );
                 CREATE TABLE notes (
                     id INTEGER PRIMARY KEY AUTOINCREMENT, book_id INTEGER NOT NULL,
                     page INTEGER, body TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                 );
                 CREATE TABLE metadata_overrides (
                     book_id INTEGER NOT NULL, field TEXT NOT NULL, value TEXT NOT NULL,
                     book_uuid TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY (book_id, field)
                 );
                 CREATE TABLE favorites (
                     book_id INTEGER PRIMARY KEY, created_at TEXT NOT NULL
                 );
                 CREATE TABLE pdf_cache (
                     book_id INTEGER PRIMARY KEY, source_format TEXT NOT NULL,
                     source_mtime INTEGER NOT NULL, source_size INTEGER NOT NULL,
                     cache_filename TEXT NOT NULL, pdf_size INTEGER NOT NULL,
                     created_at TEXT NOT NULL, last_accessed_at TEXT NOT NULL
                 );
                 CREATE TABLE annotated_pdfs (
                     book_id INTEGER PRIMARY KEY, book_uuid TEXT NOT NULL, source TEXT NOT NULL
                 );

                 INSERT INTO reading_progress VALUES (1, 'uuid-1', 7, 20, 'page-width', 0, '2026-01-01T00:00:00Z');
                 INSERT INTO bookmarks (book_id, page, label, created_at) VALUES (1, 3, 'intro', '2026-01-01T00:00:00Z');
                 INSERT INTO notes (book_id, page, body, created_at, updated_at) VALUES (1, 3, 'hello', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO notes (book_id, page, body, created_at, updated_at) VALUES (2, NULL, 'book2 note', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO favorites VALUES (1, '2026-01-01T00:00:00Z'), (2, '2026-01-01T00:00:00Z');
                 INSERT INTO metadata_overrides VALUES (1, 'title', 'Edited', 'uuid-1', '2026-01-01T00:00:00Z');
                 INSERT INTO annotated_pdfs VALUES (1, 'uuid-1', 'PDF-1-100');",
            )
            .unwrap();
        }

        let store = StateStore::open(&db_path).unwrap();
        // Book 1 had progress, so its notes/bookmarks/favorites were backfilled immediately.
        assert_eq!(store.list_bookmarks(1, "uuid-1").unwrap().len(), 1);
        assert_eq!(store.list_notes(1, "uuid-1").unwrap().len(), 1);
        assert!(store.is_favorite(1, "uuid-1").unwrap());
        assert_eq!(store.list_overrides().unwrap().len(), 1);
        assert_eq!(
            store.get_annotated_pdf(1, "uuid-1").unwrap().unwrap().source,
            "PDF-1-100"
        );

        // Book 2 had no progress/override/annotated row, so catalog backfill populates its uuid.
        assert!(store.list_notes(2, "uuid-2").unwrap().is_empty());
        store
            .backfill_book_uuids(&[(1, "uuid-1".into()), (2, "uuid-2".into())])
            .unwrap();
        assert_eq!(store.list_notes(2, "uuid-2").unwrap()[0].body, "book2 note");
        assert!(store.is_favorite(2, "uuid-2").unwrap());
    }

    #[test]
    fn refuses_database_from_newer_version() {
        let dir = TestDir::new();
        let db_path = dir.join("state.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
                .unwrap();
        }
        assert!(StateStore::open(&db_path).is_err());
    }
}
