use crate::calibre::Book;

const PALETTES: &[(&str, &str, &str)] = &[
    ("#1e293b", "#334155", "#38bdf8"), // deep slate + sky
    ("#14332a", "#1f4d3f", "#6ee7b7"), // archival forest + mint
    ("#3b1d2a", "#572a3e", "#fda4af"), // classic burgundy + rose
    ("#1d2645", "#2d3b69", "#a5b4fc"), // midnight navy + indigo
    ("#3b2818", "#573c24", "#fcd34d"), // warm umber + amber
    ("#16323d", "#214b5c", "#67e8f9"), // deep teal + cyan
    ("#2d1f3d", "#442f5c", "#d8b4fe"), // muted plum + lavender
    ("#262626", "#3f3f46", "#d4d4d8"), // charcoal + silver
];

/// Render a deterministic, clean SVG book cover when `cover.jpg` is absent in Calibre.
pub fn render_placeholder_svg(book: &Book) -> String {
    let idx = (book.id.unsigned_abs() as usize) % PALETTES.len();
    let (bg, spine, accent) = PALETTES[idx];

    let title_lines = wrap_text(&book.title, 18, 5);
    let author_lines = wrap_text(&book.authors_display(), 24, 2);
    let fmt = xml_escape(&book.primary_format_label());

    let mut title_svg = String::new();
    for (i, line) in title_lines.iter().enumerate() {
        let y = 108 + (i as i32) * 30;
        title_svg.push_str(&format!(
            r##"<text x="34" y="{y}" fill="#f8fafc" font-family="Georgia, 'Noto Serif', serif" font-size="22" font-weight="600">{}</text>"##,
            xml_escape(line)
        ));
    }

    let mut author_svg = String::new();
    for (i, line) in author_lines.iter().enumerate() {
        let y = 342 + (i as i32) * 20;
        author_svg.push_str(&format!(
            r##"<text x="34" y="{y}" fill="#cbd5e1" font-family="system-ui, -apple-system, sans-serif" font-size="14">{}</text>"##,
            xml_escape(line)
        ));
    }

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 300 420" width="300" height="420">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="{spine}"/>
      <stop offset="100%" stop-color="{bg}"/>
    </linearGradient>
  </defs>
  <rect width="300" height="420" rx="8" fill="url(#bg)"/>
  <rect x="0" y="0" width="16" height="420" fill="#000000" fill-opacity="0.28"/>
  <line x1="16" y1="0" x2="16" y2="420" stroke="#ffffff" stroke-opacity="0.14" stroke-width="1"/>
  <rect x="34" y="34" width="64" height="24" rx="4" fill="{accent}" fill-opacity="0.18" stroke="{accent}" stroke-opacity="0.45"/>
  <text x="66" y="51" text-anchor="middle" fill="{accent}" font-family="ui-monospace, monospace" font-size="12" font-weight="700">{fmt}</text>
  <line x1="34" y1="74" x2="266" y2="74" stroke="{accent}" stroke-opacity="0.35" stroke-width="1.5"/>
  {title_svg}
  <line x1="34" y1="314" x2="120" y2="314" stroke="{accent}" stroke-opacity="0.55" stroke-width="2"/>
  {author_svg}
</svg>"##
    )
}

fn wrap_text(input: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();

    for word in input.split_whitespace() {
        let word_len = word.chars().count();
        let cur_len = current.chars().count();
        if current.is_empty() {
            if word_len > max_chars {
                let clipped: String = word.chars().take(max_chars.saturating_sub(1)).collect();
                current = format!("{clipped}…");
            } else {
                current.push_str(word);
            }
        } else if cur_len + 1 + word_len <= max_chars {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            if lines.len() >= max_lines {
                if let Some(last) = lines.last_mut() {
                    if !last.ends_with('…') {
                        let clipped: String = last.chars().take(max_chars.saturating_sub(1)).collect();
                        *last = format!("{clipped}…");
                    }
                }
                return lines;
            }
            if word_len > max_chars {
                let clipped: String = word.chars().take(max_chars.saturating_sub(1)).collect();
                current = format!("{clipped}…");
            } else {
                current.push_str(word);
            }
        }
    }

    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push("Untitled".to_string());
    }
    lines
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_cyrillic_safely() {
        let lines = wrap_text("Прикладная криптография Протоколы алгоритмы", 14, 3);
        assert!(!lines.is_empty());
        assert!(lines.len() <= 3);
    }
}
