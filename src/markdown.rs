//! Shows notes, which are written in Markdown.

use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag};

/// Markdown as HTML that is safe to put on a page. HTML inside a note appears as text, and a link
/// can't run a script.
pub fn to_html(markdown: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let events = Parser::new_ext(markdown, options).map(|event| match event {
        Event::Html(text) | Event::InlineHtml(text) => Event::Text(text),
        // Nothing here can typeset formulas. Recognizing them keeps their backslashes and
        // underscores from being read as Markdown.
        Event::InlineMath(formula) => Event::Text(format!("${formula}$").into()),
        Event::DisplayMath(formula) => Event::Text(format!("$${formula}$$").into()),
        // A new line stays a new line, as in most places where people type Markdown.
        Event::SoftBreak => Event::HardBreak,
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        other => other,
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out
}

/// The address itself if it is relative or of a harmless kind, otherwise one that leads nowhere.
fn safe_url(url: CowStr) -> CowStr {
    let before_path = url.split(['/', '?', '#']).next().unwrap_or_default();
    let scheme = before_path.split_once(':').map(|(scheme, _)| scheme);
    let harmless = ["http", "https", "mailto"];
    match scheme {
        Some(s) if !harmless.iter().any(|h| s.eq_ignore_ascii_case(h)) => "#".into(),
        _ => url,
    }
}

#[cfg(test)]
mod tests {
    use super::to_html;

    #[test]
    fn formats_markdown() {
        assert_eq!(
            to_html("**bold** and [a link](https://example.org/a?b=c)\nnext line"),
            "<p><strong>bold</strong> and <a href=\"https://example.org/a?b=c\">a link</a><br />\nnext line</p>\n"
        );
        assert_eq!(
            to_html(r"$\{a_1 * b\} * c$ and $$x\\y$$"),
            "<p>$\\{a_1 * b\\} * c$ and $$x\\\\y$$</p>\n"
        );
    }

    #[test]
    fn a_note_cannot_run_scripts() {
        for markdown in [
            "<script>alert(1)</script>",
            "text <img src=x onerror=alert(1)>",
            "<div onclick=\"alert(1)\">\n\nx\n\n</div>",
        ] {
            let html = to_html(markdown);
            for tag in ["<script", "<img", "<div"] {
                assert!(!html.contains(tag), "{html}");
            }
        }
        for url in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "java&#10;script:alert(1)",
            "&#1;javascript:alert(1)",
            "javascript&colon;alert(1)",
            "data:text/html,hi",
            "vbscript:x",
        ] {
            let html = to_html(&format!("[x](<{url}>) ![x](<{url}>)"));
            assert!(html.contains("href=\"#\""), "{url}: {html}");
            assert!(html.contains("src=\"#\""), "{url}: {html}");
        }
        for url in [
            "https://a.org",
            "mailto:a@b.c",
            "/books/1",
            "12#c:d",
            "a/b:c",
        ] {
            let html = to_html(&format!("[x]({url})"));
            assert!(html.contains(&format!("href=\"{url}\"")), "{html}");
        }
    }
}
