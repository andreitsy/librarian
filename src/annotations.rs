//! Annotated copies of books.
//!
//! Highlights, drawings and text added in the reader are saved into a copy of the PDF under
//! `DATA_DIR/annotated`. The library and the converted PDFs stay as they are, so the original is
//! always there to go back to.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::calibre::{file_mtime_and_size, Book, CatalogSnapshot};
use crate::routes::AppState;
use crate::state::{AnnotatedPdf, StateStore};
use crate::temp_files::{is_temp_name, remove_leftovers, TempPath};
use crate::time_util::now_rfc3339;

/// The PDF that the reader opens for a book.
pub struct ReadablePdf {
    pub path: PathBuf,
    /// Changes whenever the file does.
    pub version: String,
    pub size: u64,
    pub modified: SystemTime,
    pub annotated: bool,
    /// Which version of the book's own file it was made from.
    pub source: String,
}

impl ReadablePdf {
    fn at(path: PathBuf, annotated: bool, source: String) -> Option<Self> {
        let meta = std::fs::metadata(&path).ok()?;
        let modified = meta.modified().ok()?;
        let nanos = modified.duration_since(UNIX_EPOCH).ok()?.as_nanos();
        Some(Self {
            path,
            version: format!("{nanos:x}-{:x}", meta.len()),
            size: meta.len(),
            modified,
            annotated,
            source,
        })
    }
}

impl AppState {
    /// The annotated copy of a book if there is one, otherwise the book itself or its conversion.
    /// `None` while the book still has to be converted.
    pub fn readable_pdf(&self, book: &Book) -> Option<ReadablePdf> {
        self.annotations
            .copy_of(book)
            .or_else(|| self.original_pdf(book))
    }

    /// The PDF of a book that has this version, if it is still there. A reader may still be loading
    /// the original when another one has already annotated the book.
    pub fn pdf_with_version(&self, book: &Book, version: &str) -> Option<ReadablePdf> {
        let copy = self.annotations.copy_of(book);
        copy.filter(|pdf| pdf.version == version)
            .or_else(|| self.original_pdf(book).filter(|pdf| pdf.version == version))
    }

    /// The book itself or its conversion, without the annotations made in Librarian.
    pub fn original_pdf(&self, book: &Book) -> Option<ReadablePdf> {
        let source = self.annotations.source_of(book)?;
        ReadablePdf::at(self.converter.ready_pdf_path(book)?, false, source)
    }
}

/// Which browser tab saved a book last, and what came out of it.
pub struct LastSave {
    pub tab: String,
    /// The tab counts its saves.
    pub number: u32,
    pub version: String,
}

pub type BookKey = (i64, String);

/// When a file was changed, and its size.
pub type FileStamp = (SystemTime, u64);

/// Whether an annotated copy started with the library's PDF, and for which versions of the two.
struct Comparison {
    copy_version: String,
    library_stamp: FileStamp,
    starts_with_library: bool,
}

/// A temporary file in the library. Librarian doesn't search the library for leftovers, so a note in
/// `DATA_DIR` says where it is until it is gone.
pub struct LibraryFile {
    // Dropped, and so deleted, in this order.
    file: TempPath,
    _note: TempPath,
}

impl LibraryFile {
    pub fn path(&self) -> &Path {
        &self.file
    }
}

/// Encode a book UUID for safe, collision-free use in a filename.
pub fn safe_uuid_part(uuid: &str) -> String {
    let mut out = String::with_capacity(uuid.len());
    for byte in uuid.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => out.push(byte as char),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct BackupFile {
    pub filename: String,
    pub size: u64,
    pub modified: SystemTime,
}

#[derive(Clone)]
pub struct AnnotatedPdfs {
    dir: PathBuf,
    backups_dir: PathBuf,
    /// Notes about temporary files in the library.
    pending_dir: PathBuf,
    calibre_dir: PathBuf,
    state: StateStore,
    last_saves: Arc<Mutex<HashMap<BookKey, LastSave>>>,
    comparisons: Arc<Mutex<HashMap<BookKey, Comparison>>>,
}

impl AnnotatedPdfs {
    pub fn new(data_dir: &Path, calibre_dir: &Path, state: StateStore) -> Self {
        let dir = data_dir.join("annotated");
        let backups_dir = data_dir.join("library-backups");
        let pending_dir = data_dir.join("pending-write-backs");
        remove_leftovers(&dir);
        remove_leftovers(&backups_dir);
        remove_library_leftovers(&pending_dir, calibre_dir);
        Self::new_without_cleanup(data_dir, calibre_dir, state)
    }

    /// Construct an annotation store without sweeping leftover `.tmp-*` files (safe for CLI runs).
    pub fn new_without_cleanup(data_dir: &Path, calibre_dir: &Path, state: StateStore) -> Self {
        let dir = data_dir.join("annotated");
        let backups_dir = data_dir.join("library-backups");
        let pending_dir = data_dir.join("pending-write-backs");
        let store = Self {
            dir,
            backups_dir,
            pending_dir,
            calibre_dir: calibre_dir.to_path_buf(),
            state,
            last_saves: Arc::default(),
            comparisons: Arc::default(),
        };
        store.migrate_legacy_filenames();
        store
    }

    /// Rename legacy `annotated/{id}.pdf` copies to `annotated/{id}-{uuid}.pdf`.
    fn migrate_legacy_filenames(&self) {
        let records = match self.state.list_annotated_pdfs() {
            Ok(records) => records,
            Err(err) => {
                warn!(error = %format!("{err:#}"), "cannot read annotated_pdfs for filename migration");
                return;
            }
        };
        let mut counts: HashMap<i64, usize> = HashMap::new();
        for (book_id, _) in &records {
            *counts.entry(*book_id).or_insert(0) += 1;
        }
        let mut migrated = false;
        for (book_id, record) in records {
            if counts.get(&book_id) != Some(&1) {
                continue;
            }
            let legacy = self.dir.join(format!("{book_id}.pdf"));
            if !legacy.is_file() {
                continue;
            }
            let target = self.path(book_id, &record.book_uuid);
            if target.exists() {
                warn!(
                    book_id,
                    legacy = %legacy.display(),
                    target = %target.display(),
                    "both legacy and UUID annotated PDF exist; leaving legacy file alone"
                );
                continue;
            }
            match std::fs::rename(&legacy, &target) {
                Ok(()) => {
                    migrated = true;
                    info!(
                        book_id,
                        from = %legacy.display(),
                        to = %target.display(),
                        "renamed legacy annotated PDF to include book UUID"
                    );
                }
                Err(err) => {
                    warn!(
                        book_id,
                        error = %err,
                        "failed to rename legacy annotated PDF"
                    );
                }
            }
        }
        if migrated {
            if let Ok(dir) = std::fs::File::open(&self.dir) {
                let _ = dir.sync_all();
            }
        }
    }

    /// Rename copies `annotated/{id}.pdf` that have no database record. That happened when Librarian
    /// was stopped just after saving one. Like before, they belong to the book that has the ID now.
    pub fn migrate_unrecorded(&self, books: &CatalogSnapshot) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let recorded: Vec<i64> = match self.state.list_annotated_pdfs() {
            Ok(records) => records.into_iter().map(|(id, _)| id).collect(),
            Err(_) => return, // `migrate_legacy_filenames` has already warned
        };
        for legacy in entries.flatten().map(|entry| entry.path()) {
            let id = legacy
                .file_name()
                .and_then(|name| name.to_str()?.strip_suffix(".pdf")?.parse::<i64>().ok());
            let Some(book_id) = id.filter(|id| !recorded.contains(id)) else {
                continue;
            };
            let Some(book) = books.get_book(book_id) else {
                warn!(book_id, path = %legacy.display(), "annotated PDF of an unknown book");
                continue;
            };
            let target = self.path(book_id, &book.uuid);
            if target.exists() {
                warn!(book_id, path = %legacy.display(), "the book already has another annotated PDF");
                continue;
            }
            match std::fs::rename(&legacy, &target) {
                Ok(()) => info!(book_id, to = %target.display(), "renamed unrecorded annotated PDF"),
                Err(error) => warn!(book_id, %error, "failed to rename unrecorded annotated PDF"),
            }
        }
        if let Ok(dir) = std::fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
    }

    /// The result of an earlier comparison, if both files are still the same.
    pub fn known_comparison(
        &self,
        key: &BookKey,
        copy_version: &str,
        library_stamp: FileStamp,
    ) -> Option<bool> {
        let comparisons = self.comparisons.lock().expect("comparisons mutex poisoned");
        comparisons
            .get(key)
            .filter(|c| c.copy_version == copy_version && c.library_stamp == library_stamp)
            .map(|c| c.starts_with_library)
    }

    pub fn remember_comparison(
        &self,
        key: BookKey,
        copy_version: String,
        library_stamp: FileStamp,
        starts_with_library: bool,
    ) {
        let comparison = Comparison {
            copy_version,
            library_stamp,
            starts_with_library,
        };
        let mut comparisons = self.comparisons.lock().expect("comparisons mutex poisoned");
        comparisons.insert(key, comparison);
    }

    pub fn copy_of(&self, book: &Book) -> Option<ReadablePdf> {
        let source = match self.record_of(book.id, &book.uuid) {
            Some(record) => record.source,
            None => self.source_of(book).unwrap_or_default(),
        };
        ReadablePdf::at(self.path(book.id, &book.uuid), true, source)
    }

    /// Identifies the present version of the book's own file.
    pub fn source_of(&self, book: &Book) -> Option<String> {
        let format = book.preferred_readable_format()?;
        let path = book.resolve_format_path(&self.calibre_dir, format)?;
        let (mtime, size) = file_mtime_and_size(&path).ok()?;
        Some(format!("{}-{mtime}-{size}", format.format))
    }

    /// Hold the result while checking the current copy and then changing it.
    pub fn lock(&self) -> MutexGuard<'_, HashMap<BookKey, LastSave>> {
        self.last_saves.lock().expect("annotations mutex poisoned")
    }

    pub fn new_file(&self) -> std::io::Result<TempPath> {
        TempPath::new_in(&self.dir)
    }

    /// Make a finished file the annotated copy of a book. `source` says what it was made from.
    pub fn replace(&self, book: &Book, file: TempPath, source: &str) -> Result<()> {
        let path = self.path(book.id, &book.uuid);
        let record = self.record_of(book.id, &book.uuid);

        std::fs::rename(&*file, &path)?;
        std::fs::File::open(&self.dir)?.sync_all()?;

        if record.is_none_or(|r| r.source != source) {
            self.state.set_annotated_pdf(
                book.id,
                &AnnotatedPdf {
                    book_uuid: book.uuid.clone(),
                    source: source.to_owned(),
                },
            )?;
        }
        Ok(())
    }

    /// Go back to the original.
    pub fn remove(&self, book: &Book) -> Result<()> {
        let path = self.path(book.id, &book.uuid);
        if path.is_file() {
            std::fs::remove_file(&path)?;
            if let Ok(dir) = std::fs::File::open(&self.dir) {
                let _ = dir.sync_all();
            }
        }
        self.state.delete_annotated_pdf(book.id, &book.uuid)?;
        Ok(())
    }

    /// A temporary file next to `target`, a book's PDF in the library.
    pub fn new_library_file(&self, target: &Path) -> Result<LibraryFile> {
        let file = TempPath::new_in(target.parent().context("the book has no folder")?)?;
        // Relative, because the library can be somewhere else the next time.
        let relative = file.strip_prefix(&self.calibre_dir)?;
        let relative = relative.to_str().context("the path is not valid Unicode")?;
        let note = TempPath::new_in(&self.pending_dir)?;
        std::fs::write(&*note, relative)?;
        std::fs::File::open(&*note)?.sync_all()?;
        std::fs::File::open(&self.pending_dir)?.sync_all()?;
        Ok(LibraryFile { file, _note: note })
    }

    /// Copy the library's present PDF. It is deleted again unless it is passed to `keep_backup`.
    pub fn prepare_backup(&self, source_file: &Path) -> Result<TempPath> {
        let temp = TempPath::new_in(&self.backups_dir)?;
        std::fs::copy(source_file, &*temp)?;
        std::fs::File::open(&*temp)?.sync_all()?;
        Ok(temp)
    }

    /// Give a prepared backup its name, before the library's PDF is replaced.
    pub fn keep_backup(&self, book: &Book, temp: TempPath) -> Result<String> {
        let stamp = now_rfc3339().replace(':', "-");
        let prefix = self.backup_prefix(book);
        let mut filename = format!("{prefix}{stamp}.pdf");
        let mut target = self.backups_dir.join(&filename);
        let mut suffix = 1u32;
        while target.exists() {
            filename = format!("{prefix}{stamp}-{suffix}.pdf");
            target = self.backups_dir.join(&filename);
            suffix += 1;
        }
        std::fs::rename(&*temp, &target)?;
        std::fs::File::open(&self.backups_dir)?.sync_all()?;
        Ok(filename)
    }

    /// Remove a backup of a PDF that was not replaced after all.
    pub fn remove_backup(&self, filename: &str) {
        if let Err(error) = std::fs::remove_file(self.backups_dir.join(filename)) {
            warn!(%error, filename, "cannot remove an unneeded backup");
        }
    }

    /// Saved backups of this book's previous library PDFs, newest first.
    pub fn list_backups(&self, book: &Book) -> Vec<BackupFile> {
        let prefix = self.backup_prefix(book);
        let mut items = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.backups_dir) else {
            return items;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !name.starts_with(&prefix) || !name.ends_with(".pdf") {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                    items.push(BackupFile {
                        filename: name,
                        size: meta.len(),
                        modified,
                    });
                }
            }
        }
        items.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.filename.cmp(&a.filename)));
        items
    }

    /// Resolve a backup filename belonging to `book`, rejecting any path traversal or other book's file.
    pub fn backup_path(&self, book: &Book, filename: &str) -> Option<PathBuf> {
        let prefix = self.backup_prefix(book);
        if !filename.starts_with(&prefix)
            || !filename.ends_with(".pdf")
            || filename.contains('/')
            || filename.contains('\\')
            || filename.contains("..")
        {
            return None;
        }
        let path = self.backups_dir.join(filename);
        path.is_file().then_some(path)
    }

    fn backup_prefix(&self, book: &Book) -> String {
        format!("{}-{}-", book.id, safe_uuid_part(&book.uuid))
    }

    fn path(&self, book_id: i64, book_uuid: &str) -> PathBuf {
        self.dir
            .join(format!("{book_id}-{}.pdf", safe_uuid_part(book_uuid)))
    }

    fn record_of(&self, book_id: i64, book_uuid: &str) -> Option<AnnotatedPdf> {
        self.state
            .get_annotated_pdf(book_id, book_uuid)
            .ok()
            .flatten()
    }
}

/// Remove the temporary files that an interrupted write-back left in the library.
fn remove_library_leftovers(pending_dir: &Path, calibre_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(pending_dir) else {
        return;
    };
    for note in entries.flatten().map(|entry| entry.path()) {
        let Ok(relative) = std::fs::read_to_string(&note) else {
            continue;
        };
        let relative = Path::new(&relative);
        let is_ours = relative.file_name().is_some_and(is_temp_name)
            && relative.components().all(|c| matches!(c, Component::Normal(_)));
        if is_ours {
            let leftover = calibre_dir.join(relative);
            // Without the folder, the library may just not be mounted. Try again next time.
            if !leftover.parent().is_some_and(Path::is_dir) {
                continue;
            }
            match std::fs::remove_file(&leftover) {
                Ok(()) => info!(path = %leftover.display(), "removed an unfinished write-back"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    warn!(%error, path = %leftover.display(), "cannot remove an unfinished write-back");
                    continue;
                }
            }
        }
        // Notes that are not ours were cut off before the file was created.
        let _ = std::fs::remove_file(&note);
    }
}

#[cfg(test)]
mod tests {
    use super::AnnotatedPdfs;
    use crate::state::AnnotatedPdf;
    use crate::test_support::{names_in, TestApp, SAMPLE_PDF};

    #[test]
    fn keeps_copies_of_two_libraries_apart() {
        let app = TestApp::new(&[]);
        let copies = &app.state.annotations;
        let book = app.state.catalog.snapshot().get_book(1).unwrap().clone();
        let mut other = book.clone();
        other.uuid = "uuid-of-another-library".into();

        let save = |book| {
            let file = copies.new_file().unwrap();
            std::fs::write(&*file, SAMPLE_PDF).unwrap();
            copies.replace(book, file, "PDF-0-0").unwrap();
        };
        save(&book);
        assert!(copies.copy_of(&book).is_some());
        assert!(copies.copy_of(&other).is_none());

        save(&other);
        assert!(copies.copy_of(&other).is_some());
        assert!(
            copies.copy_of(&book).is_some(),
            "the first book's copy is still found and was not lost"
        );
        assert_eq!(
            names_in(&copies.dir),
            ["1-uuid-1.pdf", "1-uuid-of-another-library.pdf"]
        );
    }

    #[test]
    fn migrates_legacy_id_pdf_filenames_to_include_uuid() {
        let app = TestApp::new(&[]);
        let dir = app.dir.join("data/annotated");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.pdf"), SAMPLE_PDF).unwrap();
        app.state
            .state
            .set_annotated_pdf(
                1,
                &AnnotatedPdf {
                    book_uuid: "uuid-1".into(),
                    source: "PDF-0-0".into(),
                },
            )
            .unwrap();

        let migrated = AnnotatedPdfs::new(
            &app.state.config.data_dir,
            &app.state.config.calibre_dir,
            app.state.state.clone(),
        );
        assert_eq!(names_in(&dir), ["1-uuid-1.pdf"]);
        let book = app.state.catalog.snapshot().get_book(1).unwrap().clone();
        assert!(migrated.copy_of(&book).is_some());
    }

    #[test]
    fn migrates_legacy_copies_without_a_record() {
        let app = TestApp::new(&[]);
        let dir = app.dir.join("data/annotated");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.pdf"), SAMPLE_PDF).unwrap();
        std::fs::write(dir.join("99.pdf"), SAMPLE_PDF).unwrap();

        let books = app.state.catalog.snapshot();
        app.state.annotations.migrate_unrecorded(&books);
        assert_eq!(names_in(&dir), ["1-uuid-1.pdf", "99.pdf"]);
        let book = books.get_book(1).unwrap();
        assert!(app.state.annotations.copy_of(book).is_some());
    }

    #[test]
    fn removes_what_an_interrupted_write_back_left_in_the_library() {
        let app = TestApp::new(&[]);
        let folder = app.dir.join("library/Jane Doe/Quantum Notes (1)");
        let copies = &app.state.annotations;
        let restart = || {
            AnnotatedPdfs::new(
                &app.state.config.data_dir,
                &app.state.config.calibre_dir,
                app.state.state.clone(),
            )
        };

        let file = copies.new_library_file(&folder.join("notes.pdf")).unwrap();
        std::fs::write(file.path(), "partial").unwrap();
        std::mem::forget(file); // as if Librarian was killed
        std::fs::write(folder.join(".tmp-of-someone-else"), "").unwrap();
        // Only temporary files inside the library are removed, whatever a note says.
        for (name, path) in [("a", "../state.db"), ("b", "Jane Doe/Quantum Notes (1)/notes.pdf")] {
            std::fs::write(copies.pending_dir.join(name), path).unwrap();
        }

        // While the library isn't mounted, the note is kept.
        let library = app.dir.join("library");
        std::fs::rename(&library, app.dir.join("unmounted")).unwrap();
        restart();
        std::fs::rename(app.dir.join("unmounted"), &library).unwrap();
        assert_eq!(names_in(&folder).len(), 3);

        restart();
        assert_eq!(names_in(&folder), [".tmp-of-someone-else", "notes.pdf"]);
        assert_eq!(names_in(&copies.pending_dir), [""; 0]);
    }
}
