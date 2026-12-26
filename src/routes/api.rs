//! Shared JSON REST API endpoints for scripts, external integrations, and remote CLI mode.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use http_body_util::{BodyExt, Limited};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::calibre::{
    filter_and_sort_books, Book, BookFormat, BookIdentifier, FacetCount, SearchFilter,
};
use crate::converter::ConversionState;
use crate::local_books::{self, NewLocalBook};
use crate::metadata;
use crate::routes::pages::render_template;
use crate::routes::AppState;
use crate::state::{Bookmark, DeleteNoteResult, Note, ReadingProgress};
use crate::temp_files::TempPath;
use crate::time_util::format_bytes;

const MAX_BOOK_UPLOAD_BYTES: usize = 1 << 30; // 1 GiB
const MAX_COVER_UPLOAD_BYTES: usize = 32 << 20; // 32 MiB

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusResponse {
    pub status: String,
    pub version: String,
    pub calibre_readable: bool,
    pub catalog_loaded_at: String,
    pub books_total: usize,
    pub local_books_total: usize,
    pub formats: BTreeMap<String, usize>,
    pub in_progress_count: usize,
    pub favorites_count: usize,
    pub cached_pdfs: usize,
    pub cache_bytes: u64,
    pub cache_human: String,
    pub active_conversions: usize,
    pub max_concurrent_conversions: usize,
    pub pdfjs_available: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookSummary {
    pub id: i64,
    pub uuid: String,
    pub title: String,
    pub authors: Vec<String>,
    pub tags: Vec<String>,
    pub series: Option<String>,
    pub series_index: f64,
    pub rating: Option<i64>,
    pub pub_year: String,
    pub formats: Vec<String>,
    pub primary_format: String,
    pub readable: bool,
    pub needs_conversion: bool,
    pub source_origin: String,
    pub is_favorite: bool,
    pub has_annotations: bool,
    pub progress: Option<ReadingProgress>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookListResponse {
    pub total: usize,
    pub page: usize,
    pub limit: usize,
    pub total_pages: usize,
    pub books: Vec<BookSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnnotatedInfo {
    pub annotated: bool,
    pub version: String,
    pub size: u64,
    pub size_human: String,
    pub source: String,
    pub original_replaced: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnnotatedBookSummary {
    pub book_id: i64,
    pub title: String,
    pub authors: String,
    pub version: String,
    pub size: u64,
    pub size_human: String,
    pub source: String,
    pub original_replaced: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookDetailResponse {
    pub id: i64,
    pub uuid: String,
    pub title: String,
    pub authors: Vec<String>,
    pub tags: Vec<String>,
    pub series: Option<String>,
    pub series_index: f64,
    pub publisher: Option<String>,
    pub languages: Vec<String>,
    pub rating: Option<i64>,
    pub pubdate: String,
    pub pub_year: String,
    pub description: String,
    pub identifiers: Vec<BookIdentifier>,
    pub formats: Vec<BookFormat>,
    pub preferred_format: Option<String>,
    pub readable: bool,
    pub needs_conversion: bool,
    pub has_cover: bool,
    pub source_origin: String,
    pub metadata_overridden: bool,
    pub is_favorite: bool,
    pub progress: Option<ReadingProgress>,
    pub bookmarks: Vec<Bookmark>,
    pub notes: Vec<Note>,
    pub annotations: AnnotatedInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetadataResponse {
    pub book_id: i64,
    pub overridden: bool,
    pub fields: BTreeMap<String, String>,
    pub calibre_fields: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConversionStatusJson {
    pub book_id: i64,
    pub status: String,
    pub source_format: Option<String>,
    pub error: Option<String>,
}

#[derive(Deserialize)]
pub struct ProgressUpdate {
    pub current_page: i64,
    pub total_pages: Option<i64>,
    pub zoom: Option<String>,
    pub is_finished: Option<bool>,
    #[serde(default)]
    pub book_uuid: Option<String>,
}

#[derive(Deserialize)]
pub struct BookmarkCreate {
    pub page: i64,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub book_uuid: Option<String>,
}

#[derive(Deserialize)]
pub struct FavoriteSet {
    pub favorite: bool,
}

#[derive(Deserialize)]
pub struct NoteCreatePayload {
    pub body: String,
    pub page: Option<i64>,
}

#[derive(Deserialize)]
pub struct NoteUpdatePayload {
    pub body: String,
    pub page: Option<i64>,
    /// The `version` of the note that is being changed. Without it, the present one is replaced.
    pub version: Option<i64>,
}

#[derive(Default, Deserialize)]
pub struct BooksApiQuery {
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
    #[serde(default)]
    pub limit: usize,
}

#[derive(Default, Deserialize)]
pub struct FacetApiQuery {
    #[serde(default)]
    pub q: String,
}

#[derive(Default, Deserialize)]
pub struct AddBookQuery {
    pub title: Option<String>,
    pub authors: Option<String>,
    pub tags: Option<String>,
    pub series: Option<String>,
    pub series_index: Option<f64>,
    pub publisher: Option<String>,
    pub pubdate: Option<String>,
    pub languages: Option<String>,
    pub rating: Option<i64>,
    pub description: Option<String>,
    pub format: Option<String>,
    pub filename: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct AddFormatQuery {
    pub format: Option<String>,
    pub filename: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct ConvertQuery {
    #[serde(default)]
    pub force: bool,
}

pub async fn healthz() -> &'static str {
    "ok\n"
}

pub fn build_status(state: &AppState) -> StatusResponse {
    let snap = state.catalog.snapshot();
    let (in_progress_count, favorites_count, cache_stats) =
        state.state.stats(&snap).unwrap_or_default();
    let pdfjs_available = state.config.pdfjs_dir.join("web/viewer.html").is_file();
    let active_conversions = state.converter.active_count();
    let local_books_total = snap.books.iter().filter(|b| b.is_local()).count();

    StatusResponse {
        status: if snap.readable {
            "running".to_string()
        } else {
            "degraded".to_string()
        },
        version: env!("CARGO_PKG_VERSION").to_string(),
        calibre_readable: snap.readable,
        catalog_loaded_at: snap.loaded_at.clone(),
        books_total: snap.books.len(),
        local_books_total,
        formats: snap.formats.clone(),
        in_progress_count,
        favorites_count,
        cached_pdfs: cache_stats.cached_pdfs,
        cache_bytes: cache_stats.cache_bytes,
        cache_human: format_bytes(cache_stats.cache_bytes),
        active_conversions,
        max_concurrent_conversions: state.config.max_concurrent_conversions,
        pdfjs_available,
    }
}

pub async fn api_status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    Json(build_status(&state))
}

pub fn build_book_summary(
    state: &AppState,
    book: &Book,
    progress_map: &HashMap<(i64, String), ReadingProgress>,
    favorites: &HashSet<(i64, String)>,
) -> BookSummary {
    let preferred = book.preferred_readable_format();
    let readable = preferred.is_some();
    let needs_conversion = preferred.is_some_and(|f| f.format != "PDF");
    let has_annotations = state.annotations.copy_of(book).is_some();
    let key = (book.id, book.uuid.clone());
    BookSummary {
        id: book.id,
        uuid: book.uuid.clone(),
        title: book.title.clone(),
        authors: book.authors.clone(),
        tags: book.tags.clone(),
        series: book.series.clone(),
        series_index: book.series_index,
        rating: book.rating,
        pub_year: book.pub_year(),
        formats: book.formats.iter().map(|f| f.format.clone()).collect(),
        primary_format: book.primary_format_label(),
        readable,
        needs_conversion,
        source_origin: if book.is_local() {
            "local".to_string()
        } else {
            "calibre".to_string()
        },
        is_favorite: favorites.contains(&key),
        has_annotations,
        progress: progress_map.get(&key).cloned(),
    }
}

pub fn build_annotated_info(state: &AppState, book: &Book) -> AnnotatedInfo {
    match state.annotations.copy_of(book) {
        Some(copy) => {
            let current_source = state.annotations.source_of(book);
            let original_replaced = current_source.as_deref().is_some_and(|s| s != copy.source);
            AnnotatedInfo {
                annotated: true,
                version: copy.version,
                size: copy.size,
                size_human: format_bytes(copy.size),
                source: copy.source,
                original_replaced,
            }
        }
        None => AnnotatedInfo {
            annotated: false,
            version: String::new(),
            size: 0,
            size_human: format_bytes(0),
            source: state.annotations.source_of(book).unwrap_or_default(),
            original_replaced: false,
        },
    }
}

pub fn build_book_detail(state: &AppState, book_id: i64) -> Option<BookDetailResponse> {
    let snap = state.catalog.snapshot();
    let book = snap.get_book(book_id)?;
    let original = snap.get_original(book_id)?;
    let metadata_overridden = metadata::FIELDS
        .into_iter()
        .any(|f| metadata::get(book, f) != metadata::get(original, f));

    let preferred = book.preferred_readable_format();
    let readable = preferred.is_some();
    let needs_conversion = preferred.is_some_and(|f| f.format != "PDF");

    Some(BookDetailResponse {
        id: book.id,
        uuid: book.uuid.clone(),
        title: book.title.clone(),
        authors: book.authors.clone(),
        tags: book.tags.clone(),
        series: book.series.clone(),
        series_index: book.series_index,
        publisher: book.publisher.clone(),
        languages: book.languages.clone(),
        rating: book.rating,
        pubdate: book.pubdate.clone(),
        pub_year: book.pub_year(),
        description: book.comment_text.clone(),
        identifiers: book.identifiers.clone(),
        formats: book.formats.clone(),
        preferred_format: preferred.map(|f| f.format.clone()),
        readable,
        needs_conversion,
        has_cover: book.has_cover,
        source_origin: if book.is_local() {
            "local".to_string()
        } else {
            "calibre".to_string()
        },
        metadata_overridden,
        is_favorite: state.state.is_favorite(book.id, &book.uuid).unwrap_or(false),
        progress: state.state.get_progress(book.id, &book.uuid).ok().flatten(),
        bookmarks: state.state.list_bookmarks(book.id, &book.uuid).unwrap_or_default(),
        notes: state.state.list_notes(book.id, &book.uuid).unwrap_or_default(),
        annotations: build_annotated_info(state, book),
    })
}

pub fn build_book_list(state: &AppState, query: &BooksApiQuery) -> BookListResponse {
    let snap = state.catalog.snapshot();
    let progress_map = state.state.get_all_progress().unwrap_or_default();
    let favorites = state.state.get_favorites().unwrap_or_default();
    let annotated_ids: HashSet<i64> = if query.status.eq_ignore_ascii_case("annotated") {
        snap.books
            .iter()
            .filter(|b| state.annotations.copy_of(b).is_some())
            .map(|b| b.id)
            .collect()
    } else {
        HashSet::new()
    };

    let filter = SearchFilter {
        q: query.q.clone(),
        author: query.author.clone(),
        tag: query.tag.clone(),
        series: query.series.clone(),
        format: query.format.clone(),
        status: query.status.clone(),
        sort: query.sort.clone(),
    };
    let matched = filter_and_sort_books(
        &snap.books,
        &filter,
        &progress_map,
        &favorites,
        Some(&annotated_ids),
    );

    let limit = if query.limit == 0 {
        state.config.page_size.max(1)
    } else {
        query.limit.min(500)
    };
    let total = matched.len();
    let total_pages = total.div_ceil(limit).max(1);
    let page = query.page.clamp(1, total_pages);
    let start = (page - 1) * limit;
    let end = (start + limit).min(total);

    let books = matched[start..end]
        .iter()
        .map(|b| build_book_summary(state, b, &progress_map, &favorites))
        .collect();

    BookListResponse {
        total,
        page,
        limit,
        total_pages,
        books,
    }
}

pub fn build_annotated_list(state: &AppState) -> Vec<AnnotatedBookSummary> {
    let snap = state.catalog.snapshot();
    let mut list = Vec::new();
    for book in &snap.books {
        let info = build_annotated_info(state, book);
        if info.annotated {
            list.push(AnnotatedBookSummary {
                book_id: book.id,
                title: book.title.clone(),
                authors: book.authors_display(),
                version: info.version,
                size: info.size,
                size_human: info.size_human,
                source: info.source,
                original_replaced: info.original_replaced,
            });
        }
    }
    list.sort_by_key(|item| item.book_id);
    list
}

pub async fn list_books_api(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BooksApiQuery>,
) -> Json<BookListResponse> {
    Json(build_book_list(&state, &query))
}

pub async fn get_book_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    match build_book_detail(&state, book_id) {
        Some(detail) => Json(detail).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response(),
    }
}

pub async fn add_book_api(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AddBookQuery>,
    body: Body,
) -> Response {
    let root = local_books::books_root(&state.config.data_dir);
    if let Err(err) = std::fs::create_dir_all(&root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let staged = match stream_body_to_temp(&root, body, MAX_BOOK_UPLOAD_BYTES).await {
        Ok(tmp) => tmp,
        Err((status, msg)) => {
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
    };

    let meta = NewLocalBook {
        title: query.title,
        authors: query.authors,
        tags: query.tags,
        series: query.series,
        series_index: query.series_index,
        publisher: query.publisher,
        pubdate: query.pubdate,
        languages: query.languages,
        rating: query.rating,
        description: query.description,
        format: query.format,
        filename: query.filename,
    };

    match local_books::add_book_from_staged(
        &state.config.data_dir,
        &state.catalog,
        &state.state,
        staged,
        &meta,
        None,
    ) {
        Ok(book) => match build_book_detail(&state, book.id) {
            Some(detail) => (StatusCode::CREATED, Json(detail)).into_response(),
            None => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "added book disappeared from catalog" })),
            )
                .into_response(),
        },
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{err:#}") })),
        )
            .into_response(),
    }
}

pub async fn add_book_format_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<AddFormatQuery>,
    body: Body,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    if !book.is_local() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "Calibre books are read-only" })),
        )
            .into_response();
    }

    let root = local_books::books_root(&state.config.data_dir);
    if let Err(err) = std::fs::create_dir_all(&root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let staged = match stream_body_to_temp(&root, body, MAX_BOOK_UPLOAD_BYTES).await {
        Ok(tmp) => tmp,
        Err((status, msg)) => {
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
    };

    match local_books::add_format_to_local_book(
        &state.config.data_dir,
        &state.catalog,
        &state.state,
        book_id,
        staged,
        query.format.as_deref(),
        query.filename.as_deref(),
    ) {
        Ok(_) => match build_book_detail(&state, book_id) {
            Some(detail) => (StatusCode::OK, Json(detail)).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{err:#}") })),
        )
            .into_response(),
    }
}

pub async fn set_book_cover_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    body: Body,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    if !book.is_local() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "Calibre books are read-only" })),
        )
            .into_response();
    }

    let root = local_books::books_root(&state.config.data_dir);
    if let Err(err) = std::fs::create_dir_all(&root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let staged = match stream_body_to_temp(&root, body, MAX_COVER_UPLOAD_BYTES).await {
        Ok(tmp) => tmp,
        Err((status, msg)) => {
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
    };

    match local_books::set_local_book_cover(
        &state.config.data_dir,
        &state.catalog,
        &state.state,
        book_id,
        staged,
    ) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{err:#}") })),
        )
            .into_response(),
    }
}

pub async fn delete_book_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    if !book.is_local() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "book belongs to read-only Calibre library and cannot be removed" })),
        )
            .into_response();
    }

    match local_books::remove_local_book(
        &state.config.data_dir,
        &state.config.pdf_cache_dir,
        &state.catalog,
        &state.state,
        &state.annotations,
        book_id,
    ) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("{err:#}") })),
        )
            .into_response(),
    }
}

async fn stream_body_to_temp(
    dir: &std::path::Path,
    body: Body,
    max_bytes: usize,
) -> Result<TempPath, (StatusCode, String)> {
    let temp = TempPath::new_in(dir)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let std_file = std::fs::File::create_new(&*temp)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut file = tokio::fs::File::from_std(std_file);
    let mut body = Limited::new(body, max_bytes);
    let mut written = 0u64;

    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "upload interrupted or exceeded size limit".to_string(),
            )
        })?;
        if let Ok(data) = frame.into_data() {
            written += data.len() as u64;
            file.write_all(&data)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
    }
    if written == 0 {
        return Err((StatusCode::BAD_REQUEST, "empty upload body".to_string()));
    }
    file.flush()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    file.sync_all()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(temp)
}

fn filter_facets(items: &[FacetCount], query: &str) -> Vec<FacetCount> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return items.to_vec();
    }
    items
        .iter()
        .filter(|f| f.name.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

pub async fn list_authors_api(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FacetApiQuery>,
) -> Json<Vec<FacetCount>> {
    Json(filter_facets(&state.catalog.snapshot().authors, &query.q))
}

pub async fn list_tags_api(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FacetApiQuery>,
) -> Json<Vec<FacetCount>> {
    Json(filter_facets(&state.catalog.snapshot().tags, &query.q))
}

pub async fn list_series_api(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FacetApiQuery>,
) -> Json<Vec<FacetCount>> {
    Json(filter_facets(&state.catalog.snapshot().series, &query.q))
}

pub async fn get_metadata_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let (Some(book), Some(original)) = (snap.get_book(book_id), snap.get_original(book_id)) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    let mut fields = BTreeMap::new();
    let mut calibre_fields = BTreeMap::new();
    for name in metadata::FIELDS {
        fields.insert(name.to_string(), metadata::get(book, name));
        calibre_fields.insert(name.to_string(), metadata::get(original, name));
    }
    let overridden = fields != calibre_fields;
    Json(MetadataResponse {
        book_id,
        overridden,
        fields,
        calibre_fields,
    })
    .into_response()
}

pub fn apply_metadata_edits(
    state: &AppState,
    book_id: i64,
    edits: &HashMap<String, Option<String>>,
) -> Result<BookDetailResponse, (StatusCode, String)> {
    let snap = state.catalog.snapshot();
    let Some(original) = snap.get_original(book_id) else {
        return Err((StatusCode::NOT_FOUND, "book not found".to_string()));
    };

    let mut changes: Vec<(&'static str, Option<String>)> = Vec::new();
    for (raw_field, raw_val) in edits {
        let Some(&field) = metadata::FIELDS.iter().find(|&&f| f == raw_field) else {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("unknown metadata field {raw_field:?}"),
            ));
        };
        match raw_val {
            None => changes.push((field, None)),
            Some(val) => {
                let typed = metadata::tidy(field, val);
                let emptied = typed.is_empty() && matches!(field, "title" | "series_index");
                if emptied || typed == metadata::get(original, field) {
                    changes.push((field, None));
                } else {
                    if let Err(err) = metadata::set(&mut original.clone(), field, &typed) {
                        return Err((StatusCode::BAD_REQUEST, format!("{err:#}")));
                    }
                    changes.push((field, Some(typed)));
                }
            }
        }
    }

    state
        .state
        .set_overrides(book_id, &original.uuid, &changes)
        .and_then(|()| state.catalog.update_overrides())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    build_book_detail(state, book_id)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "book not found".to_string()))
}

pub async fn put_metadata_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(edits): Json<HashMap<String, Option<String>>>,
) -> Response {
    match apply_metadata_edits(&state, book_id, &edits) {
        Ok(detail) => Json(detail).into_response(),
        Err((status, msg)) => (status, Json(serde_json::json!({ "error": msg }))).into_response(),
    }
}

pub async fn delete_metadata_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    match state
        .state
        .delete_overrides(book_id, &book.uuid)
        .and_then(|()| state.catalog.update_overrides())
    {
        Ok(()) => match build_book_detail(&state, book_id) {
            Some(detail) => Json(detail).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

fn conversion_state_json(
    book_id: i64,
    preferred: Option<String>,
    st: Option<ConversionState>,
) -> ConversionStatusJson {
    match st {
        Some(ConversionState::Ready) => ConversionStatusJson {
            book_id,
            status: "ready".into(),
            source_format: preferred,
            error: None,
        },
        Some(ConversionState::Queued { source_format }) => ConversionStatusJson {
            book_id,
            status: "queued".into(),
            source_format: Some(source_format),
            error: None,
        },
        Some(ConversionState::Converting { source_format }) => ConversionStatusJson {
            book_id,
            status: "converting".into(),
            source_format: Some(source_format),
            error: None,
        },
        Some(ConversionState::Failed {
            source_format,
            error,
        }) => ConversionStatusJson {
            book_id,
            status: "failed".into(),
            source_format: Some(source_format),
            error: Some(error),
        },
        None => ConversionStatusJson {
            book_id,
            status: "not_started".into(),
            source_format: preferred,
            error: None,
        },
    }
}

pub async fn start_convert_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<ConvertQuery>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    let Some(preferred) = book.preferred_readable_format().map(|f| f.format.clone()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "book has no convertible format" })),
        )
            .into_response();
    };

    if query.force && preferred != "PDF" {
        if let Ok(Some(old_file)) = state.state.delete_pdf_cache(book_id) {
            let _ = std::fs::remove_file(state.config.pdf_cache_dir.join(old_file));
        }
    }

    let st = state.converter.ensure_started(book);
    Json(conversion_state_json(book_id, Some(preferred), st)).into_response()
}

pub async fn get_convert_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    let preferred = book.preferred_readable_format().map(|f| f.format.clone());
    let st = state.converter.status(book);
    Json(conversion_state_json(book_id, preferred, st)).into_response()
}

pub async fn list_notes_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    match state.state.list_notes(book_id, &book.uuid) {
        Ok(notes) => Json(notes).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn add_note_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<NoteCreatePayload>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    let body = payload.body.replace("\r\n", "\n");
    let body = body.trim_start_matches('\n').trim_end();
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "note body is empty" })),
        )
            .into_response();
    }
    if let Some(page) = payload.page {
        if page < 1 {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "page must be >= 1" })),
            )
                .into_response();
        }
    }
    match state.state.add_note(book_id, &book.uuid, payload.page, body.to_owned()) {
        Ok(note) => (StatusCode::CREATED, Json(note)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn update_note_api(
    State(state): State<Arc<AppState>>,
    Path((book_id, note_id)): Path<(i64, i64)>,
    Json(payload): Json<NoteUpdatePayload>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    let body = payload.body.replace("\r\n", "\n");
    let body = body.trim_start_matches('\n').trim_end();
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "note body is empty" })),
        )
            .into_response();
    }
    if let Some(page) = payload.page {
        if page < 1 {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "page must be >= 1" })),
            )
                .into_response();
        }
    }
    let seen = match payload.version {
        Some(version) => version.to_string(),
        None => match state.state.get_note(book_id, &book.uuid, note_id) {
            Ok(Some(existing)) => existing.seen(),
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({ "error": "note not found" })),
                )
                    .into_response();
            }
            Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        },
    };
    match state
        .state
        .update_note(book_id, &book.uuid, note_id, &seen, payload.page, body.to_owned())
    {
        Ok(Some(note)) => Json(note).into_response(),
        Ok(None) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": "note was modified or deleted concurrently" })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn delete_note_api(
    State(state): State<Arc<AppState>>,
    Path((book_id, note_id)): Path<(i64, i64)>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    let deleted = state
        .state
        .get_note(book_id, &book.uuid, note_id)
        .and_then(|note| match note {
            Some(note) => state
                .state
                .delete_note(book_id, &book.uuid, note_id, &note.seen()),
            None => Ok(DeleteNoteResult::NotFound),
        });
    match deleted {
        Ok(DeleteNoteResult::Deleted) => StatusCode::NO_CONTENT.into_response(),
        Ok(DeleteNoteResult::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Ok(DeleteNoteResult::Conflict) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": "note was modified concurrently" })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn list_annotations_api(
    State(state): State<Arc<AppState>>,
) -> Json<Vec<AnnotatedBookSummary>> {
    Json(build_annotated_list(&state))
}

pub async fn get_progress(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    match state.state.get_progress(book_id, &book.uuid) {
        Ok(Some(progress)) => Json(progress).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "no progress"})),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn put_progress(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<ProgressUpdate>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    if payload.book_uuid.as_deref().is_some_and(|u| u != book.uuid) {
        return (StatusCode::CONFLICT, "Book UUID mismatch").into_response();
    }

    match state.state.upsert_progress(
        book_id,
        &book.uuid,
        payload.current_page,
        payload.total_pages,
        payload.zoom.as_deref(),
        payload.is_finished,
    ) {
        Ok(progress) => Json(progress).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// Make a book look as if it had never been opened. Its bookmarks, notes and annotations stay.
pub async fn delete_progress(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    match state.state.delete_progress(book_id, &book.uuid) {
        // Several parts of the book's page show the progress, so have it reloaded.
        Ok(()) => (StatusCode::NO_CONTENT, [("HX-Refresh", "true")]).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Template)]
#[template(
    source = r#"{% import "macros.html" as ui %}{% call ui::finished_control(base_path, id, is_finished) %}"#,
    ext = "html"
)]
struct FinishedControl<'a> {
    base_path: &'a str,
    id: i64,
    is_finished: bool,
}

pub async fn toggle_finished(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    match state.state.toggle_finished(book_id, &book.uuid) {
        Ok(is_finished) => render_template(FinishedControl {
            base_path: &state.config.base_path,
            id: book_id,
            is_finished,
        }),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn list_bookmarks(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    match state.state.list_bookmarks(book_id, &book.uuid) {
        Ok(items) => Json(items).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn add_bookmark(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<BookmarkCreate>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    if payload.book_uuid.as_deref().is_some_and(|u| u != book.uuid) {
        return (StatusCode::CONFLICT, "Book UUID mismatch").into_response();
    }
    match state
        .state
        .add_bookmark(book_id, &book.uuid, payload.page, &payload.label)
    {
        Ok(bm) => (StatusCode::CREATED, Json(bm)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn delete_bookmark(
    State(state): State<Arc<AppState>>,
    Path(bookmark_id): Path<i64>,
) -> Response {
    match state.state.delete_bookmark(bookmark_id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Default, Deserialize)]
pub struct FavoriteQuery {
    #[serde(default)]
    pub variant: String,
}

#[derive(Template)]
#[template(
    source = r#"{% import "macros.html" as ui %}{% call ui::favorite_button(base_path, id, is_favorite, variant) %}"#,
    ext = "html"
)]
struct FavoriteButton<'a> {
    base_path: &'a str,
    id: i64,
    is_favorite: bool,
    variant: &'a str,
}

pub async fn toggle_favorite(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Query(query): Query<FavoriteQuery>,
    headers: HeaderMap,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let is_favorite = match state.state.toggle_favorite(book_id, &book.uuid) {
        Ok(v) => v,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    if headers.contains_key("hx-request") {
        return render_template(FavoriteButton {
            base_path: &state.config.base_path,
            id: book_id,
            is_favorite,
            variant: &query.variant,
        });
    }

    Json(serde_json::json!({ "book_id": book_id, "favorite": is_favorite })).into_response()
}

pub async fn set_favorite_api(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Json(payload): Json<FavoriteSet>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "book not found" })),
        )
            .into_response();
    };
    match state.state.set_favorite(book_id, &book.uuid, payload.favorite) {
        Ok(is_favorite) => {
            Json(serde_json::json!({ "book_id": book_id, "favorite": is_favorite })).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use rusqlite::Connection;

    use crate::test_support::TestApp;

    #[tokio::test]
    async fn a_finished_book_can_go_back_to_continue_reading() {
        let app = TestApp::new(&[]);
        let last_page = r#"{"current_page": 9, "total_pages": 9}"#;
        app.send_json("PUT", "/api/books/1/progress", last_page)
            .await;
        let shelf = "Continue Reading";
        assert!(!app.get("/").await.text().contains(shelf));
        let book = app.get("/books/1").await.text();
        assert!(book.contains("Mark as unfinished"));

        let button = app.send_json("POST", "/api/books/1/finished", "").await;
        assert!(button.text().contains("Mark as finished"));
        assert!(app.get("/").await.text().contains(shelf));
    }

    #[tokio::test]
    async fn a_book_can_be_marked_as_not_opened() {
        let app = TestApp::new(&[]);
        let unopened = app.get("/books/1").await.text();
        assert!(!unopened.contains("Mark as not opened"));

        for page in [4, 9] {
            let progress = format!(r#"{{"current_page": {page}, "total_pages": 9}}"#);
            app.send_json("PUT", "/api/books/1/progress", &progress)
                .await;
            let book = app.get("/books/1").await.text();
            assert!(book.contains("Mark as not opened"));

            let reset = app.htmx("DELETE", "/api/books/1/progress").await;
            assert_eq!(reset.status, StatusCode::NO_CONTENT);
            assert_eq!(reset.header("HX-Refresh"), Some("true"));
            assert_eq!(app.get("/books/1").await.text(), unopened);
            assert!(!app.get("/").await.text().contains("Continue Reading"));
        }

        let missing = app.htmx("DELETE", "/api/books/999/progress").await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn favorite_button_keeps_its_place_on_each_page() {
        let app = TestApp::new(&[]);
        for (page, class) in [
            ("/", "fav-btn"),
            ("/books/1", "fav-btn fav-btn-wide"),
            ("/read/1", "fav-btn reader-fav"),
        ] {
            let html = app.get(page).await.text();
            let mut buttons = html.split("<button");
            let button = buttons.find(|b| b.contains("/favorite")).unwrap();
            assert!(button.contains(&format!("class=\"{class}\"")), "{page}");

            // Click it twice, following the address in the markup, as HTMX would.
            let url = button.split("hx-post=\"").nth(1).unwrap();
            let url = url.split('"').next().unwrap();
            let on = app.htmx("POST", url).await.text();
            assert!(on.contains(&format!("class=\"{class} is-fav\"")), "{page}");
            let off = app.htmx("POST", url).await.text();
            assert!(off.contains(&format!("class=\"{class}\"")), "{page}");
        }
    }

    #[tokio::test]
    async fn progress_bookmarks_and_favorites_follow_book_uuid() {
        let app = TestApp::new(&[]);
        app.send_json(
            "PUT",
            "/api/books/1/progress",
            r#"{"current_page": 5, "total_pages": 10}"#,
        )
        .await;
        app.send_json(
            "POST",
            "/api/books/1/bookmarks",
            r#"{"page": 5, "label": "Important"}"#,
        )
        .await;
        app.htmx("POST", "/api/books/1/favorite").await;

        let counts = async || {
            let status = app.get("/api/status").await.json();
            (status["in_progress_count"].clone(), status["favorites_count"].clone())
        };
        assert_eq!(counts().await, (1.into(), 1.into()));
        assert!(app.get("/").await.text().contains("Continue Reading"));
        assert!(app.get("/books/1").await.text().contains("Important"));
        assert!(app.get("/books/1").await.text().contains("Page 5"));

        // Book #1 in metadata.db becomes a different book.
        Connection::open(app.dir.join("library/metadata.db"))
            .unwrap()
            .execute("UPDATE books SET uuid = 'other-book' WHERE id = 1", [])
            .unwrap();
        app.state.catalog.reload();

        assert!(!app.get("/").await.text().contains("Continue Reading"));
        assert_eq!(counts().await, (0.into(), 0.into()));
        assert_eq!(app.get("/api/books/1/progress").await.status, StatusCode::NOT_FOUND);
        assert_eq!(app.get("/api/books/1/bookmarks").await.json().as_array().unwrap().len(), 0);
        let detail = app.get("/books/1").await.text();
        assert!(!detail.contains("Important"));
        assert!(!detail.contains("is-fav"));

        // Stale tab with old UUID is refused.
        let stale_prog = app
            .send_json(
                "PUT",
                "/api/books/1/progress",
                r#"{"current_page": 6, "book_uuid": "uuid-1"}"#,
            )
            .await;
        assert_eq!(stale_prog.status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn rest_json_api_crud_search_metadata_notes_convert_and_annotations() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use crate::test_support::SAMPLE_PDF;

        let app = TestApp::new(&[]);

        // Status & facets & search
        let status = app.get("/api/status").await;
        assert_eq!(status.status, StatusCode::OK);
        assert_eq!(status.json()["books_total"], 2);
        assert_eq!(status.json()["local_books_total"], 0);

        let authors = app.get("/api/authors?q=jane").await.json();
        assert_eq!(authors.as_array().unwrap().len(), 1);
        assert_eq!(app.get("/api/tags").await.json()[0]["name"], "Physics");

        let list = app.get("/api/books?q=quantum&format=PDF").await.json();
        assert_eq!(list["total"], 1);
        assert_eq!(list["books"][0]["id"], 1);

        // Upload a new local book + cover + second format
        let upload_req = Request::post(
            "/api/books?title=API%20Uploaded&authors=Grace%20Hopper&tags=Systems&filename=api.pdf",
        )
        .body(Body::from(SAMPLE_PDF))
        .unwrap();
        let created = app.send(upload_req).await;
        assert_eq!(created.status, StatusCode::CREATED);
        let new_id = created.json()["id"].as_i64().unwrap();
        assert_eq!(created.json()["source_origin"], "local");

        let cover_req = Request::put(format!("/api/books/{new_id}/cover"))
            .body(Body::from(vec![0xff, 0xd8, 0xff, 0xd9]))
            .unwrap();
        assert_eq!(app.send(cover_req).await.status, StatusCode::NO_CONTENT);

        let fmt_req = Request::post(format!("/api/books/{new_id}/formats?filename=api.epub"))
            .body(Body::from(b"PK\x03\x04epub".to_vec()))
            .unwrap();
        let added_fmt = app.send(fmt_req).await;
        assert_eq!(added_fmt.status, StatusCode::OK);
        assert_eq!(added_fmt.json()["formats"].as_array().unwrap().len(), 2);

        // Metadata edit & reset
        let edited = app
            .send_json(
                "PUT",
                &format!("/api/books/{new_id}/metadata"),
                r#"{"title": "Renamed via API", "rating": "4"}"#,
            )
            .await;
        assert_eq!(edited.status, StatusCode::OK);
        assert_eq!(edited.json()["title"], "Renamed via API");
        assert_eq!(edited.json()["rating"], 4);

        let meta = app.get(&format!("/api/books/{new_id}/metadata")).await.json();
        assert_eq!(meta["overridden"], true);
        let reset = app
            .send_json("DELETE", &format!("/api/books/{new_id}/metadata"), "")
            .await;
        assert_eq!(reset.status, StatusCode::OK);
        assert_eq!(reset.json()["title"], "API Uploaded");

        // Notes JSON CRUD
        let created_note = app
            .send_json("POST", "/api/books/1/notes", r#"{"page": 2, "body": "First note"}"#)
            .await;
        assert_eq!(created_note.status, StatusCode::CREATED);
        let note_id = created_note.json()["id"].as_i64().unwrap();
        let updated_note = app
            .send_json(
                "PUT",
                &format!("/api/books/1/notes/{note_id}"),
                r#"{"page": 3, "body": "Edited note"}"#,
            )
            .await;
        assert_eq!(updated_note.status, StatusCode::OK);
        assert_eq!(updated_note.json()["page"], 3);
        assert_eq!(app.get("/api/books/1/notes").await.json().as_array().unwrap().len(), 1);
        assert_eq!(
            app.send_json("DELETE", &format!("/api/books/1/notes/{note_id}"), "")
                .await
                .status,
            StatusCode::NO_CONTENT
        );

        // Favorite PUT idempotency
        let fav = app
            .send_json("PUT", "/api/books/1/favorite", r#"{"favorite": true}"#)
            .await;
        assert_eq!(fav.status, StatusCode::OK);
        assert_eq!(fav.json()["favorite"], true);

        // Conversion API for book 2 (PS -> PDF)
        let started = app
            .send_json("POST", "/api/books/2/convert", "")
            .await;
        assert_eq!(started.status, StatusCode::OK);
        app.wait_until_converted(2).await;
        assert_eq!(app.get("/api/books/2/convert").await.json()["status"], "ready");

        // Annotations list API
        let mut reader = app.open(1).await;
        reader.save(b"%%EOF annotated\n").await;
        let annots = app.get("/api/annotations").await.json();
        assert_eq!(annots.as_array().unwrap().len(), 1);
        assert_eq!(annots[0]["book_id"], 1);

        // Delete Calibre book -> 403, delete local book -> 204
        let refuse = app.send_json("DELETE", "/api/books/1", "").await;
        assert_eq!(refuse.status, StatusCode::FORBIDDEN);
        let ok_del = app
            .send_json("DELETE", &format!("/api/books/{new_id}"), "")
            .await;
        assert_eq!(ok_del.status, StatusCode::NO_CONTENT);
        assert_eq!(
            app.get(&format!("/api/books/{new_id}")).await.status,
            StatusCode::NOT_FOUND
        );
    }
}
