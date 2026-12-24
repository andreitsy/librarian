use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;

use crate::calibre::{matches_query, Book, BookFormat, BookIdentifier, FacetCount};
use crate::converter::ConversionState;
use crate::metadata;
use crate::routes::AppState;
use crate::state::{Bookmark, Note, ReadingProgress};
use crate::time_util::{format_bytes, format_rfc3339, url_encode};

#[derive(Default, Deserialize)]
pub struct BooksQuery {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub series: String,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub sort: String,
    #[serde(default)]
    pub page: usize,
}

impl BooksQuery {
    pub fn has_filters(&self) -> bool {
        !self.q.trim().is_empty()
            || !self.author.trim().is_empty()
            || !self.tag.trim().is_empty()
            || !self.series.trim().is_empty()
            || !self.format.trim().is_empty()
            || (!self.status.trim().is_empty() && self.status != "all")
    }

    pub fn build_query_string(&self, page_override: Option<usize>) -> String {
        let mut parts = Vec::new();
        if !self.q.trim().is_empty() {
            parts.push(format!("q={}", url_encode(self.q.trim())));
        }
        if !self.author.trim().is_empty() {
            parts.push(format!("author={}", url_encode(self.author.trim())));
        }
        if !self.tag.trim().is_empty() {
            parts.push(format!("tag={}", url_encode(self.tag.trim())));
        }
        if !self.series.trim().is_empty() {
            parts.push(format!("series={}", url_encode(self.series.trim())));
        }
        if !self.format.trim().is_empty() {
            parts.push(format!("format={}", url_encode(self.format.trim())));
        }
        if !self.status.trim().is_empty() && self.status != "all" {
            parts.push(format!("status={}", url_encode(self.status.trim())));
        }
        if !self.sort.trim().is_empty() && self.sort != "added" {
            parts.push(format!("sort={}", url_encode(self.sort.trim())));
        }
        let p = page_override.unwrap_or(self.page);
        if p > 1 {
            parts.push(format!("page={p}"));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("?{}", parts.join("&"))
        }
    }
}

#[derive(Clone)]
pub struct BookCardView {
    pub id: i64,
    pub title: String,
    pub authors: String,
    pub primary_format: String,
    pub readable: bool,
    pub needs_conversion: bool,
    pub is_favorite: bool,
    pub current_page: Option<i64>,
    pub total_pages: Option<i64>,
    pub progress_percent: u8,
    pub is_finished: bool,
    pub series_label: String,
}

#[derive(Clone)]
pub struct FormatPill {
    pub name: String,
    pub count: usize,
    pub active: bool,
}

#[derive(Template)]
#[template(path = "index.html")]
struct HomeTemplate {
    base_path: String,
    active_nav: &'static str,
    calibre_readable: bool,
    total_library_books: usize,
    continue_reading: Vec<BookCardView>,
    format_pills: Vec<FormatPill>,
    q: String,
    author: String,
    tag: String,
    series: String,
    format: String,
    status: String,
    sort: String,
    has_filters: bool,
    grid: BookGridData,
}

#[derive(Clone)]
pub struct BookGridData {
    pub base_path: String,
    pub books: Vec<BookCardView>,
    pub total_matched: usize,
    pub page: usize,
    pub total_pages: usize,
    pub prev_qs: String,
    pub next_qs: String,
}

#[derive(Template)]
#[template(path = "partials/book_grid.html")]
struct BookGridPartialTemplate {
    grid: BookGridData,
}

#[derive(Template)]
#[template(path = "book_detail.html")]
struct BookDetailTemplate {
    base_path: String,
    active_nav: &'static str,
    id: i64,
    book_uuid: String,
    book_uuid_encoded: String,
    title: String,
    authors: Vec<FacetLink>,
    tags: Vec<FacetLink>,
    series: Option<FacetLink>,
    series_index: String,
    publisher: String,
    pub_year: String,
    languages: String,
    rating: usize,
    changed: bool,
    comment_paragraphs: Vec<String>,
    identifiers: Vec<BookIdentifier>,
    formats: Vec<BookFormat>,
    readable: bool,
    preferred_format: String,
    needs_conversion: bool,
    is_favorite: bool,
    progress: Option<ReadingProgress>,
    progress_percent: u8,
    bookmarks: Vec<Bookmark>,
    notes: Vec<Note>,
    annotated: Option<AnnotatedView>,
    backups: Vec<BackupView>,
}

struct AnnotatedView {
    version: String,
    saved_at: String,
    size: String,
    original_changed: bool,
    can_write_back: bool,
    write_back_needs_backup: bool,
}

struct BackupView {
    filename: String,
    saved_at: String,
    size: String,
}

#[derive(Clone)]
pub struct FacetLink {
    pub name: String,
    pub encoded: String,
}

#[derive(Template)]
#[template(path = "browse.html")]
struct BrowseTemplate {
    base_path: String,
    active_nav: &'static str,
    title: &'static str,
    param_name: &'static str,
    items: Vec<BrowseItem>,
}

#[derive(Clone)]
pub struct BrowseItem {
    pub name: String,
    pub encoded: String,
    pub count: usize,
}

#[derive(Template)]
#[template(path = "reader.html")]
struct ReaderTemplate {
    base_path: String,
    book_id: i64,
    book_uuid: String,
    title: String,
    authors: String,
    source_format: String,
    converted: bool,
    is_favorite: bool,
    initial_page: i64,
    initial_zoom: String,
    raw_pdf_url: String,
    pdf_version: String,
    pdf_source: String,
    pdf_size: u64,
    annotated: bool,
    pdfjs_iframe_url: String,
    pdfjs_available: bool,
    download_url: String,
    bookmarks: Vec<Bookmark>,
    notes: Vec<Note>,
}

#[derive(Template)]
#[template(path = "converting.html")]
struct ConvertingTemplate {
    base_path: String,
    active_nav: &'static str,
    book_id: i64,
    title: String,
    authors: String,
    source_format: String,
    download_url: String,
    state_label: String,
    error_message: String,
    is_failed: bool,
    unsupported: bool,
}

#[derive(Template)]
#[template(path = "partials/conversion_status.html")]
struct ConversionStatusTemplate {
    base_path: String,
    book_id: i64,
    source_format: String,
    download_url: String,
    state_label: String,
    error_message: String,
    is_failed: bool,
}

pub fn render_template<T: Template>(tpl: T) -> Response {
    match tpl.render() {
        Ok(html) => (StatusCode::OK, Html(html)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("template render error: {err}"),
        )
            .into_response(),
    }
}

fn make_card(
    book: &Book,
    progress_map: &HashMap<(i64, String), ReadingProgress>,
    favorites: &HashSet<(i64, String)>,
) -> BookCardView {
    let key = (book.id, book.uuid.clone());
    let prog = progress_map.get(&key);
    let preferred = book.preferred_readable_format();
    let readable = preferred.is_some();
    let needs_conversion = preferred.map(|f| f.format != "PDF").unwrap_or(false);
    let series_label = match &book.series {
        Some(s) => {
            if (book.series_index - book.series_index.round()).abs() < 0.01 {
                format!("{s} #{}", book.series_index.round() as i64)
            } else {
                format!("{s} #{:.1}", book.series_index)
            }
        }
        None => String::new(),
    };

    BookCardView {
        id: book.id,
        title: book.title.clone(),
        authors: book.authors_display(),
        primary_format: book.primary_format_label(),
        readable,
        needs_conversion,
        is_favorite: favorites.contains(&key),
        current_page: prog.map(|p| p.current_page),
        total_pages: prog.and_then(|p| p.total_pages),
        progress_percent: prog.map(ReadingProgress::percent).unwrap_or(0),
        is_finished: prog.map(|p| p.is_finished).unwrap_or(false),
        series_label,
    }
}

fn build_grid(
    state: &AppState,
    query: &BooksQuery,
    books: &[Book],
    progress_map: &HashMap<(i64, String), ReadingProgress>,
    favorites: &HashSet<(i64, String)>,
) -> BookGridData {
    let author_filter = query.author.trim().to_lowercase();
    let tag_filter = query.tag.trim().to_lowercase();
    let series_filter = query.series.trim().to_lowercase();
    let format_filter = query.format.trim().to_ascii_uppercase();
    let status_filter = query.status.trim().to_ascii_lowercase();

    let mut matched: Vec<&Book> = books
        .iter()
        .filter(|b| {
            if !matches_query(b, &query.q) {
                return false;
            }
            if !author_filter.is_empty()
                && !b.authors.iter().any(|a| a.to_lowercase() == author_filter)
            {
                return false;
            }
            if !tag_filter.is_empty() && !b.tags.iter().any(|t| t.to_lowercase() == tag_filter) {
                return false;
            }
            if !series_filter.is_empty()
                && b.series
                    .as_ref()
                    .map(|s| s.to_lowercase() != series_filter)
                    .unwrap_or(true)
            {
                return false;
            }
            if !format_filter.is_empty()
                && !b.formats.iter().any(|f| f.format == format_filter)
            {
                return false;
            }
            let key = (b.id, b.uuid.clone());
            match status_filter.as_str() {
                "reading" => progress_map
                    .get(&key)
                    .map(|p| !p.is_finished)
                    .unwrap_or(false),
                "finished" => progress_map
                    .get(&key)
                    .map(|p| p.is_finished)
                    .unwrap_or(false),
                "favorites" => favorites.contains(&key),
                _ => true,
            }
        })
        .collect();

    match query.sort.as_str() {
        "title" => matched.sort_by(|a, b| a.title_sort.to_lowercase().cmp(&b.title_sort.to_lowercase())),
        "author" => matched.sort_by(|a, b| {
            a.author_sort
                .to_lowercase()
                .cmp(&b.author_sort.to_lowercase())
                .then_with(|| a.title_sort.to_lowercase().cmp(&b.title_sort.to_lowercase()))
        }),
        "recent" => matched.sort_by(|a, b| {
            let ua = progress_map
                .get(&(a.id, a.uuid.clone()))
                .map(|p| p.updated_at.as_str());
            let ub = progress_map
                .get(&(b.id, b.uuid.clone()))
                .map(|p| p.updated_at.as_str());
            match (ua, ub) {
                (Some(sa), Some(sb)) => sb.cmp(sa),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => b.id.cmp(&a.id),
            }
        }),
        _ => {
            // Default: newest added in Calibre first (books already sorted by id DESC)
            if !series_filter.is_empty() {
                matched.sort_by(|a, b| {
                    a.series_index
                        .partial_cmp(&b.series_index)
                        .unwrap_or(Ordering::Equal)
                });
            }
        }
    }

    let page_size = state.config.page_size.max(1);
    let total_matched = matched.len();
    let total_pages = total_matched.div_ceil(page_size).max(1);
    let page = query.page.clamp(1, total_pages);
    let start = (page - 1) * page_size;
    let end = (start + page_size).min(total_matched);

    let cards = matched[start..end]
        .iter()
        .map(|b| make_card(b, progress_map, favorites))
        .collect();

    let prev_qs = if page > 1 {
        query.build_query_string(Some(page - 1))
    } else {
        String::new()
    };
    let next_qs = if page < total_pages {
        query.build_query_string(Some(page + 1))
    } else {
        String::new()
    };

    BookGridData {
        base_path: state.config.base_path.clone(),
        books: cards,
        total_matched,
        page,
        total_pages,
        prev_qs,
        next_qs,
    }
}

pub async fn home(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BooksQuery>,
    headers: HeaderMap,
) -> Response {
    render_library(&state, query, headers)
}

pub async fn books_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BooksQuery>,
    headers: HeaderMap,
) -> Response {
    render_library(&state, query, headers)
}

fn render_library(state: &AppState, query: BooksQuery, headers: HeaderMap) -> Response {
    let snap = state.catalog.snapshot();
    let progress_map = state.state.get_all_progress().unwrap_or_default();
    let favorites = state.state.get_favorites().unwrap_or_default();

    let grid = build_grid(state, &query, &snap.books, &progress_map, &favorites);

    // The same address serves the page and, to HTMX, just the grid. When the Back button reaches a
    // page that HTMX no longer has in its own history cache, it asks for the page again.
    let restoring = headers.contains_key("hx-history-restore-request");
    let vary = [(header::VARY, "hx-request, hx-history-restore-request")];
    if headers.contains_key("hx-request") && !restoring {
        return (vary, render_template(BookGridPartialTemplate { grid })).into_response();
    }

    let continue_reading: Vec<BookCardView> = if !query.has_filters() && query.page <= 1 {
        let mut recent: Vec<(&ReadingProgress, &Book)> = progress_map
            .values()
            .filter(|p| !p.is_finished)
            .filter_map(|p| {
                snap.get_book(p.book_id)
                    .filter(|b| b.uuid == p.book_uuid)
                    .map(|b| (p, b))
            })
            .collect();
        recent.sort_by(|a, b| b.0.updated_at.cmp(&a.0.updated_at));
        recent
            .into_iter()
            .take(8)
            .map(|(_, b)| make_card(b, &progress_map, &favorites))
            .collect()
    } else {
        Vec::new()
    };

    let active_fmt = query.format.trim().to_ascii_uppercase();
    let mut format_pills: Vec<FormatPill> = snap
        .formats
        .iter()
        .map(|(name, &count)| FormatPill {
            name: name.clone(),
            count,
            active: *name == active_fmt,
        })
        .collect();
    format_pills.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    let has_filters = query.has_filters();
    let page = render_template(HomeTemplate {
        base_path: state.config.base_path.clone(),
        active_nav: "library",
        calibre_readable: snap.readable,
        total_library_books: snap.books.len(),
        continue_reading,
        format_pills,
        q: query.q,
        author: query.author,
        tag: query.tag,
        series: query.series,
        format: active_fmt,
        status: if query.status.is_empty() {
            "all".to_string()
        } else {
            query.status
        },
        sort: if query.sort.is_empty() {
            "added".to_string()
        } else {
            query.sort
        },
        has_filters,
        grid,
    });
    (vary, page).into_response()
}

pub async fn book_detail(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let (Some(book), Some(original)) = (snap.get_book(book_id), snap.get_original(book_id)) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    let progress = state.state.get_progress(book_id, &book.uuid).ok().flatten();
    let progress_percent = progress.as_ref().map(ReadingProgress::percent).unwrap_or(0);
    let is_favorite = state.state.is_favorite(book_id, &book.uuid).unwrap_or(false);
    let bookmarks = state
        .state
        .list_bookmarks(book_id, &book.uuid)
        .unwrap_or_default();

    let preferred = book.preferred_readable_format();
    let readable = preferred.is_some();
    let preferred_format = preferred.map(|f| f.format.clone()).unwrap_or_default();
    let needs_conversion = preferred.map(|f| f.format != "PDF").unwrap_or(false);

    let series_index = if (book.series_index - book.series_index.round()).abs() < 0.01 {
        format!("{}", book.series_index.round() as i64)
    } else {
        format!("{:.1}", book.series_index)
    };

    let comment_paragraphs: Vec<String> = book
        .comment_text
        .split("\n\n")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    let source = state.annotations.source_of(book);
    let annotated = state.annotations.copy_of(book).map(|copy| {
        let starts_with_lib = if state.config.annotation_write_back {
            crate::routes::annotations::copy_starts_with_library_pdf(&state, book)
        } else {
            None
        };
        AnnotatedView {
            version: copy.version,
            saved_at: format_rfc3339(copy.modified),
            size: format_bytes(copy.size),
            original_changed: source.is_some_and(|source| source != copy.source),
            can_write_back: starts_with_lib.is_some(),
            write_back_needs_backup: starts_with_lib == Some(false),
        }
    });
    let backups = state
        .annotations
        .list_backups(book)
        .into_iter()
        .map(|b| BackupView {
            filename: b.filename,
            saved_at: format_rfc3339(b.modified),
            size: format_bytes(b.size),
        })
        .collect();

    render_template(BookDetailTemplate {
        base_path: state.config.base_path.clone(),
        active_nav: "library",
        id: book.id,
        book_uuid: book.uuid.clone(),
        book_uuid_encoded: url_encode(&book.uuid),
        title: book.title.clone(),
        authors: book
            .authors
            .iter()
            .map(|a| FacetLink {
                name: a.clone(),
                encoded: url_encode(a),
            })
            .collect(),
        tags: book
            .tags
            .iter()
            .map(|t| FacetLink {
                name: t.clone(),
                encoded: url_encode(t),
            })
            .collect(),
        series: book.series.as_ref().map(|s| FacetLink {
            name: s.clone(),
            encoded: url_encode(s),
        }),
        series_index,
        publisher: book.publisher.clone().unwrap_or_default(),
        pub_year: book.pub_year(),
        languages: book.languages.join(", "),
        rating: book.rating.map_or(0, |stars| stars.clamp(0, 5) as usize),
        changed: metadata::FIELDS
            .iter()
            .any(|field| metadata::get(book, field) != metadata::get(original, field)),
        comment_paragraphs,
        identifiers: book.identifiers.clone(),
        formats: book.formats.clone(),
        readable,
        preferred_format,
        needs_conversion,
        is_favorite,
        progress,
        progress_percent,
        bookmarks,
        notes: state.state.list_notes(book_id, &book.uuid).unwrap_or_default(),
        annotated,
        backups,
    })
}

fn render_browse(
    state: &AppState,
    active_nav: &'static str,
    title: &'static str,
    param_name: &'static str,
    facets: &[FacetCount],
) -> Response {
    let items = facets
        .iter()
        .map(|f| BrowseItem {
            name: f.name.clone(),
            encoded: url_encode(&f.name),
            count: f.count,
        })
        .collect();

    render_template(BrowseTemplate {
        base_path: state.config.base_path.clone(),
        active_nav,
        title,
        param_name,
        items,
    })
}

pub async fn browse_authors(State(state): State<Arc<AppState>>) -> Response {
    let snap = state.catalog.snapshot();
    render_browse(&state, "authors", "Authors", "author", &snap.authors)
}

pub async fn browse_tags(State(state): State<Arc<AppState>>) -> Response {
    let snap = state.catalog.snapshot();
    render_browse(&state, "tags", "Tags", "tag", &snap.tags)
}

pub async fn browse_series(State(state): State<Arc<AppState>>) -> Response {
    let snap = state.catalog.snapshot();
    render_browse(&state, "series", "Series", "series", &snap.series)
}

/// The zoom to open a book at: a preset name or a scale factor (`1.25`), as saved by `reader.js`.
fn usable_zoom(saved: &str) -> &str {
    match saved.parse::<f64>() {
        // Outside the range of the viewer's own zoom buttons, so not a real choice. Early versions
        // saved such values by mistake.
        Ok(scale) if !(0.1..=10.0).contains(&scale) => "page-width",
        _ => saved,
    }
}

pub async fn reader(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    let base = &state.config.base_path;
    let Some(preferred) = book.preferred_readable_format() else {
        let fallback_fmt = book
            .formats
            .first()
            .map(|f| f.format.clone())
            .unwrap_or_else(|| "UNKNOWN".to_string());
        return render_template(ConvertingTemplate {
            base_path: base.clone(),
            active_nav: "library",
            book_id: book.id,
            title: book.title.clone(),
            authors: book.authors_display(),
            source_format: fallback_fmt.clone(),
            download_url: format!("{base}/books/{}/download/{fallback_fmt}", book.id),
            state_label: "Direct browser reading is not supported for this format yet.".to_string(),
            error_message: String::new(),
            is_failed: true,
            unsupported: true,
        });
    };

    let download_url = format!("{base}/books/{}/download/{}", book.id, preferred.format);

    if let Some(pdf) = state.readable_pdf(book) {
        let progress = state.state.get_progress(book_id, &book.uuid).ok().flatten();
        let initial_page = progress.as_ref().map(|p| p.current_page).unwrap_or(1).max(1);
        let initial_zoom = progress
            .as_ref()
            .map_or("page-width", |p| usable_zoom(&p.zoom))
            .to_string();
        let is_favorite = state.state.is_favorite(book_id, &book.uuid).unwrap_or(false);
        let bookmarks = state
            .state
            .list_bookmarks(book_id, &book.uuid)
            .unwrap_or_default();

        // Touch reading progress when opening so it appears in Continue Reading immediately
        if progress.is_none() {
            let _ = state
                .state
                .upsert_progress(book.id, &book.uuid, 1, None, Some("page-width"), Some(false));
        }

        let raw_pdf_url = format!("{base}/books/{}/file.pdf", book.id);
        let pdfjs_available = state.config.pdfjs_dir.join("web/viewer.html").is_file();
        let pdfjs_iframe_url = format!(
            "{base}/static/pdfjs/web/viewer.html?file={}",
            url_encode(&format!("{raw_pdf_url}?v={}", pdf.version))
        );

        let page = render_template(ReaderTemplate {
            base_path: base.clone(),
            book_id: book.id,
            book_uuid: book.uuid.clone(),
            title: book.title.clone(),
            authors: book.authors_display(),
            source_format: preferred.format.clone(),
            converted: preferred.format != "PDF",
            is_favorite,
            initial_page,
            initial_zoom,
            raw_pdf_url,
            pdf_version: pdf.version,
            pdf_source: pdf.source,
            pdf_size: pdf.size,
            annotated: pdf.annotated,
            pdfjs_iframe_url,
            pdfjs_available,
            download_url,
            bookmarks,
            notes: state.state.list_notes(book_id, &book.uuid).unwrap_or_default(),
        });
        // The page names the version of the PDF. The Back button must not bring back an old one, which
        // would be without the annotations made since.
        return ([(header::CACHE_CONTROL, "no-store")], page).into_response();
    }

    // Trigger on-demand non-PDF -> PDF conversion
    let conv_state = state.converter.ensure_started(book);
    let (state_label, error_message, is_failed) = match conv_state {
        Some(ConversionState::Queued { .. }) => ("Queued for conversion to PDF…".to_string(), String::new(), false),
        Some(ConversionState::Converting { .. }) => ("Converting to PDF and caching on disk…".to_string(), String::new(), false),
        Some(ConversionState::Failed { error, .. }) => ("Conversion failed".to_string(), error, true),
        Some(ConversionState::Ready) => ("Ready! Opening reader…".to_string(), String::new(), false),
        None => ("Source file could not be located on disk.".to_string(), String::new(), true),
    };

    render_template(ConvertingTemplate {
        base_path: base.clone(),
        active_nav: "library",
        book_id: book.id,
        title: book.title.clone(),
        authors: book.authors_display(),
        source_format: preferred.format.clone(),
        download_url,
        state_label,
        error_message,
        is_failed,
        unsupported: false,
    })
}

pub async fn conversion_status(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    let base = &state.config.base_path;
    let preferred = book
        .preferred_readable_format()
        .map(|f| f.format.clone())
        .unwrap_or_default();
    let download_url = format!("{base}/books/{}/download/{preferred}", book.id);

    let current = state
        .converter
        .status(book)
        .or_else(|| state.converter.ensure_started(book));

    match current {
        Some(ConversionState::Ready) => {
            // Reload instead of redirecting, which would drop the `#page=N` of a bookmark link.
            (
                [("HX-Refresh", "true")],
                Html("<p>Ready! Loading PDF viewer…</p>"),
            )
                .into_response()
        }
        Some(ConversionState::Queued { source_format }) => render_template(ConversionStatusTemplate {
            base_path: base.clone(),
            book_id,
            source_format,
            download_url,
            state_label: "Queued for PDF conversion…".to_string(),
            error_message: String::new(),
            is_failed: false,
        }),
        Some(ConversionState::Converting { source_format }) => render_template(ConversionStatusTemplate {
            base_path: base.clone(),
            book_id,
            source_format,
            download_url,
            state_label: "Converting to PDF (cached for instant future opens)…".to_string(),
            error_message: String::new(),
            is_failed: false,
        }),
        Some(ConversionState::Failed {
            source_format,
            error,
        }) => render_template(ConversionStatusTemplate {
            base_path: base.clone(),
            book_id,
            source_format,
            download_url,
            state_label: "PDF conversion failed".to_string(),
            error_message: error,
            is_failed: true,
        }),
        None => render_template(ConversionStatusTemplate {
            base_path: base.clone(),
            book_id,
            source_format: preferred,
            download_url,
            state_label: "Book file not found on disk".to_string(),
            error_message: String::new(),
            is_failed: true,
        }),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;

    use crate::test_support::TestApp;

    #[tokio::test]
    async fn reader_reopens_at_the_saved_zoom() {
        let app = TestApp::new(&[]);
        for (saved, reopened) in [
            ("1.25", "1.25"),
            ("page-fit", "page-fit"),
            // Left behind by early versions.
            ("0.01", "page-width"),
        ] {
            let progress = format!(r#"{{"current_page": 3, "total_pages": 9, "zoom": "{saved}"}}"#);
            app.send_json("PUT", "/api/books/1/progress", &progress)
                .await;
            let page = app.get("/read/1").await.text();
            assert!(
                page.contains(&format!("data-initial-zoom=\"{reopened}\"")),
                "saved zoom {saved} should open as {reopened}"
            );
            // PDF.js misplaces cropped pages if it gets the zoom in its URL.
            assert!(!page.contains("#zoom"));
        }
    }

    #[tokio::test]
    async fn back_button_gets_a_whole_page() {
        let app = TestApp::new(&[]);
        let grid = app.htmx("GET", "/books?page=1").await;
        assert!(!grid.text().contains("<header"));
        // Without this, the browser may show a cached grid as if it were the page.
        let mut vary = grid.headers.get_all("vary").iter();
        assert!(vary.any(|v| v == "hx-request, hx-history-restore-request"));

        // HTMX sends this when the page is no longer in its own history cache.
        let restore = Request::get("/books?page=1")
            .header("hx-request", "true")
            .header("hx-history-restore-request", "true");
        let page = app.send(restore.body(Body::empty()).unwrap()).await;
        assert!(page.text().contains("<header"));
    }

    #[tokio::test]
    async fn author_names_keep_their_commas() {
        let app = TestApp::new(&[]);
        let home = app.get("/").await.text();
        assert!(home.contains("Doe, Jane &amp; John Smith"));
        assert!(app.get("/authors").await.text().contains(">Doe, Jane<"));
        let by_author = app.get("/books?author=Doe%2C%20Jane").await.text();
        assert!(by_author.contains("Quantum Notes"));
        assert!(!by_author.contains("Old Preprint"));
    }

    #[tokio::test]
    async fn page_reloads_itself_once_the_book_is_converted() {
        let app = TestApp::new(&[]);
        assert!(app.get("/read/2").await.text().contains("PS → PDF"));

        // A redirect to /read/2 would drop the #page=N of the bookmark that was opened.
        app.wait_until_converted(2).await;
        let reader = app.get("/read/2").await.text();
        assert!(reader.contains("data-src=\"/static/pdfjs/web/viewer.html?file="));
    }
}
