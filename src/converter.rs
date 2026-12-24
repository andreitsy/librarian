use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::calibre::{file_mtime_and_size, Book, BookFormat};
use crate::config::Config;
use crate::state::StateStore;

const WORK_PREFIX: &str = ".tmp-";

/// The folder of one conversion inside the PDF cache. It is deleted with everything in it when the
/// conversion ends in any way, because converters also put temporary files next to their output.
struct WorkDir(PathBuf);

impl WorkDir {
    fn create(cache_dir: &Path, book_id: i64) -> std::io::Result<Self> {
        let dir = cache_dir.join(format!("{WORK_PREFIX}{book_id}"));
        remove(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        remove(&self.0);
    }
}

fn remove(path: &Path) {
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            warn!(%error, path = %path.display(), "cannot remove a temporary file");
        }
        _ => {}
    }
}

#[derive(Clone, Debug)]
pub enum ConversionState {
    Queued { source_format: String },
    Converting { source_format: String },
    Ready,
    Failed { source_format: String, error: String },
}

#[derive(Clone)]
pub struct PdfConverter {
    config: Config,
    state: StateStore,
    semaphore: Arc<Semaphore>,
    /// Running and failed conversions. A finished one is dropped: `ready_pdf_path` finds its PDF,
    /// and also notices when the source file has changed since.
    jobs: Arc<Mutex<HashMap<i64, ConversionState>>>,
}

impl PdfConverter {
    pub fn new(config: Config, state: StateStore) -> Self {
        // Left behind if Librarian was stopped during a conversion.
        if let Ok(entries) = std::fs::read_dir(&config.pdf_cache_dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(WORK_PREFIX) {
                    remove(&entry.path());
                }
            }
        }

        let permits = config.max_concurrent_conversions.max(1);
        Self {
            config,
            state,
            semaphore: Arc::new(Semaphore::new(permits)),
            jobs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn active_count(&self) -> usize {
        let guard = self.jobs.lock().expect("converter jobs mutex poisoned");
        guard
            .values()
            .filter(|s| matches!(s, ConversionState::Queued { .. } | ConversionState::Converting { .. }))
            .count()
    }

    /// Resolve a ready-to-stream PDF path if the book is already native PDF or has a valid cached PDF.
    pub fn ready_pdf_path(&self, book: &Book) -> Option<PathBuf> {
        let fmt = book.preferred_readable_format()?;
        let source_path = book.resolve_format_path(&self.config.calibre_dir, fmt)?;
        if fmt.format == "PDF" {
            return Some(source_path);
        }

        let (mtime, size) = file_mtime_and_size(&source_path).ok()?;
        let entry = self.state.get_pdf_cache(book.id).ok()??;
        let cached_path = self.config.pdf_cache_dir.join(&entry.cache_filename);
        if entry.source_format == fmt.format
            && entry.source_mtime == mtime
            && entry.source_size == size
            && cached_path.is_file()
        {
            let _ = self.state.touch_pdf_cache(book.id);
            return Some(cached_path);
        }
        None
    }

    /// Ensure conversion is started (single-flight per `book.id`) and return current state.
    pub fn ensure_started(&self, book: &Book) -> Option<ConversionState> {
        let fmt = book.preferred_readable_format()?.clone();
        let source_path = book.resolve_format_path(&self.config.calibre_dir, &fmt)?;

        let mut guard = self.jobs.lock().expect("converter jobs mutex poisoned");
        if let Some(
            running @ (ConversionState::Queued { .. } | ConversionState::Converting { .. }),
        ) = guard.get(&book.id)
        {
            return Some(running.clone());
        }
        // Checked under the lock. A job indexes its PDF before it leaves the map, so one that has
        // just finished is seen here instead of being started again.
        if self.ready_pdf_path(book).is_some() {
            return Some(ConversionState::Ready);
        }

        let initial = ConversionState::Queued {
            source_format: fmt.format.clone(),
        };
        guard.insert(book.id, initial.clone());
        drop(guard);

        let converter = self.clone();
        let book_id = book.id;
        tokio::spawn(async move {
            converter.run_job(book_id, fmt, source_path).await;
        });

        Some(initial)
    }

    /// Inspect current conversion status without spawning a new conversion.
    pub fn status(&self, book: &Book) -> Option<ConversionState> {
        if self.ready_pdf_path(book).is_some() {
            return Some(ConversionState::Ready);
        }
        let guard = self.jobs.lock().expect("converter jobs mutex poisoned");
        guard.get(&book.id).cloned()
    }

    async fn run_job(&self, book_id: i64, fmt: BookFormat, source_path: PathBuf) {
        let permit = match self.semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => return,
        };

        {
            let mut guard = self.jobs.lock().expect("converter jobs mutex poisoned");
            guard.insert(
                book_id,
                ConversionState::Converting {
                    source_format: fmt.format.clone(),
                },
            );
        }

        let result = self.convert_to_cache(book_id, &fmt, &source_path).await;
        drop(permit);

        let mut guard = self.jobs.lock().expect("converter jobs mutex poisoned");
        match result {
            Ok(pdf_path) => {
                info!(book_id, format = %fmt.format, out = %pdf_path.display(), "PDF conversion complete");
                guard.remove(&book_id);
            }
            Err(err) => {
                error!(book_id, format = %fmt.format, error = %err, "PDF conversion failed");
                guard.insert(
                    book_id,
                    ConversionState::Failed {
                        source_format: fmt.format,
                        error: err.to_string(),
                    },
                );
            }
        }
    }

    async fn convert_to_cache(
        &self,
        book_id: i64,
        fmt: &BookFormat,
        source_path: &Path,
    ) -> Result<PathBuf> {
        let (source_mtime, source_size) = file_mtime_and_size(source_path)?;
        let work_dir = WorkDir::create(&self.config.pdf_cache_dir, book_id)
            .context("cannot write to the PDF cache")?;

        let final_name = format!("{book_id}.pdf");
        let final_path = self.config.pdf_cache_dir.join(&final_name);
        let tmp_path = work_dir.0.join(&final_name);

        let mut cmd = match fmt.format.as_str() {
            "DJVU" => {
                let mut c = Command::new(&self.config.ddjvu_bin);
                c.arg("-format=pdf")
                    .arg(format!("-quality={}", self.config.ddjvu_quality))
                    .arg(source_path)
                    .arg(&tmp_path);
                c
            }
            "EPUB" | "FB2" => {
                let mut c = Command::new(&self.config.mutool_bin);
                c.arg("convert")
                    .arg("-F")
                    .arg("pdf")
                    .arg("-o")
                    .arg(&tmp_path)
                    .arg(source_path);
                c
            }
            "PS" => {
                let mut c = Command::new(&self.config.ps2pdf_bin);
                c.arg(source_path).arg(&tmp_path);
                c
            }
            other => bail!("unsupported format for automatic PDF conversion: {other}"),
        };

        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn converter for {} (check DDJVU_BIN/MUTOOL_BIN/PS2PDF_BIN)",
                fmt.format
            )
        })?;
        let mut pipe = child.stderr.take().expect("stderr is piped");
        let mut stderr = Vec::new();
        let finished = async {
            pipe.read_to_end(&mut stderr).await?;
            child.wait().await
        };
        let limit = self.config.conversion_timeout_secs;
        let status = match tokio::time::timeout(Duration::from_secs(limit), finished).await {
            Ok(status) => status?,
            Err(_) => {
                // Wait until it is gone, or it could still be writing while its files are deleted.
                let _ = child.kill().await;
                bail!("conversion timed out after {limit}s");
            }
        };

        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr);
            let snippet: String = stderr.trim().chars().take(400).collect();
            bail!(
                "converter exited with status {}: {}",
                status,
                if snippet.is_empty() {
                    "no stderr output"
                } else {
                    &snippet
                }
            );
        }

        let pdf_meta = tokio::fs::metadata(&tmp_path)
            .await
            .context("converter did not produce an output PDF")?;
        if pdf_meta.len() == 0 {
            bail!("converter produced an empty PDF file");
        }

        tokio::fs::rename(&tmp_path, &final_path).await?;
        self.state.upsert_pdf_cache(
            book_id,
            &fmt.format,
            source_mtime,
            source_size,
            &final_name,
            pdf_meta.len(),
        )?;

        if let Err(err) = self.state.evict_pdf_cache_lru(
            &self.config.pdf_cache_dir,
            self.config.max_pdf_cache_mib,
            book_id,
        ) {
            warn!(error = %err, "LRU cache eviction failed");
        }

        Ok(final_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestApp, SAMPLE_PDF};

    #[tokio::test]
    async fn converts_again_after_the_source_file_changes() {
        let app = TestApp::new(&[]);
        app.get("/read/2").await;
        app.wait_until_converted(2).await;

        let source = "library/John Smith/Old Preprint (2)/preprint.ps";
        let edited = [SAMPLE_PDF, b"% second edition\n"].concat();
        std::fs::write(app.dir.join(source), &edited).unwrap();
        app.wait_until_converted(2).await;
        assert_eq!(app.get("/books/2/file.pdf").await.body, edited);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.collect()
    }

    #[tokio::test]
    async fn a_conversion_that_times_out_leaves_no_files_behind() {
        let stuck = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/stuck-converter.sh"
        );
        let app = TestApp::new(&[("PS2PDF_BIN", stuck)]);
        let mut config = app.state.config.clone();
        config.conversion_timeout_secs = 1;
        let cache = config.pdf_cache_dir.clone();
        let converter = PdfConverter::new(config, app.state.state.clone());
        let book = app.state.catalog.snapshot().get_book(2).unwrap().clone();

        converter.ensure_started(&book);
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Some(ConversionState::Failed { error, .. }) = converter.status(&book) {
                assert_eq!(error, "conversion timed out after 1s");
                assert_eq!(names_in(&cache), [""; 0]);
                return;
            }
        }
        panic!("the conversion did not time out");
    }

    #[test]
    fn removes_what_an_interrupted_conversion_left_behind() {
        let app = TestApp::new(&[]);
        let cache = &app.state.config.pdf_cache_dir;
        std::fs::create_dir_all(cache.join(".tmp-7")).unwrap();
        for file in [
            ".tmp-7/7.pdf",
            ".tmp-8-1.pdf",
            ".tmp-8-1.pdf.4rT9xq",
            "9.pdf",
        ] {
            std::fs::write(cache.join(file), SAMPLE_PDF).unwrap();
        }
        PdfConverter::new(app.state.config.clone(), app.state.state.clone());
        assert_eq!(names_in(cache), ["9.pdf"]);
    }
}
