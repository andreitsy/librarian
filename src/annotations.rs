//! Annotated copies of books.
//!
//! Highlights, drawings and text added in the reader are saved into a copy of the PDF under
//! `DATA_DIR/annotated`. The library and the converted PDFs stay as they are, so the original is
//! always there to go back to.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::calibre::{file_mtime_and_size, Book};
use crate::routes::AppState;
use crate::state::{AnnotatedPdf, StateStore};
use crate::temp_files::{remove_leftovers, TempPath};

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

#[derive(Clone)]
pub struct AnnotatedPdfs {
    dir: PathBuf,
    calibre_dir: PathBuf,
    state: StateStore,
    last_saves: Arc<Mutex<HashMap<i64, LastSave>>>,
}

impl AnnotatedPdfs {
    pub fn new(data_dir: &Path, calibre_dir: &Path, state: StateStore) -> Self {
        let dir = data_dir.join("annotated");
        remove_leftovers(&dir);
        Self {
            dir,
            calibre_dir: calibre_dir.to_path_buf(),
            state,
            last_saves: Arc::default(),
        }
    }

    pub fn copy_of(&self, book: &Book) -> Option<ReadablePdf> {
        let source = match self.record_of(book.id) {
            // Another library in the same DATA_DIR can have a different book with this number.
            Some(record) if record.book_uuid != book.uuid => return None,
            Some(record) => record.source,
            None => self.source_of(book).unwrap_or_default(),
        };
        ReadablePdf::at(self.path(book.id), true, source)
    }

    /// Identifies the present version of the book's own file.
    pub fn source_of(&self, book: &Book) -> Option<String> {
        let format = book.preferred_readable_format()?;
        let path = book.resolve_format_path(&self.calibre_dir, format)?;
        let (mtime, size) = file_mtime_and_size(&path).ok()?;
        Some(format!("{}-{mtime}-{size}", format.format))
    }

    /// Hold the result while checking the current copy and then changing it.
    pub fn lock(&self) -> MutexGuard<'_, HashMap<i64, LastSave>> {
        self.last_saves.lock().expect("annotations mutex poisoned")
    }

    pub fn new_file(&self) -> std::io::Result<TempPath> {
        TempPath::new_in(&self.dir)
    }

    /// Make a finished file the annotated copy of a book. `source` says what it was made from.
    pub fn replace(&self, book: &Book, file: TempPath, source: &str) -> Result<()> {
        let path = self.path(book.id);
        let mut record = self.record_of(book.id);
        if let Some(other) = record.take_if(|r| r.book_uuid != book.uuid) {
            let uuid = other.book_uuid.replace(['/', '\\', '.'], "_");
            let _ = std::fs::rename(&path, self.dir.join(format!("{}-{uuid}.pdf", book.id)));
        }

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
        if let Some(copy) = self.copy_of(book) {
            std::fs::remove_file(copy.path)?;
            self.state.delete_annotated_pdf(book.id)?;
        }
        Ok(())
    }

    fn path(&self, book_id: i64) -> PathBuf {
        self.dir.join(format!("{book_id}.pdf"))
    }

    fn record_of(&self, book_id: i64) -> Option<AnnotatedPdf> {
        self.state.get_annotated_pdf(book_id).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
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
        assert_eq!(names_in(&copies.dir), ["1-uuid-1.pdf", "1.pdf"]);
    }
}
