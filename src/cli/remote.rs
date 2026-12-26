//! Remote CLI execution over HTTP/HTTPS against a running Librarian server (`--url` / `LIBRARIAN_URL`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use tokio::io::AsyncWriteExt;

use crate::calibre::FacetCount;
use crate::cli::args::CliCommand;
use crate::cli::format;
use crate::routes::annotations::is_complete_pdf;
use crate::routes::api::{
    AnnotatedBookSummary, BookDetailResponse, BookListResponse, ConversionStatusJson,
    StatusResponse,
};
use crate::routes::files::sanitize_filename;
use crate::state::{Bookmark, Note, ReadingProgress};

pub async fn run_remote<W: Write>(
    base_url: &str,
    cmd: &CliCommand,
    json: bool,
    out: &mut W,
) -> Result<()> {
    let base = base_url.trim_end_matches('/');
    ensure!(
        base.starts_with("http://") || base.starts_with("https://"),
        "invalid --url '{base_url}' (must start with http:// or https://)"
    );
    let client = reqwest::Client::builder()
        .user_agent(concat!("librarian-cli/", env!("CARGO_PKG_VERSION")))
        .build()?;

    match cmd {
        CliCommand::Status => {
            let res = check(client.get(format!("{base}/api/status")).send().await?).await?;
            let status: StatusResponse = res.json().await?;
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
            let mut params: Vec<(&str, String)> = Vec::new();
            if !q.is_empty() {
                params.push(("q", q.clone()));
            }
            if !author.is_empty() {
                params.push(("author", author.clone()));
            }
            if !tag.is_empty() {
                params.push(("tag", tag.clone()));
            }
            if !series.is_empty() {
                params.push(("series", series.clone()));
            }
            if !fmt.is_empty() {
                params.push(("format", fmt.clone()));
            }
            if !status.is_empty() {
                params.push(("status", status.clone()));
            }
            if !sort.is_empty() {
                params.push(("sort", sort.clone()));
            }
            if *page > 0 {
                params.push(("page", page.to_string()));
            }
            if *limit > 0 {
                params.push(("limit", limit.to_string()));
            }
            let res = check(
                client
                    .get(format!("{base}/api/books"))
                    .query(&params)
                    .send()
                    .await?,
            )
            .await?;
            let list: BookListResponse = res.json().await?;
            format::print_book_list(out, &list, json)?;
        }
        CliCommand::Show { id } => {
            let detail = fetch_book_detail(&client, base, *id).await?;
            format::print_book_detail(out, &detail, json)?;
        }
        CliCommand::Facets { kind, q } => {
            let mut req = client.get(format!("{base}/api/{}", kind.as_str()));
            if !q.is_empty() {
                req = req.query(&[("q", q.as_str())]);
            }
            let res = check(req.send().await?).await?;
            let items: Vec<FacetCount> = res.json().await?;
            format::print_facets(out, kind.as_str(), &items, json)?;
        }
        CliCommand::Add {
            file,
            book_id,
            cover,
            meta,
        } => {
            ensure!(file.is_file(), "book file not found: {}", file.display());
            // Before anything is sent, so that a second try doesn't add the book twice.
            let cover_file = match cover {
                Some(path) => {
                    ensure!(path.is_file(), "cover file not found: {}", path.display());
                    let file = tokio::fs::File::open(path).await;
                    Some(file.with_context(|| format!("failed to open cover {}", path.display()))?)
                }
                None => None,
            };
            let filename = meta
                .filename
                .clone()
                .or_else(|| {
                    file.file_name()
                        .and_then(|n| n.to_str())
                        .map(ToOwned::to_owned)
                });
            let tokio_file = tokio::fs::File::open(file)
                .await
                .with_context(|| format!("failed to open {}", file.display()))?;
            let body = reqwest::Body::from(tokio_file);

            let mut detail: BookDetailResponse = if let Some(target_id) = book_id {
                let mut params: Vec<(&str, String)> = Vec::new();
                if let Some(f) = &meta.format {
                    params.push(("format", f.clone()));
                }
                if let Some(name) = &filename {
                    params.push(("filename", name.clone()));
                }
                let res = check(
                    client
                        .post(format!("{base}/api/books/{target_id}/formats"))
                        .query(&params)
                        .body(body)
                        .send()
                        .await?,
                )
                .await?;
                res.json().await?
            } else {
                let mut params: Vec<(&str, String)> = Vec::new();
                push_opt(&mut params, "title", meta.title.as_deref());
                push_opt(&mut params, "authors", meta.authors.as_deref());
                push_opt(&mut params, "tags", meta.tags.as_deref());
                push_opt(&mut params, "series", meta.series.as_deref());
                if let Some(idx) = meta.series_index {
                    params.push(("series_index", idx.to_string()));
                }
                push_opt(&mut params, "publisher", meta.publisher.as_deref());
                push_opt(&mut params, "pubdate", meta.pubdate.as_deref());
                push_opt(&mut params, "languages", meta.languages.as_deref());
                if let Some(r) = meta.rating {
                    params.push(("rating", r.to_string()));
                }
                push_opt(&mut params, "description", meta.description.as_deref());
                push_opt(&mut params, "format", meta.format.as_deref());
                push_opt(&mut params, "filename", filename.as_deref());

                let res = check(
                    client
                        .post(format!("{base}/api/books"))
                        .query(&params)
                        .body(body)
                        .send()
                        .await?,
                )
                .await?;
                res.json().await?
            };

            if let Some(cover_file) = cover_file {
                let url = format!("{base}/api/books/{}/cover", detail.id);
                let sent = client.put(url).body(reqwest::Body::from(cover_file)).send();
                async { check(sent.await?).await }
                    .await
                    .with_context(|| {
                        format!("the file is saved as book #{}, but not the cover", detail.id)
                    })?;
                detail = fetch_book_detail(&client, base, detail.id).await?;
            }

            format::print_book_detail(out, &detail, json)?;
        }
        CliCommand::Remove { id } => {
            check(client.delete(format!("{base}/api/books/{id}")).send().await?).await?;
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

            let detail = fetch_book_detail(&client, base, *id).await?;
            let safe_title = sanitize_filename(&detail.title, detail.id);

            let (url, default_name) = if *annotated {
                (
                    format!("{base}/books/{id}/annotated.pdf"),
                    format!("{safe_title} (annotated).pdf"),
                )
            } else if *pdf {
                if detail.needs_conversion && !detail.annotations.annotated {
                    convert_and_wait(&client, base, *id, false).await?;
                }
                (
                    format!("{base}/books/{id}/file.pdf"),
                    format!("{safe_title}.pdf"),
                )
            } else {
                let fmt = fmt_opt
                    .as_deref()
                    .map(|f| f.trim().trim_start_matches('.').to_ascii_uppercase())
                    .or_else(|| detail.preferred_format.clone())
                    .or_else(|| detail.formats.first().map(|f| f.format.clone()))
                    .with_context(|| format!("book #{id} has no downloadable formats"))?;
                (
                    format!("{base}/books/{id}/download/{fmt}"),
                    format!("{safe_title}.{}", fmt.to_ascii_lowercase()),
                )
            };

            let res = check(client.get(&url).send().await?).await?;
            stream_download(res, output.as_deref(), &default_name, *id, json, out).await?;
        }
        CliCommand::Convert { id, output, force } => {
            let st = convert_and_wait(&client, base, *id, *force).await?;
            let saved_to = if let Some(dest) = output {
                let res = check(client.get(format!("{base}/books/{id}/file.pdf")).send().await?)
                    .await?;
                if dest.as_os_str() == "-" {
                    write_response_to_writer(res, out).await?;
                    return Ok(());
                }
                write_response_to_path(res, dest).await?;
                Some(dest.display().to_string())
            } else {
                None
            };
            format::print_conversion(out, &st, saved_to.as_deref(), json)?;
        }
        CliCommand::Edit { id, reset, fields } => {
            let res = if *reset {
                check(
                    client
                        .delete(format!("{base}/api/books/{id}/metadata"))
                        .send()
                        .await?,
                )
                .await?
            } else {
                check(
                    client
                        .put(format!("{base}/api/books/{id}/metadata"))
                        .json(fields)
                        .send()
                        .await?,
                )
                .await?
            };
            let detail: BookDetailResponse = res.json().await?;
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
            if *not_opened {
                check(
                    client
                        .delete(format!("{base}/api/books/{id}/progress"))
                        .send()
                        .await?,
                )
                .await?;
                format::print_progress(out, *id, None, json)?;
            } else if page.is_none() && total.is_none() && zoom.is_none() && finished.is_none() {
                let detail = fetch_book_detail(&client, base, *id).await?;
                format::print_progress(out, *id, detail.progress.as_ref(), json)?;
            } else {
                if let Some(p) = page {
                    ensure!(*p >= 1, "--page must be >= 1");
                }
                let detail = fetch_book_detail(&client, base, *id).await?;
                let current_page = page.unwrap_or_else(|| {
                    detail
                        .progress
                        .as_ref()
                        .map_or(1, |p| p.current_page.max(1))
                });
                let payload = serde_json::json!({
                    "current_page": current_page,
                    "total_pages": total,
                    "zoom": zoom,
                    "is_finished": finished,
                });
                let res = check(
                    client
                        .put(format!("{base}/api/books/{id}/progress"))
                        .json(&payload)
                        .send()
                        .await?,
                )
                .await?;
                let updated: ReadingProgress = res.json().await?;
                format::print_progress(out, *id, Some(&updated), json)?;
            }
        }
        CliCommand::Favorite { id, state: target } => {
            let _ = fetch_book_detail(&client, base, *id).await?;
            let res = match target {
                Some(v) => {
                    check(
                        client
                            .put(format!("{base}/api/books/{id}/favorite"))
                            .json(&serde_json::json!({ "favorite": v }))
                            .send()
                            .await?,
                    )
                    .await?
                }
                None => {
                    check(
                        client
                            .post(format!("{base}/api/books/{id}/favorite"))
                            .send()
                            .await?,
                    )
                    .await?
                }
            };
            let val: serde_json::Value = res.json().await?;
            let fav = val["favorite"].as_bool().unwrap_or(false);
            if json {
                format::print_json(out, &serde_json::json!({ "book_id": id, "favorite": fav }))?;
            } else {
                writeln!(out, "Book #{id}: favorite = {fav}")?;
            }
        }
        CliCommand::BookmarksList { id } => {
            let _ = fetch_book_detail(&client, base, *id).await?;
            let res = check(
                client
                    .get(format!("{base}/api/books/{id}/bookmarks"))
                    .send()
                    .await?,
            )
            .await?;
            let items: Vec<Bookmark> = res.json().await?;
            format::print_bookmarks(out, &items, json)?;
        }
        CliCommand::BookmarkAdd { id, page, label } => {
            ensure!(*page >= 1, "page must be >= 1");
            let _ = fetch_book_detail(&client, base, *id).await?;
            let res = check(
                client
                    .post(format!("{base}/api/books/{id}/bookmarks"))
                    .json(&serde_json::json!({ "page": page, "label": label }))
                    .send()
                    .await?,
            )
            .await?;
            let bm: Bookmark = res.json().await?;
            if json {
                format::print_json(out, &bm)?;
            } else {
                writeln!(out, "Added bookmark #{} on p.{} for book #{id}.", bm.id, bm.page)?;
            }
        }
        CliCommand::BookmarkDelete { bookmark_id } => {
            check(
                client
                    .delete(format!("{base}/api/bookmarks/{bookmark_id}"))
                    .send()
                    .await?,
            )
            .await?;
            if json {
                format::print_json(out, &serde_json::json!({ "deleted": bookmark_id }))?;
            } else {
                writeln!(out, "Deleted bookmark #{bookmark_id}.")?;
            }
        }
        CliCommand::NotesList { id } => {
            let res = check(
                client
                    .get(format!("{base}/api/books/{id}/notes"))
                    .send()
                    .await?,
            )
            .await?;
            let items: Vec<Note> = res.json().await?;
            format::print_notes(out, &items, json)?;
        }
        CliCommand::NoteAdd { id, page, body } => {
            if let Some(p) = page {
                ensure!(*p >= 1, "page must be >= 1");
            }
            let res = check(
                client
                    .post(format!("{base}/api/books/{id}/notes"))
                    .json(&serde_json::json!({ "page": page, "body": body }))
                    .send()
                    .await?,
            )
            .await?;
            let note: Note = res.json().await?;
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
            // Fetch existing note so omitting --page preserves the existing page assignment.
            let notes: Vec<Note> = check(
                client
                    .get(format!("{base}/api/books/{id}/notes"))
                    .send()
                    .await?,
            )
            .await?
            .json()
            .await?;
            let existing = notes
                .into_iter()
                .find(|n| n.id == *note_id)
                .with_context(|| format!("note #{note_id} not found for book #{id}"))?;
            let eff_page = page.or(existing.page);

            let res = check(
                client
                    .put(format!("{base}/api/books/{id}/notes/{note_id}"))
                    .json(&serde_json::json!({
                        "page": eff_page,
                        "body": body,
                        "version": existing.version,
                    }))
                    .send()
                    .await?,
            )
            .await?;
            let note: Note = res.json().await?;
            if json {
                format::print_json(out, &note)?;
            } else {
                writeln!(out, "Updated note #{} for book #{id}.", note.id)?;
            }
        }
        CliCommand::NoteDelete { id, note_id } => {
            check(
                client
                    .delete(format!("{base}/api/books/{id}/notes/{note_id}"))
                    .send()
                    .await?,
            )
            .await?;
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
            let res = check(client.get(format!("{base}/books/{id}/notes.md")).send().await?).await?;
            let md = res.text().await?;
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
            let res = check(client.get(format!("{base}/api/annotations")).send().await?).await?;
            let items: Vec<AnnotatedBookSummary> = res.json().await?;
            format::print_annotations_list(out, &items, json)?;
        }
        CliCommand::AnnotationsStatus { id } => {
            let detail = fetch_book_detail(&client, base, *id).await?;
            format::print_annotation_status(out, *id, &detail.annotations, json)?;
        }
        CliCommand::AnnotationsExport { id, output } => {
            let detail = fetch_book_detail(&client, base, *id).await?;
            let default_name = format!(
                "{} (annotated).pdf",
                sanitize_filename(&detail.title, detail.id)
            );
            let res = check(
                client
                    .get(format!("{base}/books/{id}/annotated.pdf"))
                    .send()
                    .await?,
            )
            .await?;
            stream_download(res, output.as_deref(), &default_name, *id, json, out).await?;
        }
        CliCommand::AnnotationsImport { id, file } => {
            ensure!(file.is_file(), "PDF file not found: {}", file.display());
            let mut check_f = std::fs::File::open(file)?;
            ensure!(
                is_complete_pdf(&mut check_f)?,
                "{} is not a complete PDF file",
                file.display()
            );

            let ver_res = check(
                client
                    .get(format!("{base}/api/books/{id}/pdf-version"))
                    .send()
                    .await?,
            )
            .await?;
            let ver: serde_json::Value = ver_res.json().await?;
            let base_ver = ver["version"].as_str().unwrap_or("").to_string();
            let uuid = ver["uuid"].as_str().unwrap_or("").to_string();
            let source = ver["source"].as_str().unwrap_or("").to_string();

            let tokio_file = tokio::fs::File::open(file).await?;
            check(
                client
                    .put(format!("{base}/api/books/{id}/annotated.pdf"))
                    .query(&[
                        ("base", base_ver.as_str()),
                        ("offset", "0"),
                        ("source", source.as_str()),
                        ("uuid", uuid.as_str()),
                    ])
                    .body(reqwest::Body::from(tokio_file))
                    .send()
                    .await?,
            )
            .await?;

            let detail = fetch_book_detail(&client, base, *id).await?;
            format::print_annotation_status(out, *id, &detail.annotations, json)?;
        }
        CliCommand::AnnotationsDiscard { id } => {
            let detail = fetch_book_detail(&client, base, *id).await?;
            check(
                client
                    .delete(format!("{base}/api/books/{id}/annotated.pdf"))
                    .query(&[("v", &detail.annotations.version), ("uuid", &detail.uuid)])
                    .send()
                    .await?,
            )
            .await?;
            if json {
                format::print_json(out, &serde_json::json!({ "discarded": id }))?;
            } else {
                writeln!(out, "Discarded annotations for book #{id}.")?;
            }
        }
    }

    Ok(())
}

async fn fetch_book_detail(
    client: &reqwest::Client,
    base: &str,
    id: i64,
) -> Result<BookDetailResponse> {
    let res = check(client.get(format!("{base}/api/books/{id}")).send().await?).await?;
    Ok(res.json().await?)
}

async fn convert_and_wait(
    client: &reqwest::Client,
    base: &str,
    id: i64,
    force: bool,
) -> Result<ConversionStatusJson> {
    let mut req = client.post(format!("{base}/api/books/{id}/convert"));
    if force {
        req = req.query(&[("force", "true")]);
    }
    let mut st: ConversionStatusJson = check(req.send().await?).await?.json().await?;
    while matches!(st.status.as_str(), "queued" | "converting") {
        tokio::time::sleep(Duration::from_millis(200)).await;
        st = check(
            client
                .get(format!("{base}/api/books/{id}/convert"))
                .send()
                .await?,
        )
        .await?
        .json()
        .await?;
    }
    if st.status == "failed" {
        bail!(
            "conversion failed: {}",
            st.error.as_deref().unwrap_or("unknown error")
        );
    }
    ensure!(
        st.status == "ready",
        "unexpected conversion status: {}",
        st.status
    );
    Ok(st)
}

async fn check(res: reqwest::Response) -> Result<reqwest::Response> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    let body = res.text().await.unwrap_or_default();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
        if let Some(msg) = json.get("error").and_then(|v| v.as_str()) {
            bail!("HTTP {}: {msg}", status.as_u16());
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        bail!("HTTP {}", status);
    }
    bail!("HTTP {}: {trimmed}", status.as_u16());
}

fn push_opt(params: &mut Vec<(&'static str, String)>, key: &'static str, val: Option<&str>) {
    if let Some(v) = val {
        params.push((key, v.to_string()));
    }
}

async fn write_response_to_writer<W: Write>(
    mut res: reqwest::Response,
    out: &mut W,
) -> Result<u64> {
    let mut total = 0u64;
    while let Some(chunk) = res.chunk().await? {
        out.write_all(&chunk)?;
        total += chunk.len() as u64;
    }
    Ok(total)
}

async fn write_response_to_path(mut res: reqwest::Response, dest: &Path) -> Result<u64> {
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("failed to create {}", dest.display()))?;
    let mut total = 0u64;
    while let Some(chunk) = res.chunk().await? {
        file.write_all(&chunk).await?;
        total += chunk.len() as u64;
    }
    file.flush().await?;
    Ok(total)
}

async fn stream_download<W: Write>(
    res: reqwest::Response,
    output: Option<&Path>,
    default_name: &str,
    book_id: i64,
    json: bool,
    out: &mut W,
) -> Result<()> {
    if output.is_some_and(|p| p.as_os_str() == "-") {
        write_response_to_writer(res, out).await?;
        return Ok(());
    }
    let dest = output
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_name));
    let bytes = write_response_to_path(res, &dest).await?;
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
