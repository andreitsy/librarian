//! Direct local CLI execution against `CALIBRE_DIR` (read-only) and `DATA_DIR` (`state.db`).

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

use crate::calibre::{Book, FacetCount};
use crate::cli::args::{CliCommand, FacetKind};
use crate::cli::format;
use crate::local_books;
use crate::routes::annotations::is_complete_pdf;
use crate::routes::api::{self, BooksApiQuery, ConversionStatusJson};
use crate::routes::files::sanitize_filename;
use crate::routes::notes::as_markdown;
use crate::routes::AppState;
use crate::state::DeleteNoteResult;
use crate::temp_files::TempPath;

pub async fn run_local<W: Write>(
    state: &AppState,
    cmd: &CliCommand,
    json: bool,
    out: &mut W,
) -> Result<()> {
    match cmd {
        CliCommand::Status => {
            let status = api::build_status(state);
            format::print_status(out, &status, json)?;
        }
        CliCommand::Search {
            q,
            author,
            tag,
            series,
            format: fmt,
            status,
            sort,
            page,
            limit,
        } => {
            let list = api::build_book_list(
                state,
                &BooksApiQuery {
                    q: q.clone(),
                    author: author.clone(),
                    tag: tag.clone(),
                    series: series.clone(),
                    format: fmt.clone(),
                    status: status.clone(),
                    sort: sort.clone(),
                    page: *page,
                    limit: *limit,
                },
            );
            format::print_book_list(out, &list, json)?;
        }
        CliCommand::Show { id } => {
            let detail =
                api::build_book_detail(state, *id).with_context(|| format!("book #{id} not found"))?;
            format::print_book_detail(out, &detail, json)?;
        }
        CliCommand::Facets { kind, q } => {
            let snap = state.catalog.snapshot();
            let raw: &[FacetCount] = match kind {
                FacetKind::Authors => &snap.authors,
                FacetKind::Tags => &snap.tags,
                FacetKind::Series => &snap.series,
            };
            let needle = q.trim().to_lowercase();
            let filtered: Vec<FacetCount> = if needle.is_empty() {
                raw.to_vec()
            } else {
                raw.iter()
                    .filter(|f| f.name.to_lowercase().contains(&needle))
                    .cloned()
                    .collect()
            };
            format::print_facets(out, kind.as_str(), &filtered, json)?;
        }
        CliCommand::Add {
            file,
            book_id,
            cover,
            meta,
        } => {
            let new_id = if let Some(target_id) = book_id {
                ensure!(file.is_file(), "book file not found: {}", file.display());
                let root = local_books::books_root(&state.config.data_dir);
                std::fs::create_dir_all(&root)?;
                let staged = TempPath::new_in(&root)?;
                std::fs::copy(file, &*staged)
                    .with_context(|| format!("failed to copy {}", file.display()))?;
                let staged_cover = match cover {
                    Some(path) => {
                        ensure!(path.is_file(), "cover file not found: {}", path.display());
                        let staged = TempPath::new_in(&root)?;
                        std::fs::copy(path, &*staged)
                            .with_context(|| format!("failed to copy cover {}", path.display()))?;
                        Some(staged)
                    }
                    None => None,
                };
                let source_name = meta
                    .filename
                    .as_deref()
                    .or_else(|| file.file_name().and_then(|n| n.to_str()));
                local_books::add_format_to_local_book(
                    &state.config.data_dir,
                    &state.catalog,
                    &state.state,
                    *target_id,
                    staged,
                    meta.format.as_deref(),
                    source_name,
                )?;
                if let Some(staged_cover) = staged_cover {
                    local_books::set_local_book_cover(
                        &state.config.data_dir,
                        &state.catalog,
                        &state.state,
                        *target_id,
                        staged_cover,
                    )?;
                }
                *target_id
            } else {
                let book = local_books::add_book_from_file(
                    &state.config.data_dir,
                    &state.catalog,
                    &state.state,
                    file,
                    meta,
                    cover.as_deref(),
                )?;
                book.id
            };
            let detail = api::build_book_detail(state, new_id)
                .with_context(|| format!("added book #{new_id} missing from catalog"))?;
            format::print_book_detail(out, &detail, json)?;
        }
        CliCommand::Remove { id } => {
            local_books::remove_local_book(
                &state.config.data_dir,
                &state.config.pdf_cache_dir,
                &state.catalog,
                &state.state,
                &state.annotations,
                *id,
            )?;
            if json {
                format::print_json(out, &serde_json::json!({ "removed": id }))?;
            } else {
                writeln!(out, "Removed local book #{id}.")?;
            }
        }
        CliCommand::Download {
            id,
            format: fmt_opt,
            pdf,
            annotated,
            output,
        } => {
            let mode_count = usize::from(*annotated)
                + usize::from(*pdf)
                + usize::from(fmt_opt.is_some());
            ensure!(
                mode_count <= 1,
                "use at most one of --format, --pdf, or --annotated"
            );

            let book = find_book(state, *id)?;
            let safe_title = sanitize_filename(&book.title, book.id);

            let (src_path, default_name) = if *annotated {
                let copy = state
                    .annotations
                    .copy_of(&book)
                    .with_context(|| format!("book #{id} has no annotations"))?;
                (copy.path, format!("{safe_title} (annotated).pdf"))
            } else if *pdf {
                let path = match state.readable_pdf(&book) {
                    Some(p) => p.path,
                    None => state.converter.convert_now(&book, false).await?,
                };
                (path, format!("{safe_title}.pdf"))
            } else if let Some(raw_fmt) = fmt_opt {
                let upper = raw_fmt.trim().trim_start_matches('.').to_ascii_uppercase();
                let fmt = book
                    .formats
                    .iter()
                    .find(|f| f.format == upper)
                    .with_context(|| format!("book #{id} does not have format {upper}"))?;
                let path = book
                    .resolve_format_path(&state.config.calibre_dir, fmt)
                    .with_context(|| format!("format file {upper} for book #{id} is missing on disk"))?;
                (path, format!("{safe_title}.{}", fmt.format.to_ascii_lowercase()))
            } else {
                let fmt = book
                    .preferred_readable_format()
                    .or_else(|| book.formats.first())
                    .with_context(|| format!("book #{id} has no downloadable formats"))?;
                let path = book
                    .resolve_format_path(&state.config.calibre_dir, fmt)
                    .with_context(|| {
                        format!(
                            "format file {} for book #{id} is missing on disk",
                            fmt.format
                        )
                    })?;
                (path, format!("{safe_title}.{}", fmt.format.to_ascii_lowercase()))
            };

            write_downloaded_file(&src_path, output.as_deref(), &default_name, *id, json, out)?;
        }
        CliCommand::Convert { id, output, force } => {
            let book = find_book(state, *id)?;
            let source_format = book
                .preferred_readable_format()
                .map(|f| f.format.clone())
                .with_context(|| format!("book #{id} has no convertible format"))?;

            let pdf_path = state.converter.convert_now(&book, *force).await?;
            let saved_to = if let Some(dest) = output {
                if dest.as_os_str() == "-" {
                    let mut src = std::fs::File::open(&pdf_path)?;
                    std::io::copy(&mut src, out)?;
                    return Ok(());
                }
                copy_file_to(dest, &pdf_path)?;
                Some(dest.display().to_string())
            } else {
                None
            };

            let st = ConversionStatusJson {
                book_id: *id,
                status: "ready".into(),
                source_format: Some(source_format),
                error: None,
            };
            format::print_conversion(out, &st, saved_to.as_deref(), json)?;
        }
        CliCommand::Edit { id, reset, fields } => {
            let book = find_book(state, *id)?;
            let detail = if *reset {
                state.state.delete_overrides(*id, &book.uuid)?;
                state.catalog.update_overrides()?;
                api::build_book_detail(state, *id)
                    .with_context(|| format!("book #{id} not found"))?
            } else {
                api::apply_metadata_edits(state, *id, fields)
                    .map_err(|(_, msg)| anyhow::anyhow!(msg))?
            };
            format::print_book_detail(out, &detail, json)?;
        }
        CliCommand::Progress {
            id,
            page,
            total,
            zoom,
            finished,
            not_opened,
        } => {
            let book = find_book(state, *id)?;

            if *not_opened {
                state.state.delete_progress(*id, &book.uuid)?;
                format::print_progress(out, *id, None, json)?;
            } else if page.is_none() && total.is_none() && zoom.is_none() && finished.is_none() {
                let p = state.state.get_progress(*id, &book.uuid)?;
                format::print_progress(out, *id, p.as_ref(), json)?;
            } else {
                if let Some(p) = page {
                    ensure!(*p >= 1, "--page must be >= 1");
                }
                let existing = state.state.get_progress(*id, &book.uuid)?;
                let current_page = page.unwrap_or_else(|| {
                    existing.as_ref().map_or(1, |p| p.current_page.max(1))
                });
                let updated = state.state.upsert_progress(
                    *id,
                    &book.uuid,
                    current_page,
                    *total,
                    zoom.as_deref(),
                    *finished,
                )?;
                format::print_progress(out, *id, Some(&updated), json)?;
            }
        }
        CliCommand::Favorite { id, state: target } => {
            let book = find_book(state, *id)?;
            let fav = match target {
                Some(v) => state.state.set_favorite(*id, &book.uuid, *v)?,
                None => state.state.toggle_favorite(*id, &book.uuid)?,
            };
            if json {
                format::print_json(out, &serde_json::json!({ "book_id": id, "favorite": fav }))?;
            } else {
                writeln!(out, "Book #{id}: favorite = {fav}")?;
            }
        }
        CliCommand::BookmarksList { id } => {
            let book = find_book(state, *id)?;
            let items = state.state.list_bookmarks(*id, &book.uuid)?;
            format::print_bookmarks(out, &items, json)?;
        }
        CliCommand::BookmarkAdd { id, page, label } => {
            let book = find_book(state, *id)?;
            ensure!(*page >= 1, "page must be >= 1");
            let bm = state.state.add_bookmark(*id, &book.uuid, *page, label)?;
            if json {
                format::print_json(out, &bm)?;
            } else {
                writeln!(out, "Added bookmark #{} on p.{} for book #{id}.", bm.id, bm.page)?;
            }
        }
        CliCommand::BookmarkDelete { bookmark_id } => {
            let deleted = state.state.delete_bookmark(*bookmark_id)?;
            ensure!(deleted, "bookmark #{bookmark_id} not found");
            if json {
                format::print_json(out, &serde_json::json!({ "deleted": bookmark_id }))?;
            } else {
                writeln!(out, "Deleted bookmark #{bookmark_id}.")?;
            }
        }
        CliCommand::NotesList { id } => {
            let book = find_book(state, *id)?;
            let items = state.state.list_notes(*id, &book.uuid)?;
            format::print_notes(out, &items, json)?;
        }
        CliCommand::NoteAdd { id, page, body } => {
            let book = find_book(state, *id)?;
            if let Some(p) = page {
                ensure!(*p >= 1, "page must be >= 1");
            }
            let clean = tidy_note_body(body)?;
            let note = state.state.add_note(*id, &book.uuid, *page, clean)?;
            if json {
                format::print_json(out, &note)?;
            } else {
                writeln!(out, "Added note #{} for book #{id}.", note.id)?;
            }
        }
        CliCommand::NoteEdit {
            id,
            note_id,
            page,
            body,
        } => {
            if let Some(p) = page {
                ensure!(*p >= 1, "page must be >= 1");
            }
            let book = find_book(state, *id)?;
            let existing = state
                .state
                .get_note(*id, &book.uuid, *note_id)?
                .with_context(|| format!("note #{note_id} not found for book #{id}"))?;
            let clean = tidy_note_body(body)?;
            let eff_page = page.or(existing.page);
            let note = state
                .state
                .update_note(*id, &book.uuid, *note_id, &existing.seen(), eff_page, clean)?
                .with_context(|| format!("note #{note_id} was modified concurrently"))?;
            if json {
                format::print_json(out, &note)?;
            } else {
                writeln!(out, "Updated note #{} for book #{id}.", note.id)?;
            }
        }
        CliCommand::NoteDelete { id, note_id } => {
            let book = find_book(state, *id)?;
            let note = state
                .state
                .get_note(*id, &book.uuid, *note_id)?
                .with_context(|| format!("note #{note_id} not found for book #{id}"))?;
            let deleted = state.state.delete_note(*id, &book.uuid, *note_id, &note.seen())?;
            ensure!(
                deleted != DeleteNoteResult::Conflict,
                "note #{note_id} was modified concurrently"
            );
            if json {
                format::print_json(
                    out,
                    &serde_json::json!({ "book_id": id, "deleted": note_id }),
                )?;
            } else {
                writeln!(out, "Deleted note #{note_id} from book #{id}.")?;
            }
        }
        CliCommand::NotesExport { id, output } => {
            let book = find_book(state, *id)?;
            let notes = state.state.list_notes(*id, &book.uuid)?;
            let bookmarks = state.state.list_bookmarks(*id, &book.uuid)?;
            let md = as_markdown(&book, &notes, &bookmarks);

            match output {
                Some(dest) if dest.as_os_str() != "-" => {
                    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(dest, md.as_bytes())
                        .with_context(|| format!("failed to write {}", dest.display()))?;
                    if json {
                        format::print_json(
                            out,
                            &serde_json::json!({
                                "book_id": id,
                                "output": dest.display().to_string(),
                                "bytes": md.len(),
                            }),
                        )?;
                    } else {
                        writeln!(out, "Exported notes for book #{id} -> {}", dest.display())?;
                    }
                }
                _ => {
                    out.write_all(md.as_bytes())?;
                }
            }
        }
        CliCommand::AnnotationsList => {
            let list = api::build_annotated_list(state);
            format::print_annotations_list(out, &list, json)?;
        }
        CliCommand::AnnotationsStatus { id } => {
            let book = find_book(state, *id)?;
            let info = api::build_annotated_info(state, &book);
            format::print_annotation_status(out, *id, &info, json)?;
        }
        CliCommand::AnnotationsExport { id, output } => {
            let book = find_book(state, *id)?;
            let copy = state
                .annotations
                .copy_of(&book)
                .with_context(|| format!("book #{id} has no annotations"))?;
            let default_name = format!("{} (annotated).pdf", sanitize_filename(&book.title, book.id));
            write_downloaded_file(&copy.path, output.as_deref(), &default_name, *id, json, out)?;
        }
        CliCommand::AnnotationsImport { id, file } => {
            let book = find_book(state, *id)?;
            ensure!(file.is_file(), "PDF file not found: {}", file.display());
            let mut check = std::fs::File::open(file)?;
            ensure!(
                is_complete_pdf(&mut check)?,
                "{} is not a complete PDF file",
                file.display()
            );

            let temp = state.annotations.new_file()?;
            std::fs::copy(file, &*temp)
                .with_context(|| format!("failed to copy {}", file.display()))?;
            {
                let _guard = state.annotations.lock();
                let source = state.annotations.source_of(&book).unwrap_or_default();
                state.annotations.replace(&book, temp, &source)?;
            }
            let info = api::build_annotated_info(state, &book);
            format::print_annotation_status(out, *id, &info, json)?;
        }
        CliCommand::AnnotationsDiscard { id } => {
            let book = find_book(state, *id)?;
            {
                let _guard = state.annotations.lock();
                state.annotations.remove(&book)?;
            }
            if json {
                format::print_json(out, &serde_json::json!({ "discarded": id }))?;
            } else {
                writeln!(out, "Discarded annotations for book #{id}.")?;
            }
        }
    }
    Ok(())
}

fn find_book(state: &AppState, id: i64) -> Result<Book> {
    let snap = state.catalog.snapshot();
    let book = snap.get_book(id).cloned();
    book.with_context(|| format!("book #{id} not found"))
}

fn tidy_note_body(raw: &str) -> Result<String> {
    let body = raw.replace("\r\n", "\n");
    let body = body.trim_start_matches('\n').trim_end();
    ensure!(!body.is_empty(), "note body is empty");
    Ok(body.to_owned())
}

fn copy_file_to(dest: &Path, src: &Path) -> Result<u64> {
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dest)
        .with_context(|| format!("failed to write {}", dest.display()))
}

fn write_downloaded_file<W: Write>(
    src_path: &Path,
    output: Option<&Path>,
    default_name: &str,
    book_id: i64,
    json: bool,
    out: &mut W,
) -> Result<()> {
    if output.is_some_and(|p| p.as_os_str() == "-") {
        let mut src = std::fs::File::open(src_path)?;
        std::io::copy(&mut src, out)?;
        return Ok(());
    }
    let dest = output
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_name));
    let bytes = copy_file_to(&dest, src_path)?;
    if json {
        format::print_json(
            out,
            &serde_json::json!({
                "book_id": book_id,
                "output": dest.display().to_string(),
                "bytes": bytes,
            }),
        )?;
    } else {
        writeln!(out, "Saved book #{book_id} -> {} ({bytes} bytes)", dest.display())?;
    }
    Ok(())
}
