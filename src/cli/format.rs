//! Human-readable and JSON output formatting for CLI responses.

use std::io::Write;

use anyhow::Result;
use serde::Serialize;

use crate::calibre::FacetCount;
use crate::routes::api::{
    AnnotatedBookSummary, AnnotatedInfo, BookDetailResponse, BookListResponse,
    ConversionStatusJson, StatusResponse,
};
use crate::state::{Bookmark, Note, ReadingProgress};

pub fn print_json<W: Write, T: Serialize>(w: &mut W, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    writeln!(w, "{text}")?;
    Ok(())
}

pub fn print_status<W: Write>(w: &mut W, s: &StatusResponse, json: bool) -> Result<()> {
    if json {
        return print_json(w, s);
    }
    writeln!(w, "Librarian v{} ({})", s.version, s.status)?;
    writeln!(
        w,
        "Calibre readable: {} | Catalog loaded: {}",
        s.calibre_readable, s.catalog_loaded_at
    )?;
    writeln!(
        w,
        "Books: {} total ({} local) | Reading: {} | Favorites: {}",
        s.books_total, s.local_books_total, s.in_progress_count, s.favorites_count
    )?;
    if !s.formats.is_empty() {
        let fmts: Vec<String> = s
            .formats
            .iter()
            .map(|(k, v)| format!("{k}:{v}"))
            .collect();
        writeln!(w, "Formats: {}", fmts.join(", "))?;
    }
    writeln!(
        w,
        "PDF cache: {} files ({}) | Active conversions: {}/{} | PDF.js: {}",
        s.cached_pdfs,
        s.cache_human,
        s.active_conversions,
        s.max_concurrent_conversions,
        if s.pdfjs_available { "ok" } else { "missing" }
    )?;
    Ok(())
}

pub fn print_book_list<W: Write>(w: &mut W, list: &BookListResponse, json: bool) -> Result<()> {
    if json {
        return print_json(w, list);
    }
    if list.books.is_empty() {
        writeln!(w, "No books found.")?;
        return Ok(());
    }
    writeln!(
        w,
        "{:>8}  {:<6}  {:<3}  {:<42}  AUTHORS",
        "ID", "FMT", "FLG", "TITLE"
    )?;
    for b in &list.books {
        let mut flags = String::new();
        if b.is_favorite {
            flags.push('*');
        }
        if b.has_annotations {
            flags.push('A');
        }
        if b.source_origin == "local" {
            flags.push('L');
        }
        if let Some(p) = &b.progress {
            if p.is_finished {
                flags.push('D');
            } else {
                flags.push('R');
            }
        }
        let title = truncate(&b.title, 42);
        let authors = if b.authors.is_empty() {
            "Unknown Author".to_string()
        } else {
            truncate(&b.authors.join(" & "), 36)
        };
        writeln!(
            w,
            "{:>8}  {:<6}  {:<3}  {:<42}  {}",
            b.id, b.primary_format, flags, title, authors
        )?;
    }
    writeln!(
        w,
        "\nShowing {} of {} book(s) (page {}/{})  [Flags: *=fav A=annotated L=local R=reading D=done]",
        list.books.len(),
        list.total,
        list.page,
        list.total_pages
    )?;
    Ok(())
}

pub fn print_book_detail<W: Write>(w: &mut W, b: &BookDetailResponse, json: bool) -> Result<()> {
    if json {
        return print_json(w, b);
    }
    let fav = if b.is_favorite { " ★" } else { "" };
    writeln!(w, "#{}  {}{fav}", b.id, b.title)?;
    writeln!(
        w,
        "Authors:    {}",
        if b.authors.is_empty() {
            "Unknown Author".to_string()
        } else {
            b.authors.join(" & ")
        }
    )?;
    writeln!(
        w,
        "Origin:     {}{}",
        b.source_origin,
        if b.metadata_overridden {
            " (metadata edited in Librarian)"
        } else {
            ""
        }
    )?;
    if let Some(s) = &b.series {
        writeln!(w, "Series:     {} #{}", s, b.series_index)?;
    }
    if !b.tags.is_empty() {
        writeln!(w, "Tags:       {}", b.tags.join(", "))?;
    }
    if let Some(rating) = b.rating {
        writeln!(w, "Rating:     {rating}/5")?;
    }
    if let Some(pub_name) = &b.publisher {
        writeln!(w, "Publisher:  {pub_name}")?;
    }
    if !b.pub_year.is_empty() {
        writeln!(w, "Year:       {}", b.pub_year)?;
    }
    if !b.languages.is_empty() {
        writeln!(w, "Languages:  {}", b.languages.join(", "))?;
    }
    let fmts: Vec<String> = b
        .formats
        .iter()
        .map(|f| format!("{} ({})", f.format, f.size_human()))
        .collect();
    writeln!(w, "Formats:    {}", fmts.join(", "))?;
    if let Some(p) = &b.progress {
        let total = p
            .total_pages
            .map(|t| format!(" / {t} ({}%)", p.percent()))
            .unwrap_or_default();
        let state = if p.is_finished { " [finished]" } else { "" };
        writeln!(
            w,
            "Progress:   page {}{total} (zoom: {}){state}",
            p.current_page, p.zoom
        )?;
    }
    if b.annotations.annotated {
        writeln!(
            w,
            "Annotated:  yes ({}, version {}){}",
            b.annotations.size_human,
            b.annotations.version,
            if b.annotations.original_replaced {
                " [WARNING: original file replaced]"
            } else {
                ""
            }
        )?;
    } else {
        writeln!(w, "Annotated:  no")?;
    }
    writeln!(
        w,
        "Bookmarks:  {} | Notes: {}",
        b.bookmarks.len(),
        b.notes.len()
    )?;
    if !b.description.is_empty() {
        writeln!(w, "\n{}", b.description)?;
    }
    Ok(())
}

pub fn print_facets<W: Write>(
    w: &mut W,
    label: &str,
    items: &[FacetCount],
    json: bool,
) -> Result<()> {
    if json {
        return print_json(w, &items);
    }
    if items.is_empty() {
        writeln!(w, "No {label} found.")?;
        return Ok(());
    }
    for item in items {
        writeln!(w, "{:>5}  {}", item.count, item.name)?;
    }
    writeln!(w, "\n{} {label}", items.len())?;
    Ok(())
}

pub fn print_progress<W: Write>(
    w: &mut W,
    book_id: i64,
    p: Option<&ReadingProgress>,
    json: bool,
) -> Result<()> {
    if json {
        return print_json(w, &p);
    }
    match p {
        Some(p) => {
            let total = p
                .total_pages
                .map(|t| format!(" / {t} ({}%)", p.percent()))
                .unwrap_or_default();
            writeln!(
                w,
                "Book #{}: page {}{total} | zoom={} | finished={} | updated={}",
                p.book_id, p.current_page, p.zoom, p.is_finished, p.updated_at
            )?;
        }
        None => {
            writeln!(w, "Book #{book_id}: no reading progress recorded.")?;
        }
    }
    Ok(())
}

pub fn print_bookmarks<W: Write>(w: &mut W, items: &[Bookmark], json: bool) -> Result<()> {
    if json {
        return print_json(w, &items);
    }
    if items.is_empty() {
        writeln!(w, "No bookmarks.")?;
        return Ok(());
    }
    for bm in items {
        if bm.label.is_empty() {
            writeln!(w, "#{:<5}  p.{:<5}  ({})", bm.id, bm.page, bm.created_at)?;
        } else {
            writeln!(
                w,
                "#{:<5}  p.{:<5}  {}  ({})",
                bm.id, bm.page, bm.label, bm.created_at
            )?;
        }
    }
    Ok(())
}

pub fn print_notes<W: Write>(w: &mut W, items: &[Note], json: bool) -> Result<()> {
    if json {
        return print_json(w, &items);
    }
    if items.is_empty() {
        writeln!(w, "No notes.")?;
        return Ok(());
    }
    for note in items {
        let loc = match note.page {
            Some(p) => format!("p.{p}"),
            None => "whole book".to_string(),
        };
        writeln!(w, "--- Note #{} ({loc}, updated {}) ---", note.id, note.updated_at)?;
        writeln!(w, "{}", note.body)?;
    }
    Ok(())
}

pub fn print_annotations_list<W: Write>(
    w: &mut W,
    items: &[AnnotatedBookSummary],
    json: bool,
) -> Result<()> {
    if json {
        return print_json(w, &items);
    }
    if items.is_empty() {
        writeln!(w, "No annotated books.")?;
        return Ok(());
    }
    writeln!(
        w,
        "{:>8}  {:>9}  {:<8}  TITLE",
        "BOOK_ID", "SIZE", "STATUS"
    )?;
    for item in items {
        let st = if item.original_replaced {
            "replaced"
        } else {
            "ok"
        };
        writeln!(
            w,
            "{:>8}  {:>9}  {:<8}  {} — {}",
            item.book_id,
            item.size_human,
            st,
            truncate(&item.title, 44),
            truncate(&item.authors, 28)
        )?;
    }
    writeln!(w, "\n{} annotated book(s)", items.len())?;
    Ok(())
}

pub fn print_annotation_status<W: Write>(
    w: &mut W,
    book_id: i64,
    info: &AnnotatedInfo,
    json: bool,
) -> Result<()> {
    if json {
        return print_json(w, info);
    }
    if info.annotated {
        writeln!(
            w,
            "Book #{book_id}: annotated ({}, version {}, source={}, original_replaced={})",
            info.size_human, info.version, info.source, info.original_replaced
        )?;
    } else {
        writeln!(w, "Book #{book_id}: no annotations.")?;
    }
    Ok(())
}

pub fn print_conversion<W: Write>(
    w: &mut W,
    st: &ConversionStatusJson,
    saved_to: Option<&str>,
    json: bool,
) -> Result<()> {
    if json {
        return print_json(
            w,
            &serde_json::json!({
                "book_id": st.book_id,
                "status": st.status,
                "source_format": st.source_format,
                "error": st.error,
                "output": saved_to,
            }),
        );
    }
    let fmt = st.source_format.as_deref().unwrap_or("?");
    write!(w, "Book #{} ({fmt}): {}", st.book_id, st.status)?;
    if let Some(path) = saved_to {
        write!(w, " -> {path}")?;
    }
    if let Some(err) = &st.error {
        write!(w, " ({err})")?;
    }
    writeln!(w)?;
    Ok(())
}

fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}
