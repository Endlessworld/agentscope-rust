//! Heading-oriented outlines for markup and prose formats (markdown, reStructuredText,
//! AsciiDoc, Org, LaTeX) plus HTML/XML structure.

use super::ends;
use super::shared::*;

// ---------------------------------------------------------------- Markdown --

pub(crate) fn markdown_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut front_matter = lines.first().is_some_and(|l| l.trim_end() == "---");
    for (i, raw) in lines.iter().enumerate() {
        let number = i + 1;
        if front_matter {
            if number > 1 && matches!(raw.trim_end(), "---" | "...") {
                front_matter = false;
            }
            continue;
        }
        // Indented code blocks (4+ spaces or a tab) never carry headings or fences.
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        if raw.starts_with('\t') || indent > 3 {
            continue;
        }
        let trimmed = &raw[indent..];
        if let Some((fence_char, fence_len)) = fence {
            let run = trimmed.chars().take_while(|c| *c == fence_char).count();
            if run >= fence_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        for ch in ['`', '~'] {
            let run = trimmed.chars().take_while(|c| *c == ch).count();
            if run >= 3 {
                fence = Some((ch, run));
                break;
            }
        }
        if fence.is_some() {
            continue;
        }
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if hashes == 0 || hashes > 6 {
            continue;
        }
        let rest = &trimmed[hashes..];
        if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
            continue;
        }
        let title = rest.trim().trim_end_matches('#').trim_end();
        entries.push(Entry::new(
            number,
            format!("{} {title}", "#".repeat(hashes))
                .trim_end()
                .to_string(),
        ));
    }
    ends::heading_ends(lines, &mut entries, |text| {
        text.chars().take_while(|c| *c == '#').count()
    });
    entries
}

// ---------------------------------------------------------- reStructuredText --

const RST_LEVEL_ORDER: &str = "=-~^\"'`*+#_";

pub(crate) fn rst_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        let title = raw.trim_end();
        let top_level = !raw.starts_with(char::is_whitespace);
        if !top_level || title.trim().is_empty() {
            i += 1;
            continue;
        }
        // Overline form: punctuation line, title line, repeated punctuation line.
        if let Some(ch) = uniform_punct(title.trim()) {
            if let (Some(title_line), Some(close)) = (lines.get(i + 1), lines.get(i + 2)) {
                let title_text = title_line.trim_end();
                let close_text = close.trim_end();
                if !title_line.starts_with(char::is_whitespace)
                    && !title_text.trim().is_empty()
                    && uniform_punct(title_text.trim()).is_none()
                    && !close.starts_with(char::is_whitespace)
                    && uniform_punct(close_text) == Some(ch)
                    && close_text.chars().count() >= title_text.chars().count().max(3)
                {
                    entries.push(Entry::new(
                        i + 2,
                        format!("H{} {}", rst_level(ch), title_text.trim()),
                    ));
                    i += 3;
                    continue;
                }
            }
        }
        // Underline form: title line followed by a matching punctuation line.
        if uniform_punct(title.trim()).is_none() {
            if let Some(underline_raw) = lines.get(i + 1) {
                let underline = underline_raw.trim_end();
                if !underline_raw.starts_with(char::is_whitespace) {
                    if let Some(ch) = uniform_punct(underline) {
                        if underline.chars().count() >= title.trim().chars().count().max(3) {
                            entries.push(Entry::new(
                                i + 1,
                                format!("H{} {}", rst_level(ch), title.trim()),
                            ));
                            i += 2;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    ends::heading_ends(lines, &mut entries, |text| {
        text.strip_prefix('H')
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|digits| digits.parse::<usize>().ok())
            .unwrap_or(1)
    });
    entries
}

fn rst_level(ch: char) -> usize {
    RST_LEVEL_ORDER
        .find(ch)
        .map(|p| p + 1)
        .unwrap_or(RST_LEVEL_ORDER.len())
}

fn uniform_punct(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let first = chars.next()?;
    if !RST_LEVEL_ORDER.contains(first) {
        return None;
    }
    chars.all(|c| c == first).then_some(first)
}

// ---------------------------------------------------------------- AsciiDoc --

pub(crate) fn asciidoc_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut listing = false;
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.starts_with("----") && t.chars().all(|c| c == '-') {
            listing = !listing;
            continue;
        }
        if listing || t.is_empty() || t.starts_with("//") || t.starts_with("#") {
            continue;
        }
        let eq = t.chars().take_while(|c| *c == '=').count();
        if (1..=6).contains(&eq) {
            let rest = &t[eq..];
            if rest.starts_with(' ') {
                let title = rest.trim();
                if !title.is_empty() {
                    entries.push(Entry::new(i + 1, format!("{} {title}", "=".repeat(eq))));
                }
            }
        }
    }
    ends::heading_ends(lines, &mut entries, |text| {
        text.chars().take_while(|c| *c == '=').count()
    });
    entries
}

// -------------------------------------------------------------------- Org --

pub(crate) fn org_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut in_block = false;
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim_end();
        let lower = t.trim_start().to_ascii_lowercase();
        if lower.starts_with("#+begin_") {
            in_block = true;
            continue;
        }
        if lower.starts_with("#+end_") {
            in_block = false;
            continue;
        }
        if in_block || !t.starts_with('*') {
            continue;
        }
        let stars = t.chars().take_while(|c| *c == '*').count();
        let rest = &t[stars..];
        if !rest.starts_with(' ') {
            continue;
        }
        let title = rest.trim();
        if !title.is_empty() {
            entries.push(Entry::new(i + 1, format!("{} {title}", "*".repeat(stars))));
        }
    }
    ends::heading_ends(lines, &mut entries, |text| {
        text.chars().take_while(|c| *c == '*').count()
    });
    entries
}

// ------------------------------------------------------------------- LaTeX --

pub(crate) fn latex_outline(lines: &[&str]) -> Vec<Entry> {
    const CMDS: &[&str] = &[
        "part",
        "chapter",
        "section",
        "subsection",
        "subsubsection",
        "paragraph",
        "subparagraph",
    ];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim_start();
        if !t.starts_with('\\') {
            continue;
        }
        let t = &t[1..];
        for cmd in CMDS {
            let Some(rest) = t.strip_prefix(cmd) else {
                continue;
            };
            let rest = rest.strip_prefix('*').unwrap_or(rest);
            let rest = if let Some(bracket) = rest.strip_prefix('[') {
                match bracket.split_once(']') {
                    Some((_, after)) => after,
                    None => continue,
                }
            } else {
                rest
            };
            let Some(inner) = rest.strip_prefix('{') else {
                continue;
            };
            let Some(close) = inner.find('}') else {
                continue;
            };
            let title = inner[..close].trim();
            if !title.is_empty() {
                entries.push(Entry::new(i + 1, format!("\\{cmd}{{{title}}}")));
            }
            break;
        }
    }
    ends::heading_ends(lines, &mut entries, latex_level);
    entries
}

/// Sectioning level of a LaTeX heading command (`\section{...}` text form).
fn latex_level(text: &str) -> usize {
    let cmd = text
        .strip_prefix('\\')
        .and_then(|rest| rest.split('{').next())
        .unwrap_or("");
    match cmd {
        "part" => 1,
        "chapter" => 2,
        "section" => 3,
        "subsection" => 4,
        "subsubsection" => 5,
        "paragraph" => 6,
        "subparagraph" => 7,
        _ => 3,
    }
}

// -------------------------------------------------------------- HTML / XML --

pub(crate) fn html_outline(lines: &[&str]) -> Vec<Entry> {
    sgml_outline(lines, true)
}

pub(crate) fn xml_outline(lines: &[&str]) -> Vec<Entry> {
    sgml_outline(lines, false)
}

fn sgml_outline(lines: &[&str], html: bool) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut in_comment = false;
    let mut in_raw = false;
    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_comment {
                match raw[i..].find("-->") {
                    Some(pos) => {
                        i += pos + 3;
                        in_comment = false;
                    }
                    None => i = bytes.len(),
                }
                continue;
            }
            if in_raw {
                if raw[i..].starts_with("</") {
                    // fall through to parse the closing tag
                } else if let Some(pos) = raw[i..].find("</") {
                    i += pos;
                    continue;
                } else {
                    break;
                }
            }
            if bytes[i] != b'<' {
                i += 1;
                continue;
            }
            if raw[i..].starts_with("<!--") {
                in_comment = true;
                i += 4;
                continue;
            }
            if raw[i..].starts_with("<!") || raw[i..].starts_with("<?") {
                match raw[i..].find('>') {
                    Some(pos) => i += pos + 1,
                    None => i = bytes.len(),
                }
                continue;
            }
            let closing = raw[i..].starts_with("</");
            let name_start = i + if closing { 2 } else { 1 };
            let mut name_end = name_start;
            while name_end < bytes.len()
                && (bytes[name_end].is_ascii_alphanumeric()
                    || matches!(bytes[name_end], b'-' | b'_' | b':' | b'.'))
            {
                name_end += 1;
            }
            if name_end == name_start {
                i += 1;
                continue;
            }
            let tag = raw[name_start..name_end].to_ascii_lowercase();
            let mut j = name_end;
            let mut quote: Option<u8> = None;
            while j < bytes.len() {
                let b = bytes[j];
                match quote {
                    Some(q) => {
                        if b == q {
                            quote = None;
                        }
                    }
                    None => match b {
                        b'"' | b'\'' => quote = Some(b),
                        b'>' => break,
                        _ => {}
                    },
                }
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            let self_closing = bytes[j - 1] == b'/';
            let attrs = &raw[name_end..j];
            if closing {
                if tag == "script" || tag == "style" {
                    in_raw = false;
                }
                i = j + 1;
                continue;
            }
            let attr = |names: &[&str]| attr_value(attrs, names);
            let is_heading =
                html && matches!(tag.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
            if is_heading {
                let text_start = j + 1;
                let text_end = raw[text_start..]
                    .find("</")
                    .map(|p| text_start + p)
                    .unwrap_or(bytes.len());
                let title = raw[text_start..text_end].trim();
                entries.push(Entry::new(
                    line_no,
                    format!("{tag} {title}").trim_end().to_string(),
                ));
            } else if let Some(id) = attr(if html {
                &["id"]
            } else {
                &["id", "name", "x:name"]
            }) {
                let text = if html {
                    format!("{tag}#{id}")
                } else {
                    format!("{tag} {id}")
                };
                entries.push(Entry::new(line_no, text));
            }
            if html && !self_closing && (tag == "script" || tag == "style") {
                in_raw = true;
            }
            i = j + 1;
        }
    }
    entries
}

fn attr_value(attrs: &str, names: &[&str]) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        let name = attrs[start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = None;
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let value_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = Some(attrs[value_start..i].to_string());
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = Some(attrs[value_start..i].to_string());
            }
        }
        if names.contains(&name.as_str()) {
            if let Some(v) = value {
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        if i == start {
            i += 1;
        }
    }
    None
}
