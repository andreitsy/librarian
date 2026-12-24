//! Parse DjVu outline S-expressions (`djvused -u -e print-outline`) and render
//! Ghostscript `pdfmark` bookmark instructions with UTF-16BE titles.

use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::{bail, Result};

/// A single node in a resolved document outline tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineNode {
    pub title: String,
    pub page: usize,
    pub children: Vec<OutlineNode>,
}

/// Raw parsed DjVu bookmark before page-target resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawBookmark {
    pub title: String,
    pub target: String,
    pub children: Vec<RawBookmark>,
}

impl RawBookmark {
    /// Returns `true` if this node or any descendant uses a non-numeric page target
    /// (such as a bundled page filename like `p0012.djvu`) that requires `djvused -e ls`.
    pub fn needs_page_map(&self) -> bool {
        if !self.target.is_empty() && parse_hash_page(&self.target).is_none() {
            return true;
        }
        self.children.iter().any(RawBookmark::needs_page_map)
    }
}

/// Parse the output of `djvused -u <file> -e print-outline`.
///
/// Returns an empty vector when the DjVu file has no outline.
pub fn parse_djvu_outline(input: &str) -> Result<Vec<RawBookmark>> {
    let mut parser = SexpParser::new(input);
    parser.skip_ws();
    if parser.is_eof() {
        return Ok(Vec::new());
    }

    parser.expect_char('(')?;
    parser.skip_ws();
    let tag = parser.read_symbol()?;
    if tag != "bookmarks" {
        bail!("expected '(bookmarks ...)', found '({tag}'");
    }

    let mut roots = Vec::new();
    loop {
        parser.skip_ws();
        if parser.peek() == Some(')') {
            parser.bump();
            break;
        }
        if parser.is_eof() {
            bail!("unterminated '(bookmarks' list");
        }
        roots.push(parser.read_bookmark()?);
    }

    Ok(roots)
}

/// Parse the output of `djvused -u <file> -e ls` into a filename -> 1-based page number map.
pub fn parse_djvu_ls(input: &str) -> HashMap<String, usize> {
    let mut map = HashMap::new();
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(page_tok) = parts.next() else {
            continue;
        };
        let Ok(page_num) = page_tok.parse::<usize>() else {
            continue;
        };
        if page_num == 0 {
            continue;
        }
        let Some(kind) = parts.next() else {
            continue;
        };
        if kind != "P" {
            continue;
        }
        // Skip byte size column; the remainder of the line is the page filename (which may contain spaces).
        let Some(_size_tok) = parts.next() else {
            continue;
        };
        // Find where the filename starts after the 3rd whitespace-delimited token.
        if let Some(filename) = extract_fourth_column(trimmed) {
            map.insert(filename.to_string(), page_num);
        }
    }
    map
}

fn extract_fourth_column(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut idx = 0;
    for _ in 0..3 {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
    }
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    let rest = line[idx..].trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest)
    }
}

/// Resolve raw DjVu bookmark targets (`#N` or page filenames) into clean 1-based page numbers.
pub fn resolve_bookmarks(
    raw: &[RawBookmark],
    page_map: &HashMap<String, usize>,
) -> Vec<OutlineNode> {
    raw.iter()
        .filter_map(|node| resolve_one(node, page_map))
        .collect()
}

fn resolve_one(node: &RawBookmark, page_map: &HashMap<String, usize>) -> Option<OutlineNode> {
    let children = resolve_bookmarks(&node.children, page_map);
    let page = resolve_target(&node.target, page_map)
        .or_else(|| children.first().map(|c| c.page))?;

    let title = normalize_title(&node.title);
    if title.is_empty() {
        return None;
    }

    Some(OutlineNode {
        title,
        page,
        children,
    })
}

fn parse_hash_page(target: &str) -> Option<usize> {
    let rest = target.trim().strip_prefix('#')?;
    let page: usize = rest.parse().ok()?;
    (page >= 1).then_some(page)
}

fn resolve_target(target: &str, page_map: &HashMap<String, usize>) -> Option<usize> {
    let t = target.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(page) = parse_hash_page(t) {
        return Some(page);
    }
    let bare = t.strip_prefix('#').unwrap_or(t);
    if let Some(&page) = page_map.get(bare) {
        return Some(page);
    }
    if let Some(name) = bare.rsplit('/').next() {
        if let Some(&page) = page_map.get(name) {
            return Some(page);
        }
    }
    None
}

fn normalize_title(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Count total nodes across the outline tree.
pub fn count_nodes(nodes: &[OutlineNode]) -> usize {
    nodes.iter().map(|n| 1 + count_nodes(&n.children)).sum()
}

/// Render an outline tree into Ghostscript `pdfmark` `/OUT` commands.
///
/// Titles are encoded as UTF-16BE hex strings with BOM (`<FEFF...>`) so Cyrillic,
/// Latin, math symbols, and punctuation work reliably without PostScript escaping issues.
pub fn render_pdfmark(nodes: &[OutlineNode]) -> String {
    let mut out = String::new();
    emit_pdfmark_nodes(nodes, 0, &mut out);
    out
}

fn emit_pdfmark_nodes(nodes: &[OutlineNode], depth: usize, out: &mut String) {
    for node in nodes {
        let hex_title = encode_utf16be_hex(&node.title);
        if node.children.is_empty() {
            let _ = writeln!(
                out,
                "[/Title <{hex_title}> /Page {} /View [/FitH null] /OUT pdfmark",
                node.page
            );
        } else {
            // Open top-level chapters by default; keep deeper sub-levels collapsed.
            let count = if depth == 0 {
                node.children.len() as isize
            } else {
                -(node.children.len() as isize)
            };
            let _ = writeln!(
                out,
                "[/Title <{hex_title}> /Page {} /View [/FitH null] /Count {count} /OUT pdfmark",
                node.page
            );
            emit_pdfmark_nodes(&node.children, depth + 1, out);
        }
    }
}

fn encode_utf16be_hex(s: &str) -> String {
    let mut hex = String::with_capacity(4 + s.len() * 4);
    hex.push_str("FEFF");
    for unit in s.encode_utf16() {
        let _ = write!(&mut hex, "{unit:04X}");
    }
    hex
}

struct SexpParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SexpParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<char> {
        self.bytes.get(self.pos).map(|&b| b as char)
    }

    fn bump(&mut self) -> Option<u8> {
        let b = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_char(&mut self, expected: char) -> Result<()> {
        match self.bump() {
            Some(b) if b as char == expected => Ok(()),
            Some(b) => bail!(
                "expected '{expected}', found '{}' at byte {}",
                b as char,
                self.pos - 1
            ),
            None => bail!("expected '{expected}', reached end of input"),
        }
    }

    fn read_symbol(&mut self) -> Result<String> {
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_whitespace() || b == b'(' || b == b')' || b == b'"' {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            bail!("expected symbol at byte {}", self.pos);
        }
        Ok(String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
    }

    fn read_string(&mut self) -> Result<String> {
        self.expect_char('"')?;
        let mut buf = Vec::new();
        loop {
            let Some(b) = self.bump() else {
                bail!("unterminated string literal in DjVu outline");
            };
            match b {
                b'"' => break,
                b'\\' => {
                    let Some(esc) = self.bump() else {
                        bail!("unterminated escape sequence in DjVu outline");
                    };
                    match esc {
                        b'"' => buf.push(b'"'),
                        b'\\' => buf.push(b'\\'),
                        b'n' => buf.push(b' '),
                        b'r' => {}
                        b't' => buf.push(b' '),
                        b'0'..=b'7' => {
                            let mut val = (esc - b'0') as u32;
                            for _ in 0..2 {
                                if let Some(&next) = self.bytes.get(self.pos) {
                                    if (b'0'..=b'7').contains(&next) {
                                        val = val * 8 + (next - b'0') as u32;
                                        self.pos += 1;
                                        continue;
                                    }
                                }
                                break;
                            }
                            buf.push((val & 0xFF) as u8);
                        }
                        other => buf.push(other),
                    }
                }
                other => buf.push(other),
            }
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn read_bookmark(&mut self) -> Result<RawBookmark> {
        self.expect_char('(')?;
        self.skip_ws();
        let title = self.read_string()?;
        self.skip_ws();
        let target = self.read_string()?;

        let mut children = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                Some(')') => {
                    self.bump();
                    break;
                }
                Some('(') => {
                    children.push(self.read_bookmark()?);
                }
                Some(ch) => bail!("unexpected '{ch}' inside bookmark at byte {}", self.pos),
                None => bail!("unterminated bookmark entry"),
            }
        }

        Ok(RawBookmark {
            title,
            target,
            children,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_empty_outline_as_empty_vec() {
        assert!(parse_djvu_outline("").unwrap().is_empty());
        assert!(parse_djvu_outline("   \n\t ").unwrap().is_empty());
    }

    #[test]
    fn parses_nested_utf8_and_octal_djvu_outline() {
        let raw = r##"(bookmarks
 ("Предисловие " "#7")
 ("\320\223\320\273\320\260\320\262\320\260 1. \"Основы\"" "#12"
  ("1.1. Введение" "#12")
  ("1.2. Типы" "#18"
   ("1.2.1. Целые" "#19"))))
"##;
        let parsed = parse_djvu_outline(raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(!parsed.iter().any(RawBookmark::needs_page_map));

        let resolved = resolve_bookmarks(&parsed, &HashMap::new());
        assert_eq!(count_nodes(&resolved), 5);
        assert_eq!(resolved[0].title, "Предисловие");
        assert_eq!(resolved[0].page, 7);
        assert_eq!(resolved[1].title, r#"Глава 1. "Основы""#);
        assert_eq!(resolved[1].page, 12);
        assert_eq!(resolved[1].children.len(), 2);
        assert_eq!(resolved[1].children[1].children[0].title, "1.2.1. Целые");
        assert_eq!(resolved[1].children[1].children[0].page, 19);
    }

    #[test]
    fn resolves_filename_targets_from_djvused_ls() {
        let ls = "\
  1 P     5120  cover.djvu
  2 P    12340  p0002.djvu
    I     1024  shared_anno.iff
 15 P    34567  chapter 1.djvu
";
        let map = parse_djvu_ls(ls);
        assert_eq!(map.get("cover.djvu"), Some(&1));
        assert_eq!(map.get("p0002.djvu"), Some(&2));
        assert_eq!(map.get("chapter 1.djvu"), Some(&15));
        assert!(!map.contains_key("shared_anno.iff"));

        let raw = r##"(bookmarks
 ("Part I" ""
  ("Chapter 1" "chapter 1.djvu")
  ("Preface" "#p0002.djvu")))"##;
        let parsed = parse_djvu_outline(raw).unwrap();
        assert!(parsed.iter().any(RawBookmark::needs_page_map));

        let resolved = resolve_bookmarks(&parsed, &map);
        assert_eq!(resolved.len(), 1);
        // Container node with empty target inherits first child's page
        assert_eq!(resolved[0].title, "Part I");
        assert_eq!(resolved[0].page, 15);
        assert_eq!(resolved[0].children[0].page, 15);
        assert_eq!(resolved[0].children[1].page, 2);
    }

    #[test]
    fn renders_utf16be_pdfmark_with_open_top_and_closed_nested_counts() {
        let nodes = vec![OutlineNode {
            title: "Глава 1".into(),
            page: 5,
            children: vec![OutlineNode {
                title: "1.1".into(),
                page: 5,
                children: vec![OutlineNode {
                    title: "1.1.1".into(),
                    page: 6,
                    children: vec![],
                }],
            }],
        }];
        let ps = render_pdfmark(&nodes);
        let lines: Vec<&str> = ps.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("/Title <FEFF0413043B04300432043000200031>"));
        assert!(lines[0].contains("/Page 5"));
        assert!(lines[0].contains("/Count 1 /OUT pdfmark"));
        assert!(lines[1].contains("/Count -1 /OUT pdfmark"));
        assert!(!lines[2].contains("/Count"));
        assert!(lines[2].contains("/Page 6"));
    }
}
