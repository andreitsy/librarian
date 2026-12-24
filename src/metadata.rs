//! Changes to the metadata of books. Librarian keeps them in `state.db` and lays them over Calibre's
//! values, so the library itself stays as it is.
//!
//! Each field is stored as the text that its form field shows, written as in Calibre: authors are
//! separated by `&`, with `&&` for an ampersand in a name, and tags by commas.

use anyhow::{bail, ensure, Context, Result};

use crate::calibre::Book;

pub const FIELDS: [&str; 7] = [
    "title",
    "authors",
    "tags",
    "series",
    "series_index",
    "rating",
    "description",
];

/// What a book has in a field. Empty if there is nothing.
pub fn get(book: &Book, field: &str) -> String {
    let text = match field {
        "title" => book.title.clone(),
        "authors" => {
            let names: Vec<_> = book.authors.iter().map(|a| a.replace('&', "&&")).collect();
            names.join(" & ")
        }
        "tags" => book.tags.join(", "),
        "series" => book.series.clone().unwrap_or_default(),
        "series_index" => book.series_index.to_string(),
        "rating" => match book.rating {
            Some(stars) if stars > 0 => stars.to_string(),
            _ => String::new(),
        },
        "description" => book.comment_text.clone(),
        _ => String::new(),
    };
    tidy(field, &text)
}

pub fn set(book: &mut Book, field: &str, text: &str) -> Result<()> {
    match field {
        "title" => {
            ensure!(!text.is_empty(), "a book needs a title");
            book.title = text.to_owned();
            book.title_sort = title_sort(text);
        }
        "authors" => {
            // Stands for an ampersand in a name. It isn't a character, so no name contains it.
            const ESCAPED: &str = "\u{FFFF}";
            book.authors = parts(text.replace("&&", ESCAPED).split('&'));
            for name in &mut book.authors {
                *name = name.replace(ESCAPED, "&");
            }
            let keys: Vec<_> = book.authors.iter().map(|a| author_sort(a)).collect();
            book.author_sort = keys.join(" & ");
        }
        "tags" => book.tags = parts(text.split(',')),
        "series" => book.series = Some(text.to_owned()).filter(|name| !name.is_empty()),
        "series_index" => {
            let number = text.parse().ok().filter(|n: &f64| n.is_finite());
            book.series_index = number.with_context(|| format!("{text:?} is not a number"))?;
        }
        "rating" if text.is_empty() => book.rating = None,
        "rating" => {
            let stars = text.parse().ok().filter(|n| (1..=5).contains(n));
            book.rating = Some(stars.with_context(|| format!("{text:?} is not 1 to 5 stars"))?);
        }
        "description" => book.comment_text = text.to_owned(),
        _ => bail!("there is no field {field:?}"),
    }
    Ok(())
}

/// Text without the differences that don't mean anything: spaces around it, and how the browser
/// sends line breaks.
pub fn tidy(field: &str, text: &str) -> String {
    if field == "description" {
        text.replace("\r\n", "\n").trim().to_owned()
    } else {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// The entries of a list, without empty and repeated ones.
fn parts<'a>(list: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for part in list.map(str::trim).filter(|part| !part.is_empty()) {
        let same = |known: &String| known.to_lowercase() == part.to_lowercase();
        if !parts.iter().any(same) {
            parts.push(part.to_owned());
        }
    }
    parts
}

/// Calibre files "The Art of Computing" under A.
fn title_sort(title: &str) -> String {
    match title.split_once(' ') {
        Some((article, rest)) if ["a", "an", "the"].contains(&article.to_lowercase().as_str()) => {
            format!("{rest}, {article}")
        }
        _ => title.to_owned(),
    }
}

/// Calibre files "Jane Doe" under D. A name with a comma already is in that order.
fn author_sort(name: &str) -> String {
    match name.rsplit_once(' ') {
        Some((first, last)) if !name.contains(',') => format!("{last}, {first}"),
        _ => name.to_owned(),
    }
}
