use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

use crate::calibre::{file_mtime_and_size, Book, BookFormat};
use crate::config::Config;
use crate::djvu_outline::{
    count_nodes, parse_djvu_ls, parse_djvu_outline, render_pdfmark, resolve_bookmarks, RawBookmark,
};
use crate::state::StateStore;
use crate::temp_files::{remove_leftovers, TempPath};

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
        remove_leftovers(&config.pdf_cache_dir);
        Self::new_without_cleanup(config, state)
    }

    /// Construct a converter without sweeping leftover `.tmp-*` files (safe when a server may be running).
    pub fn new_without_cleanup(config: Config, state: StateStore) -> Self {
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

    /// Convert a book to PDF synchronously (waiting for completion) and return the PDF path.
    /// When `force` is true, any existing cached PDF is invalidated and regenerated.
    pub async fn convert_now(&self, book: &Book, force: bool) -> Result<PathBuf> {
        let fmt = book
            .preferred_readable_format()
            .with_context(|| format!("book #{} has no readable/convertible format", book.id))?
            .clone();
        let source_path = book
            .resolve_format_path(&self.config.calibre_dir, &fmt)
            .with_context(|| format!("source file for book #{} ({}) missing on disk", book.id, fmt.format))?;

        if fmt.format == "PDF" {
            return Ok(source_path);
        }

        if force {
            if let Ok(Some(old_file)) = self.state.delete_pdf_cache(book.id) {
                let _ = std::fs::remove_file(self.config.pdf_cache_dir.join(old_file));
            }
        } else if let Some(ready) = self.ready_pdf_path(book) {
            return Ok(ready);
        }

        let _permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .context("conversion semaphore closed")?;
        self.convert_to_cache(book.id, &fmt, &source_path).await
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
        // Converters also put temporary files next to their output, so give each one its own folder.
        let work_dir = TempPath::new_in(&self.config.pdf_cache_dir)
            .context("cannot write to the PDF cache")?;
        std::fs::create_dir_all(&*work_dir)?;

        let final_name = format!("{book_id}.pdf");
        let final_path = self.config.pdf_cache_dir.join(&final_name);
        let tmp_path = work_dir.join(&final_name);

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
        let deadline = Instant::now() + Duration::from_secs(limit);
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

        if fmt.format == "DJVU" {
            if let Err(err) = self
                .preserve_djvu_outline(book_id, source_path, &work_dir, &tmp_path, deadline)
                .await
            {
                warn!(
                    book_id,
                    error = %err,
                    "failed to preserve DjVu outline; keeping converted PDF without outline"
                );
            }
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

    /// Best-effort transfer of a DjVu document's native `NAVM` outline into the converted PDF
    /// using `djvused -u -e print-outline` and Ghostscript `pdfmark` injection.
    async fn preserve_djvu_outline(
        &self,
        book_id: i64,
        source_path: &Path,
        work_dir: &Path,
        pdf_path: &Path,
        deadline: Instant,
    ) -> Result<()> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_secs(2) {
            bail!("insufficient timeout budget remaining for outline injection");
        }

        let outline_raw = run_capture_stdout(
            Command::new(&self.config.djvused_bin)
                .arg("-u")
                .arg(source_path)
                .arg("-e")
                .arg("print-outline"),
            remaining,
            "djvused print-outline",
        )
        .await?;

        let raw_bookmarks = parse_djvu_outline(&outline_raw)?;
        if raw_bookmarks.is_empty() {
            return Ok(());
        }

        let page_map = if raw_bookmarks.iter().any(RawBookmark::needs_page_map) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem < Duration::from_secs(2) {
                bail!("insufficient timeout budget remaining for djvused ls");
            }
            let ls_raw = run_capture_stdout(
                Command::new(&self.config.djvused_bin)
                    .arg("-u")
                    .arg(source_path)
                    .arg("-e")
                    .arg("ls"),
                rem,
                "djvused ls",
            )
            .await?;
            parse_djvu_ls(&ls_raw)
        } else {
            HashMap::new()
        };

        let resolved = resolve_bookmarks(&raw_bookmarks, &page_map);
        if resolved.is_empty() {
            return Ok(());
        }

        let entries = count_nodes(&resolved);
        let pdfmark_path = work_dir.join("outline.ps");
        let outlined_path = work_dir.join("outlined.pdf");
        tokio::fs::write(&pdfmark_path, render_pdfmark(&resolved)).await?;

        let rem = deadline.saturating_duration_since(Instant::now());
        if rem < Duration::from_secs(2) {
            bail!("insufficient timeout budget remaining for Ghostscript pdfmark pass");
        }

        let mut gs = Command::new(&self.config.gs_bin);
        gs.arg("-q")
            .arg("-dBATCH")
            .arg("-dNOPAUSE")
            .arg("-dSAFER")
            .arg("-sDEVICE=pdfwrite")
            .arg("-dAutoRotatePages=/None")
            .arg("-dDownsampleColorImages=false")
            .arg("-dDownsampleGrayImages=false")
            .arg("-dDownsampleMonoImages=false")
            .arg("-dPassThroughJPEGImages=true")
            .arg(format!("-sOutputFile={}", outlined_path.display()))
            .arg(pdf_path)
            .arg(&pdfmark_path);

        run_capture_stdout(&mut gs, rem, "gs pdfmark").await?;

        let meta = tokio::fs::metadata(&outlined_path)
            .await
            .context("Ghostscript did not produce outlined PDF")?;
        if meta.len() == 0 {
            bail!("Ghostscript produced an empty outlined PDF");
        }

        tokio::fs::rename(&outlined_path, pdf_path).await?;
        debug!(book_id, entries, "preserved DjVu outline in converted PDF");
        Ok(())
    }
}

async fn run_capture_stdout(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
) -> Result<String> {
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {label}"))?;
    let mut out_pipe = child.stdout.take().expect("stdout is piped");
    let mut err_pipe = child.stderr.take().expect("stderr is piped");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    let finished = async {
        let (r1, r2) = tokio::join!(
            out_pipe.read_to_end(&mut stdout),
            err_pipe.read_to_end(&mut stderr)
        );
        r1?;
        r2?;
        child.wait().await
    };

    let status = match tokio::time::timeout(timeout, finished).await {
        Ok(status) => status?,
        Err(_) => {
            let _ = child.kill().await;
            bail!("{label} timed out");
        }
    };

    if !status.success() {
        let err_str = String::from_utf8_lossy(&stderr);
        let snippet: String = err_str.trim().chars().take(300).collect();
        bail!(
            "{label} exited with status {}: {}",
            status,
            if snippet.is_empty() {
                "no stderr output"
            } else {
                &snippet
            }
        );
    }

    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{names_in, TestApp, SAMPLE_PDF};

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

    #[cfg(unix)]
    fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn djvu_conversion_preserves_outline_via_djvused_and_gs() {
        let app = TestApp::new(&[]);
        // Add a DjVu book (#3) to the throwaway Calibre DB.
        let djvu_dir = app.dir.join("library/Author/DjVu Book (3)");
        std::fs::create_dir_all(&djvu_dir).unwrap();
        std::fs::write(djvu_dir.join("book.djvu"), b"FAKE-DJVU").unwrap();
        rusqlite::Connection::open(app.dir.join("library/metadata.db"))
            .unwrap()
            .execute_batch(
                "INSERT INTO books VALUES (3, 'DjVu Book', 'DjVu Book', '', '2020-01-01', 1.0, 'Author', 'Author/DjVu Book (3)', 'uuid-3', 0);
                 INSERT INTO data (book, format, uncompressed_size, name) VALUES (3, 'DJVU', 9, 'book');",
            )
            .unwrap();

        let fake_ddjvu = write_exec_script(
            &app.dir,
            "fake-ddjvu.sh",
            "#!/bin/sh\nfor last; do out=\"$last\"; done\nprintf '%s' '%PDF-1.4\n%raw-djvu\n%%EOF\n' > \"$out\"\n",
        );
        let fake_djvused = write_exec_script(
            &app.dir,
            "fake-djvused.sh",
            "#!/bin/sh\nprintf '(bookmarks (\"Глава 1\" \"#2\" (\"1.1\" \"#3\")))\\n'\n",
        );
        let fake_gs = write_exec_script(
            &app.dir,
            "fake-gs.sh",
            "#!/bin/sh\nout=\"\"\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    -sOutputFile=*) out=\"${arg#-sOutputFile=}\" ;;\n  esac\ndone\n# Last two args are <raw.pdf> <outline.ps>\nshift $(($# - 2))\ncat \"$1\" \"$2\" > \"$out\"\n",
        );

        let mut config = app.state.config.clone();
        config.ddjvu_bin = fake_ddjvu;
        config.djvused_bin = fake_djvused;
        config.gs_bin = fake_gs;
        let catalog = crate::calibre::CatalogStore::new(
            config.metadata_db.clone(),
            config.data_dir.clone(),
            app.state.state.clone(),
            1,
        );
        let book = catalog.snapshot().get_book(3).unwrap().clone();
        let converter = PdfConverter::new(config.clone(), app.state.state.clone());

        converter.ensure_started(&book);
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Some(ConversionState::Ready) = converter.status(&book) {
                let pdf = converter.ready_pdf_path(&book).unwrap();
                let content = std::fs::read_to_string(pdf).unwrap();
                assert!(content.contains("%raw-djvu"));
                assert!(content.contains("/Title <FEFF0413043B04300432043000200031> /Page 2"));
                assert!(content.contains("/Count 1 /OUT pdfmark"));
                assert!(content.contains("/Page 3 /View [/FitH null] /OUT pdfmark"));
                // Verify no temp folders leaked into pdf_cache_dir
                assert_eq!(names_in(&config.pdf_cache_dir), ["3.pdf"]);
                return;
            }
        }
        panic!("DjVu conversion did not complete");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn djvu_conversion_succeeds_when_outline_tools_are_missing() {
        let app = TestApp::new(&[]);
        let djvu_dir = app.dir.join("library/Author/DjVu Book (4)");
        std::fs::create_dir_all(&djvu_dir).unwrap();
        std::fs::write(djvu_dir.join("book.djvu"), b"FAKE-DJVU").unwrap();
        rusqlite::Connection::open(app.dir.join("library/metadata.db"))
            .unwrap()
            .execute_batch(
                "INSERT INTO books VALUES (4, 'DjVu No Outline', 'DjVu No Outline', '', '2020-01-01', 1.0, 'Author', 'Author/DjVu Book (4)', 'uuid-4', 0);
                 INSERT INTO data (book, format, uncompressed_size, name) VALUES (4, 'DJVU', 9, 'book');",
            )
            .unwrap();

        let fake_ddjvu = write_exec_script(
            &app.dir,
            "fake-ddjvu-2.sh",
            "#!/bin/sh\nfor last; do out=\"$last\"; done\nprintf '%s' '%PDF-1.4\n%raw-no-outline\n%%EOF\n' > \"$out\"\n",
        );

        let mut config = app.state.config.clone();
        config.ddjvu_bin = fake_ddjvu;
        config.djvused_bin = PathBuf::from("/nonexistent/djvused");
        config.gs_bin = PathBuf::from("/nonexistent/gs");
        let catalog = crate::calibre::CatalogStore::new(
            config.metadata_db.clone(),
            config.data_dir.clone(),
            app.state.state.clone(),
            1,
        );
        let book = catalog.snapshot().get_book(4).unwrap().clone();
        let converter = PdfConverter::new(config.clone(), app.state.state.clone());

        converter.ensure_started(&book);
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Some(ConversionState::Ready) = converter.status(&book) {
                let pdf = converter.ready_pdf_path(&book).unwrap();
                let content = std::fs::read_to_string(pdf).unwrap();
                assert!(content.contains("%raw-no-outline"));
                assert_eq!(names_in(&config.pdf_cache_dir), ["4.pdf"]);
                return;
            }
        }
        panic!("DjVu conversion should succeed even when outline tools fail");
    }
}
