//! The page for editing the metadata of a book.

use std::collections::HashMap;
use std::sync::Arc;

use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};

use crate::metadata;
use crate::routes::pages::render_template;
use crate::routes::AppState;

#[derive(Template)]
#[template(path = "edit.html")]
struct EditTemplate {
    base_path: String,
    active_nav: &'static str,
    id: i64,
    title: String,
    fields: Vec<Field>,
    changed: bool,
    known_series: Vec<String>,
}

struct Field {
    name: &'static str,
    label: &'static str,
    hint: &'static str,
    value: String,
    /// Calibre's value, if it is a different one.
    in_calibre: Option<String>,
}

pub async fn form(State(state): State<Arc<AppState>>, Path(book_id): Path<i64>) -> Response {
    let snap = state.catalog.snapshot();
    let (Some(book), Some(original)) = (snap.get_book(book_id), snap.get_original(book_id)) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };
    let fields: Vec<Field> = metadata::FIELDS
        .into_iter()
        .map(|name| {
            let (label, hint) = match name {
                "title" => ("Title", ""),
                "authors" => ("Authors", "Separate them with &"),
                "tags" => ("Tags", "Separate them with commas"),
                "series" => ("Series", ""),
                "series_index" => ("Number in the series", ""),
                "rating" => ("Rating", ""),
                _ => ("Description", ""),
            };
            let value = metadata::get(book, name);
            let in_calibre = Some(metadata::get(original, name)).filter(|v| *v != value);
            Field {
                name,
                label,
                hint,
                value,
                in_calibre,
            }
        })
        .collect();

    render_template(EditTemplate {
        base_path: state.config.base_path.clone(),
        active_nav: "library",
        id: book_id,
        title: book.title.clone(),
        changed: fields.iter().any(|field| field.in_calibre.is_some()),
        fields,
        known_series: snap.series.iter().map(|s| s.name.clone()).collect(),
    })
}

/// Save the fields that were changed in the form. For each one, the form also sends the value it
/// showed at first: another device, or Calibre, may have changed a field that wasn't touched here.
pub async fn save(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let snap = state.catalog.snapshot();
    let Some(original) = snap.get_original(book_id) else {
        return (StatusCode::NOT_FOUND, "Book not found").into_response();
    };

    let mut changes = Vec::new();
    for field in metadata::FIELDS {
        let text = |name: &str| form.get(name).map(|text| metadata::tidy(field, text));
        let (Some(typed), Some(shown)) = (text(field), text(&format!("shown_{field}"))) else {
            continue;
        };
        if typed == shown {
            continue;
        }
        // Every book has a title and a number, so emptying these means to have Calibre's again.
        let emptied = typed.is_empty() && matches!(field, "title" | "series_index");
        if emptied || typed == metadata::get(original, field) {
            changes.push((field, None));
            continue;
        }
        if let Err(err) = metadata::set(&mut original.clone(), field, &typed) {
            return (StatusCode::BAD_REQUEST, format!("Not saved: {err:#}")).into_response();
        }
        changes.push((field, Some(typed)));
    }

    let saved = state
        .state
        .set_overrides(book_id, &original.uuid, &changes)
        .and_then(|()| state.catalog.update_overrides());
    match saved {
        Ok(()) => {
            Redirect::to(&format!("{}/books/{book_id}", state.config.base_path)).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// Go back to Calibre's metadata.
pub async fn discard(State(state): State<Arc<AppState>>, Path(book_id): Path<i64>) -> Response {
    let discarded = state
        .state
        .delete_overrides(book_id)
        .and_then(|()| state.catalog.update_overrides());
    match discarded {
        Ok(()) => {
            let book = format!("{}/books/{book_id}", state.config.base_path);
            [("HX-Redirect", book)].into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use rusqlite::Connection;

    use crate::metadata;
    use crate::test_support::{TestApp, TestResponse};
    use crate::time_util::url_encode;

    /// Open the form of book 1, change some of its fields and save it.
    async fn edit(app: &TestApp, changes: &[(&str, &str)]) -> TestResponse {
        let form = opened_form(app);
        submit(app, form, changes).await
    }

    fn opened_form(app: &TestApp) -> Vec<(&'static str, String)> {
        let snap = app.state.catalog.snapshot();
        let book = snap.get_book(1).unwrap();
        let fields = metadata::FIELDS.into_iter();
        fields.map(|f| (f, metadata::get(book, f))).collect()
    }

    async fn submit(
        app: &TestApp,
        form: Vec<(&str, String)>,
        changes: &[(&str, &str)],
    ) -> TestResponse {
        let mut sent = Vec::new();
        for (field, shown) in form {
            let typed = changes.iter().find(|(name, _)| *name == field);
            let typed = typed.map_or(&*shown, |(_, value)| *value);
            sent.push(format!("{field}={}", url_encode(typed)));
            // Browsers send line breaks like this.
            let shown = shown.replace('\n', "\r\n");
            sent.push(format!("shown_{field}={}", url_encode(&shown)));
        }
        app.send_form("POST", "/books/1/edit", &sent.join("&"))
            .await
    }

    fn in_calibre(app: &TestApp, sql: &str) {
        let db = app.dir.join("library/metadata.db");
        Connection::open(db).unwrap().execute_batch(sql).unwrap();
        app.state.catalog.reload();
    }

    #[tokio::test]
    async fn changes_show_everywhere_but_not_in_calibre() {
        let app = TestApp::new(&[]);
        let library = app.dir.join("library/metadata.db");
        let calibre = std::fs::read(&library).unwrap();

        let saved = edit(
            &app,
            &[
                ("title", "The New  Notebook"),
                ("authors", "Ann Young & Bell && Sons"),
                ("tags", "Lectures, Optics,, lectures"),
                ("series", "Course"),
                ("series_index", "2.5"),
                ("rating", "4"),
                ("description", "First.\r\n\r\nSecond."),
            ],
        )
        .await;
        assert_eq!(saved.status, StatusCode::SEE_OTHER);
        assert_eq!(saved.header("location"), Some("/books/1"));

        let page = app.get("/books/1").await.text();
        for shown in [
            "<h1 class=\"detail-title\">The New Notebook</h1>",
            ">Ann Young</a>",
            ">Bell &amp; Sons</a>",
            ">Lectures</a>",
            ">Optics</a>",
            ">Course</a> #2.5",
            "4 of 5 stars",
            "<p>First.</p>",
            "<p>Second.</p>",
            "differs from Calibre",
        ] {
            assert!(page.contains(shown), "{shown} is missing in {page}");
        }
        for gone in ["Physics", ">lectures<"] {
            assert!(!page.contains(gone), "{gone} is in {page}");
        }

        for (list, there, gone) in [
            ("/authors", ">Bell &amp; Sons<", ">Doe, Jane<"),
            ("/tags", ">Optics<", ">Physics<"),
            ("/series", ">Course<", ">Physics<"),
            (
                "/books?q=notebook+optics",
                ">The New Notebook<",
                ">Old Preprint<",
            ),
            ("/books?tag=optics", ">The New Notebook<", ">Old Preprint<"),
            ("/books?q=quantum", "<header", ">The New Notebook<"),
        ] {
            let page = app.get(list).await.text();
            assert!(page.contains(there), "{there} is missing on {list}");
            assert!(!page.contains(gone), "{gone} is on {list}");
        }
        // Filed under N(ew) and Y(oung), next to "Old Preprint" by John Smith.
        let by_title = app.get("/books?sort=title").await.text();
        assert!(by_title.find(">The New Notebook<") < by_title.find(">Old Preprint<"));
        let by_author = app.get("/books?sort=author").await.text();
        assert!(by_author.find(">The New Notebook<") > by_author.find(">Old Preprint<"));

        // They are still there after a change in Calibre and after a restart.
        app.state.catalog.reload();
        let page = app.get("/books/1").await.text();
        assert!(page.contains("The New Notebook"));
        assert_eq!(std::fs::read(&library).unwrap(), calibre);

        let discarded = app.htmx("DELETE", "/books/1/edit").await;
        assert_eq!(discarded.header("hx-redirect"), Some("/books/1"));
        let page = app.get("/books/1").await.text();
        for shown in [">Quantum Notes<", ">Doe, Jane</a>", ">Physics</a>"] {
            assert!(page.contains(shown), "{shown} is missing in {page}");
        }
        assert!(!page.contains("differs from Calibre"));
        assert!(app.get("/tags").await.text().contains(">Physics<"));
    }

    #[tokio::test]
    async fn fields_can_be_emptied() {
        let app = TestApp::new(&[]);
        in_calibre(
            &app,
            "INSERT INTO comments (book, text) VALUES (1, '<p>Words</p>');
             INSERT INTO ratings VALUES (1, 10);
             INSERT INTO books_ratings_link (book, rating) VALUES (1, 1);",
        );
        let page = app.get("/books/1").await.text();
        assert!(page.contains("Words") && page.contains("5 of 5 stars"));

        let nothing = [
            ("authors", ""),
            ("tags", " "),
            ("rating", ""),
            ("description", ""),
        ];
        edit(&app, &nothing).await;
        let page = app.get("/books/1").await.text();
        assert!(page.contains("Unknown Author"));
        for gone in ["Physics", "stars", "Words"] {
            assert!(!page.contains(gone), "{gone} is still there");
        }

        // But a book has to have a title.
        edit(&app, &[("title", "Other")]).await;
        edit(&app, &[("title", " ")]).await;
        let page = app.get("/books/1").await.text();
        assert!(page.contains(">Quantum Notes<"));
    }

    #[tokio::test]
    async fn fields_that_were_not_edited_follow_calibre() {
        let app = TestApp::new(&[]);
        let form = opened_form(&app);
        in_calibre(&app, "UPDATE books SET title = 'Quantum Notes 2'");
        // This form still shows the old title.
        submit(&app, form, &[("tags", "Optics")]).await;
        let page = app.get("/books/1").await.text();
        assert!(page.contains(">Quantum Notes 2<") && page.contains(">Optics<"));

        // The same goes for a field that was set back to what Calibre has.
        edit(&app, &[("tags", "Physics")]).await;
        in_calibre(&app, "UPDATE tags SET name = 'Mechanics'");
        assert!(app.get("/books/1").await.text().contains(">Mechanics<"));
    }

    #[tokio::test]
    async fn changes_belong_to_a_book_and_not_to_its_number() {
        let app = TestApp::new(&[]);
        edit(&app, &[("title", "My Title")]).await;
        in_calibre(&app, "UPDATE books SET uuid = 'other' WHERE id = 1");
        assert!(app.get("/books/1").await.text().contains(">Quantum Notes<"));
        in_calibre(&app, "UPDATE books SET uuid = 'uuid-1' WHERE id = 1");
        assert!(app.get("/books/1").await.text().contains(">My Title<"));
    }

    #[tokio::test]
    async fn impossible_values_are_refused() {
        let app = TestApp::new(&[]);
        for (field, value) in [("rating", "6"), ("series_index", "NaN"), ("rating", "good")] {
            let refused = edit(&app, &[("title", "New"), (field, value)]).await;
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{field}: {value}");
        }
        assert!(app.get("/books/1").await.text().contains(">Quantum Notes<"));
        assert_eq!(
            app.get("/books/99/edit").await.status,
            StatusCode::NOT_FOUND
        );
    }
}
