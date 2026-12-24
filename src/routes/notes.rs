//! Notes on a book or on one of its pages, written in Markdown.

use std::sync::Arc;

use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::markdown;
use crate::routes::pages::render_template;
use crate::routes::AppState;
use crate::state::Note;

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
