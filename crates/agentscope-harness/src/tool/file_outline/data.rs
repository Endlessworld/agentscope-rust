//! Structural outlines for data/configuration and build files: JSON, YAML, TOML,
//! INI/properties, Makefiles, CMake, Dockerfiles, Terraform/HCL, and single-file
//! component formats (Vue/Svelte).

use super::brace::{brace_outline, JS_SPEC};
use super::shared::*;

// --------------------------------------------------------------------- JSON --

/// Top-level keys of a JSON document (string followed by `:` at brace depth 1).
pub(crate) fn json_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut string_text = String::new();
    let mut string_line = 0usize;
    let mut pending_key = false;
    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        for ch in raw.chars() {
            if in_string {
                if escaped {
                    escaped = false;
                    string_text.push(ch);
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                    pending_key = true;
                } else {
                    string_text.push(ch);
                }
                continue;
            }
            if pending_key {
                match ch {
                    c if c.is_whitespace() => continue,
                    ':' => {
                        if depth == 1 && !string_text.is_empty() {
                            entries.push(Entry::new(string_line, format!("key {}", string_text)));
                        }
                    }
                    '{' | '[' => depth += 1,
                    '}' | ']' => depth -= 1,
                    _ => {}
                }
                pending_key = false;
                string_text.clear();
                continue;
            }
            match ch {
                '"' => {
                    in_string = true;
                    string_text.clear();
                    string_line = line_no;
                }
                '{' | '[' => depth += 1,
                '}' | ']' => depth -= 1,
                _ => {}
            }
        }
    }
    entries
}

// --------------------------------------------------------------------- YAML --

pub(crate) fn yaml_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim_end();
        if t.is_empty()
            || raw.starts_with(char::is_whitespace)
            || t.starts_with('#')
            || t.starts_with('%')
            || t.starts_with("---")
            || t.starts_with("...")
            || t.starts_with("- ")
            || t == "-"
            || t.starts_with('[')
            || t.starts_with('{')
        {
            continue;
        }
        if let Some(colon) = yaml_key_colon(t) {
            let key = t[..colon].trim().trim_matches(|c| c == '"' || c == '\'');
            if !key.is_empty() {
                entries.push(Entry::new(i + 1, format!("key {key}")));
            }
        }
    }
    entries
}

/// Index of the `:` separating a block-mapping key on a top-level line.
fn yaml_key_colon(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut depth = 0i32;
    for (idx, ch) in text.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                ':' if depth == 0 => {
                    let next = text[idx + ch.len_utf8()..].chars().next();
                    if next.is_none_or(|c| c.is_whitespace()) {
                        return Some(idx);
                    }
                }
                _ => {}
            },
        }
    }
    None
}

// --------------------------------------------------------------------- TOML --

pub(crate) fn toml_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut seen_table = false;
    let mut multiline: Option<char> = None;
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if let Some(quote) = multiline {
            let delim = format!("{quote}{quote}{quote}");
            if t.matches(&delim).count() % 2 == 1 {
                multiline = None;
            }
            continue;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        for quote in ['"', '\''] {
            let delim = format!("{quote}{quote}{quote}");
            if t.matches(&delim).count() % 2 == 1 {
                multiline = Some(quote);
                break;
            }
        }
        if multiline.is_some() {
            continue;
        }
        if t.starts_with('[') {
            seen_table = true;
            let header = t.split('#').next().unwrap_or(t).trim();
            entries.push(Entry::new(i + 1, format!("table {header}")));
            continue;
        }
        if !seen_table && !raw.starts_with(char::is_whitespace) {
            if let Some(eq) = t.find('=') {
                let key = t[..eq].trim().trim_matches('"').trim_matches('\'');
                if !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '"' | '\''))
                {
                    entries.push(Entry::new(i + 1, format!("key {key}")));
                }
            }
        }
    }
    entries
}

// ---------------------------------------------------------- INI / properties --

pub(crate) fn ini_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') && t.len() > 2 {
            let name = t[1..t.len() - 1].trim();
            if !name.is_empty() {
                entries.push(Entry::new(i + 1, format!("section {name}")));
            }
            continue;
        }
        if let Some(pos) = t.find(|c: char| c == '=' || c == ':') {
            let key = t[..pos].trim();
            if !key.is_empty() && !key.contains(char::is_whitespace) && !key.starts_with('-') {
                entries.push(Entry::new(i + 1, format!("key {key}")));
            }
        }
    }
    entries
}

// ----------------------------------------------------------------- Makefile --

pub(crate) fn makefile_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        if raw.starts_with('\t') {
            continue;
        }
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(colon) = t.find(':') else { continue };
        let after = &t[colon..];
        if after.starts_with(":=") || after.starts_with("::=") {
            continue;
        }
        let lhs = t[..colon].trim();
        if lhs.is_empty()
            || lhs.contains(char::is_whitespace)
            || lhs.contains('=')
            || lhs.contains('$')
        {
            continue;
        }
        entries.push(Entry::new(i + 1, format!("target {lhs}")));
    }
    entries
}

// -------------------------------------------------------------------- CMake --

pub(crate) fn cmake_outline(lines: &[&str]) -> Vec<Entry> {
    const CMDS: &[&str] = &[
        "function",
        "macro",
        "project",
        "add_executable",
        "add_library",
        "add_custom_target",
    ];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(open) = t.find('(') else { continue };
        let cmd = t[..open].trim().to_ascii_lowercase();
        if !CMDS.contains(&cmd.as_str()) {
            continue;
        }
        let rest = t[open + 1..].trim_start();
        let name: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != ')' && *c != '"')
            .collect();
        if !name.is_empty() {
            entries.push(Entry::new(i + 1, format!("{cmd} {name}")));
        }
    }
    entries
}

// --------------------------------------------------------------- Dockerfile --

pub(crate) fn dockerfile_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(rest) = after_keyword_ci(t, "from") {
            let joined = rest.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut text = format!("FROM {joined}");
            if text.chars().count() > 80 {
                text = text.chars().take(80).collect();
            }
            entries.push(Entry::new(i + 1, text));
        }
    }
    entries
}

// ---------------------------------------------------------------- Terraform --

pub(crate) fn terraform_outline(lines: &[&str]) -> Vec<Entry> {
    const BLOCKS: &[&str] = &[
        "resource",
        "data",
        "variable",
        "output",
        "module",
        "provider",
        "terraform",
        "locals",
        "moved",
        "import",
        "check",
        "ephemeral",
        "removed",
    ];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with("//")
            || t.starts_with("/*")
            || t.starts_with('*')
        {
            continue;
        }
        for kw in BLOCKS {
            if let Some(rest) = after_keyword(t, kw) {
                let labels = quoted_strings(rest);
                let text = if labels.is_empty() {
                    (*kw).to_string()
                } else {
                    format!("{kw} {}", labels.join("."))
                };
                entries.push(Entry::new(i + 1, text));
                break;
            }
        }
    }
    entries
}

// ------------------------------------------------- Vue / Svelte components --

pub(crate) fn sfc_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        if raw.starts_with(char::is_whitespace) || !raw.starts_with('<') {
            i += 1;
            continue;
        }
        let trimmed = raw.trim_end();
        if !trimmed.ends_with('>') {
            i += 1;
            continue;
        }
        let inner = &trimmed[1..trimmed.len() - 1];
        let tag: String = inner
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '-')
            .collect();
        let tag = tag.to_ascii_lowercase();
        if !matches!(tag.as_str(), "template" | "script" | "style") {
            i += 1;
            continue;
        }
        let attrs = inner[tag.len()..].trim().trim_end_matches('/').trim();
        let text = if attrs.is_empty() {
            tag.clone()
        } else {
            format!("{tag} {attrs}")
        };
        entries.push(Entry::new(i + 1, text));
        if trimmed.ends_with("/>") {
            i += 1;
            continue;
        }
        let closing = format!("</{tag}>");
        let mut j = i + 1;
        while j < lines.len() && !lines[j].to_ascii_lowercase().contains(&closing) {
            j += 1;
        }
        let end = j.min(lines.len());
        if tag == "script" {
            let block = &lines[i + 1..end];
            let mut inner_entries = brace_outline(block, &JS_SPEC);
            for entry in &mut inner_entries {
                entry.line += i + 1;
            }
            entries.extend(inner_entries);
        }
        i = end.saturating_add(1).max(i + 1);
    }
    entries
}
