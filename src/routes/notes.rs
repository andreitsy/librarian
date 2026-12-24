//! Notes on a book or on one of its pages, written in Markdown.

use std::sync::Arc;

use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::calibre::Book;
use crate::markdown;
use crate::routes::files::{content_disposition, sanitize_filename};
use crate::routes::pages::render_template;
use crate::routes::AppState;
use crate::state::{Bookmark, Note};

impl Note {
    pub fn html(&self) -> String {
        markdown::to_html(&self.body)
    }

    /// The list is sorted by this number in the browser, so that a new or changed note goes where it
    /// belongs without loading the others again.
    pub fn position(&self) -> i64 {
        self.page.unwrap_or(0)
    }
}

#[derive(Template)]
#[template(
    source = r#"{% import "macros.html" as ui %}{% call ui::note(base_path, book_id, note) %}"#,
    ext = "html"
)]
struct NoteItem<'a> {
    base_path: &'a str,
    book_id: i64,
    note: &'a Note,
}

fn show(state: &AppState, book_id: i64, note: &Note) -> Response {
    render_template(NoteItem {
        base_path: &state.config.base_path,
        book_id,
        note,
    })
}

#[derive(Deserialize)]
pub struct NoteForm {
    body: String,
    /// Empty for a note on the whole book.
    #[serde(default)]
    page: String,
    /// When the note that is being changed was last changed, as far as the page knows.
    #[serde(default)]
    seen: String,
}

impl NoteForm {
    fn page_and_body(&self) -> Result<(Option<i64>, String), (StatusCode, &'static str)> {
        let body = self.body.replace("\r\n", "\n");
        let body = body.trim_start_matches('\n').trim_end();
        if body.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "The note is empty."));
        }
        let page = match self.page.trim() {
            "" => None,
            page => match page.parse() {
                Ok(page) if page >= 1 => Some(page),
                _ => return Err((StatusCode::BAD_REQUEST, "There is no such page.")),
            },
        };
        Ok((page, body.to_owned()))
    }
}

pub async fn add(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Form(form): Form<NoteForm>,
) -> Response {
    if state.catalog.snapshot().get_book(book_id).is_none() {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    }
    let (page, body) = match form.page_and_body() {
        Ok(note) => note,
        Err(reason) => return reason.into_response(),
    };
    match state.state.add_note(book_id, page, body) {
        Ok(note) => show(&state, book_id, &note),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn update(
    State(state): State<Arc<AppState>>,
    Path((book_id, note_id)): Path<(i64, i64)>,
    Form(form): Form<NoteForm>,
) -> Response {
    let (page, body) = match form.page_and_body() {
        Ok(note) => note,
        Err(reason) => return reason.into_response(),
    };
    match state
        .state
        .update_note(book_id, note_id, &form.seen, page, body)
    {
        Ok(Some(note)) => show(&state, book_id, &note),
        Ok(None) => (
            StatusCode::CONFLICT,
            "It was changed or deleted somewhere else. Copy your text, then reload the page.",
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub async fn delete(
    State(state): State<Arc<AppState>>,
    Path((book_id, note_id)): Path<(i64, i64)>,
) -> Response {
    match state.state.delete_note(book_id, note_id) {
        // Someone else having deleted it already is fine, too.
        Ok(_) => StatusCode::OK.into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// The notes and bookmarks of a book as one Markdown file, for example for an Obsidian vault.
pub async fn export(State(state): State<Arc<AppState>>, Path(book_id): Path<i64>) -> Response {
    let snap = state.catalog.snapshot();
    let Some(book) = snap.get_book(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let notes = state.state.list_notes(book_id);
    let bookmarks = state.state.list_bookmarks(book_id);
    match notes.and_then(|notes| Ok(as_markdown(book, &notes, &bookmarks?))) {
        Ok(markdown) => {
            let name = format!("{} (notes).md", sanitize_filename(&book.title, book_id));
            let mut res = markdown.into_response();
            let kind = HeaderValue::from_static("text/markdown; charset=utf-8");
            res.headers_mut().insert(CONTENT_TYPE, kind);
            if let Some(attachment) = content_disposition("attachment", &name) {
                res.headers_mut().insert(CONTENT_DISPOSITION, attachment);
            }
            res
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

fn as_markdown(book: &Book, notes: &[Note], bookmarks: &[Bookmark]) -> String {
    // JSON strings and lists are valid YAML.
    let tags: Vec<_> = book.tags.iter().map(|t| obsidian_tag(t)).collect();
    let mut out = format!(
        "---\ntitle: {}\nauthors: {}\ntags: {}\n",
        json!(book.title),
        json!(book.authors),
        json!(tags),
    );
    if let Some(series) = &book.series {
        out += &format!(
            "series: {}\nseries_index: {}\n",
            json!(series),
            book.series_index
        );
    }
    out += &format!(
        "calibre_id: {}\n---\n\n# {}\n",
        book.id,
        literal(&book.title)
    );
    out += &format!("\n{}\n", literal(&book.authors_display()));

    let mut previous = None;
    for note in notes {
        if previous != Some(note.page) {
            out += &match note.page {
                Some(page) => format!("\n## Page {page}\n"),
                None => "\n## Notes\n".to_owned(),
            };
        }
        previous = Some(note.page);
        out += &format!("\n{}\n", note.body);
    }

    if !bookmarks.is_empty() {
        out += "\n## Bookmarks\n\n";
    }
    for bookmark in bookmarks {
        out += &format!("- Page {}", bookmark.page);
        if !bookmark.label.is_empty() {
            out += &format!(": {}", literal(&bookmark.label));
        }
        out.push('\n');
    }
    out
}

/// Text that isn't Markdown, so that it reads the same in a Markdown file.
fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\`*_[]<>#".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Obsidian's tags can't contain spaces or punctuation.
fn obsidian_tag(tag: &str) -> String {
    let words = tag.split(|c: char| !c.is_alphanumeric() && !"_-/".contains(c));
    let words: Vec<_> = words.filter(|w| !w.is_empty()).collect();
    words.join("-")
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use crate::test_support::TestApp;

    /// The value that the form for changing a note sends along to say which version it started from.
    fn seen(note: &str) -> String {
        let value = note.split("name=\"seen\" value=\"").nth(1).unwrap();
        value.split('"').next().unwrap().replace(':', "%3A")
    }

    #[tokio::test]
    async fn notes_can_be_added_changed_and_deleted() {
        let app = TestApp::new(&[]);
        let about_book = "body=Read+**this**%0D%0A&page=";
        let about_book = app.send_form("POST", "/books/1/notes", about_book).await;
        assert!(about_book.text().contains("Whole book"));
        app.send_form("POST", "/books/1/notes", "body=A+proof&page=12")
            .await;
        for page in ["/books/1", "/read/1"] {
            let html = app.get(page).await.text();
            assert!(html.contains("<strong>this</strong>"), "{page}");
            assert!(html.contains("href=\"/read/1#page=12\""), "{page}");
        }
        assert!(!app.get("/books/2").await.text().contains("A proof"));

        let change = format!("body=Changed&page=7&seen={}", seen(&about_book.text()));
        let changed = app.send_form("PUT", "/books/1/notes/1", &change).await;
        assert!(changed.text().contains("Page 7"));
        app.htmx("DELETE", "/books/1/notes/2").await;
        let page = app.get("/books/1").await.text();
        assert!(page.contains("Changed") && !page.contains("<strong>this</strong>"));
        assert!(!page.contains("A proof"));
    }

    #[tokio::test]
    async fn a_note_changed_somewhere_else_is_not_overwritten() {
        let app = TestApp::new(&[]);
        app.send_form("POST", "/books/1/notes", "body=Long+text")
            .await;
        let outdated = "body=Short&seen=2001-01-01T00%3A00%3A00Z";
        let res = app.send_form("PUT", "/books/1/notes/1", outdated).await;
        assert_eq!(res.status, StatusCode::CONFLICT);
        assert!(app.get("/books/1").await.text().contains("Long text"));
    }

    #[tokio::test]
    async fn notes_can_be_exported() {
        let app = TestApp::new(&[]);
        for (page, body) in [
            ("12", "Why%3F"),
            ("", "%2A%2AGood%2A%2A"),
            ("12", "Because."),
        ] {
            let form = format!("page={page}&body={body}");
            app.send_form("POST", "/books/1/notes", &form).await;
        }
        for bookmark in [r#"{"page": 3}"#, r#"{"page": 5, "label": "f*(x)"}"#] {
            app.send_json("POST", "/api/books/1/bookmarks", bookmark)
                .await;
        }
        let file = app.get("/books/1/notes.md").await;
        let name = file.header("content-disposition").unwrap();
        assert!(name.ends_with("Quantum%20Notes%20%28notes%29.md"), "{name}");
        assert_eq!(
            file.text(),
            r#"---
title: "Quantum Notes"
authors: ["Doe, Jane","John Smith"]
tags: ["Physics"]
calibre_id: 1
---

# Quantum Notes

Doe, Jane & John Smith

## Notes

**Good**

## Page 12

Why?

Because.

## Bookmarks

- Page 3
- Page 5: f\*(x)
"#
        );
        assert_eq!(
            super::obsidian_tag("Science & Math, 2nd"),
            "Science-Math-2nd"
        );
    }

    #[tokio::test]
    async fn a_note_needs_a_text_and_a_possible_page() {
        let app = TestApp::new(&[]);
        for form in ["body=+%0D%0A+", "body=x&page=0", "body=x&page=one"] {
            let res = app.send_form("POST", "/books/1/notes", form).await;
            assert_eq!(res.status, StatusCode::BAD_REQUEST, "{form}");
        }
        let res = app.send_form("POST", "/books/99/notes", "body=x").await;
        assert_eq!(res.status, StatusCode::NOT_FOUND);
    }
}
