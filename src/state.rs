use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::time_util::now_rfc3339;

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
#[derive(Clone, Debug)]
pub struct Note {
    pub id: i64,
    pub page: Option<i64>,
    /// Markdown.
    pub body: String,
    pub updated_at: String,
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

        let conn = Connection::open(path)
            .with_context(|| format!("failed to open state DB at {}", path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;

             CREATE TABLE IF NOT EXISTS reading_progress (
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

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn get_progress(&self, book_id: i64) -> Result<Option<ReadingProgress>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.query_row(
            "SELECT book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at
             FROM reading_progress WHERE book_id = ?1",
            params![book_id],
            row_to_progress,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn get_all_progress(&self) -> Result<HashMap<i64, ReadingProgress>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT book_id, book_uuid, current_page, total_pages, zoom, is_finished, updated_at
             FROM reading_progress",
        )?;
        let rows = stmt.query_map([], row_to_progress)?;
        let mut out = HashMap::new();
        for row in rows {
            let p = row?;
            out.insert(p.book_id, p);
        }
        Ok(out)
    }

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
                 FROM reading_progress WHERE book_id = ?1",
                params![book_id],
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
             ON CONFLICT(book_id) DO UPDATE SET
                 book_uuid = excluded.book_uuid,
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
    pub fn toggle_finished(&self, book_id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let finished: Option<i64> = conn
            .query_row(
                "UPDATE reading_progress SET is_finished = 1 - is_finished
                 WHERE book_id = ?1 RETURNING is_finished",
                params![book_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(finished == Some(1))
    }

    pub fn get_annotated_pdf(&self, book_id: i64) -> Result<Option<AnnotatedPdf>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.query_row(
            "SELECT book_uuid, source FROM annotated_pdfs WHERE book_id = ?1",
            params![book_id],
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

    pub fn set_annotated_pdf(&self, book_id: i64, pdf: &AnnotatedPdf) -> Result<()> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO annotated_pdfs (book_id, book_uuid, source)
             VALUES (?1, ?2, ?3)",
            params![book_id, pdf.book_uuid, pdf.source],
        )?;
        Ok(())
    }

    pub fn delete_annotated_pdf(&self, book_id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "DELETE FROM annotated_pdfs WHERE book_id = ?1",
            params![book_id],
        )?;
        Ok(())
    }

    pub fn list_bookmarks(&self, book_id: i64) -> Result<Vec<Bookmark>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, book_id, page, label, created_at
             FROM bookmarks
             WHERE book_id = ?1
             ORDER BY page ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![book_id], |r| {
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

    pub fn add_bookmark(&self, book_id: i64, page: i64, label: &str) -> Result<Bookmark> {
        let now = now_rfc3339();
        let page = page.max(1);
        let clean_label = label.trim().to_string();
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "INSERT INTO bookmarks (book_id, page, label, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![book_id, page, clean_label, now],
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
    pub fn list_notes(&self, book_id: i64) -> Result<Vec<Note>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, page, body, updated_at FROM notes
             WHERE book_id = ?1 ORDER BY page, id",
        )?;
        let rows = stmt.query_map(params![book_id], |r| {
            Ok(Note {
                id: r.get(0)?,
                page: r.get(1)?,
                body: r.get(2)?,
                updated_at: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn add_note(&self, book_id: i64, page: Option<i64>, body: String) -> Result<Note> {
        let now = now_rfc3339();
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "INSERT INTO notes (book_id, page, body, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![book_id, page, body, now],
        )?;
        Ok(Note {
            id: conn.last_insert_rowid(),
            page,
            body,
            updated_at: now,
        })
    }

    /// Change a note that was last changed at `seen`. Returns `None`, and leaves the note alone, if
    /// it was changed again or deleted since then.
    pub fn update_note(
        &self,
        book_id: i64,
        id: i64,
        seen: &str,
        page: Option<i64>,
        body: String,
    ) -> Result<Option<Note>> {
        let now = now_rfc3339();
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let changed = conn.execute(
            "UPDATE notes SET page = ?4, body = ?5, updated_at = ?6
             WHERE id = ?2 AND book_id = ?1 AND updated_at = ?3",
            params![book_id, id, seen, page, body, now],
        )?;
        Ok((changed == 1).then_some(Note {
            id,
            page,
            body,
            updated_at: now,
        }))
    }

    pub fn delete_note(&self, book_id: i64, id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let n = conn.execute(
            "DELETE FROM notes WHERE id = ?1 AND book_id = ?2",
            params![id, book_id],
        )?;
        Ok(n > 0)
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
                         (book_id, field, value, book_uuid, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![book_id, field, value, book_uuid, now],
                )?,
                None => tx.execute(
                    "DELETE FROM metadata_overrides WHERE book_id = ?1 AND field = ?2",
                    params![book_id, field],
                )?,
            };
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_overrides(&self, book_id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "DELETE FROM metadata_overrides WHERE book_id = ?1",
            params![book_id],
        )?;
        Ok(())
    }

    pub fn get_favorites(&self) -> Result<HashSet<i64>> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let mut stmt = conn.prepare("SELECT book_id FROM favorites")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut set = HashSet::new();
        for row in rows {
            set.insert(row?);
        }
        Ok(set)
    }

    pub fn is_favorite(&self, book_id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM favorites WHERE book_id = ?1",
                params![book_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn toggle_favorite(&self, book_id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM favorites WHERE book_id = ?1",
                params![book_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            conn.execute("DELETE FROM favorites WHERE book_id = ?1", params![book_id])?;
            Ok(false)
        } else {
            conn.execute(
                "INSERT INTO favorites (book_id, created_at) VALUES (?1, ?2)",
                params![book_id, now_rfc3339()],
            )?;
            Ok(true)
        }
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

    pub fn touch_pdf_cache(&self, book_id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        conn.execute(
            "UPDATE pdf_cache SET last_accessed_at = ?1 WHERE book_id = ?2",
            params![now_rfc3339(), book_id],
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

    pub fn stats(&self) -> Result<(usize, usize, CacheStats)> {
        let conn = self.conn.lock().expect("state db mutex poisoned");
        let in_progress: i64 = conn.query_row(
            "SELECT COUNT(*) FROM reading_progress WHERE is_finished = 0",
            [],
            |r| r.get(0),
        )?;
        let favorites: i64 = conn.query_row("SELECT COUNT(*) FROM favorites", [], |r| r.get(0))?;
        let (cached_pdfs, cache_bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(pdf_size), 0) FROM pdf_cache",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((
            in_progress.max(0) as usize,
            favorites.max(0) as usize,
            CacheStats {
                cached_pdfs: cached_pdfs.max(0) as usize,
                cache_bytes: cache_bytes.max(0) as u64,
            },
        ))
    }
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

        let bm = store.add_bookmark(42, 15, "Key theorem").unwrap();
        assert_eq!(store.list_bookmarks(42).unwrap().len(), 1);
        assert!(store.delete_bookmark(bm.id).unwrap());
        assert!(store.list_bookmarks(42).unwrap().is_empty());

        assert!(store.toggle_favorite(42).unwrap());
        assert!(store.is_favorite(42).unwrap());
        assert!(!store.toggle_favorite(42).unwrap());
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

        assert!(store.toggle_finished(1).unwrap());
        assert!(turn_to(98), "a book finished by hand stays finished");
        assert!(store.get_continue_reading(8).unwrap().is_empty());
        assert!(!store.toggle_finished(1).unwrap());
        assert_eq!(store.get_continue_reading(8).unwrap().len(), 1);

        assert!(turn_to(100));
        assert!(!store.toggle_finished(1).unwrap());
        assert!(!turn_to(100), "reopening the last page keeps the choice");
    }
}
