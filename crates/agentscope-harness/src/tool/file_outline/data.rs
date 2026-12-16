//! Structural outlines for data/configuration and build files: JSON, YAML, TOML,
//! INI/properties, Makefiles, CMake, Dockerfiles, Terraform/HCL, and single-file
//! component formats (Vue/Svelte).

use super::brace::{brace_outline, JS_SPEC};
use super::ends;
use super::shared::*;

// --------------------------------------------------------------------- JSON --

/// Top-level keys of a JSON document (string followed by `:` at brace depth 1).
///
/// A key whose value is an object or array (`{`/`[`) spans to the line where
/// that bracket closes; scalar values stay single-line.
pub(crate) fn json_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut string_text = String::new();
    let mut string_line = 0usize;
    let mut pending_key = false;
    // Top-level key whose value has not started yet (entry index).
    let mut awaiting_value: Option<usize> = None;
    // Top-level key whose `{`/`[` value is open; closes when depth drops to 1.
    let mut open_value: Option<usize> = None;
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
                            awaiting_value = Some(entries.len() - 1);
                        }
                    }
                    '{' | '[' => {
                        depth += 1;
                        if let Some(entry) = awaiting_value.take() {
                            open_value = Some(entry);
                        }
                    }
                    '}' | ']' => {
                        awaiting_value = None;
                        depth -= 1;
                        if depth == 1 {
                            if let Some(entry) = open_value.take() {
                                entries[entry].set_end(line_no);
                            }
                        }
                    }
                    _ => awaiting_value = None,
                }
                pending_key = false;
                string_text.clear();
                continue;
            }
            match ch {
                '"' => {
                    awaiting_value = None;
                    in_string = true;
                    string_text.clear();
                    string_line = line_no;
                }
                '{' | '[' => {
                    depth += 1;
                    if let Some(entry) = awaiting_value.take() {
                        open_value = Some(entry);
                    }
                }
                '}' | ']' => {
                    awaiting_value = None;
                    depth -= 1;
                    if depth == 1 {
                        if let Some(entry) = open_value.take() {
                            entries[entry].set_end(line_no);
                        }
                    }
                }
                c if c.is_whitespace() => {}
                _ => awaiting_value = None,
            }
        }
    }
    entries
}

// --------------------------------------------------------------------- YAML --

pub(crate) fn yaml_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        if let Some(key) = yaml_key_on_line(raw) {
            entries.push(Entry::new(i + 1, format!("key {key}")));
        }
    }
    for entry in entries.iter_mut() {
        let start = entry.line;
        let limit = (start + 1..=lines.len())
            .find(|&ln| yaml_is_boundary(lines[ln - 1]))
            .map_or(lines.len(), |boundary| boundary - 1);
        entry.set_end(ends::trim_blank_end(lines, start, limit));
    }
    entries
}

/// Lines the YAML outline skips: comments, directives, document markers,
/// top-level sequences and flow collections.
fn yaml_ignored_line(raw: &str) -> bool {
    let t = raw.trim_end();
    t.is_empty()
        || raw.starts_with(char::is_whitespace)
        || t.starts_with('#')
        || t.starts_with('%')
        || t.starts_with("---")
        || t.starts_with("...")
        || t.starts_with("- ")
        || t == "-"
        || t.starts_with('[')
        || t.starts_with('{')
}

/// Top-level block-mapping key on `raw`, matching the outline parser.
fn yaml_key_on_line(raw: &str) -> Option<String> {
    if yaml_ignored_line(raw) {
        return None;
    }
    let t = raw.trim_end();
    let colon = yaml_key_colon(t)?;
    let key = t[..colon].trim().trim_matches(|c| c == '"' || c == '\'');
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

/// A following top-level key or a `---` / `...` document marker ends the
/// previous key's block. Indented lines (including sequence items at column 0)
/// belong to the current block.
fn yaml_is_boundary(raw: &str) -> bool {
    if raw.starts_with(char::is_whitespace) {
        return false;
    }
    let t = raw.trim();
    if t == "---" || t == "..." {
        return true;
    }
    yaml_key_on_line(raw).is_some()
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
    let mut table_indices = Vec::new();
    let mut key_indices = Vec::new();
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
            // This line opens a multi-line string; a leading top-level key still
            // starts an entry whose value closes at the delimiter.
            if !seen_table {
                if let Some(key) = toml_top_key(raw, t) {
                    key_indices.push(entries.len());
                    entries.push(Entry::new(i + 1, format!("key {key}")));
                }
            }
            continue;
        }
        if t.starts_with('[') {
            seen_table = true;
            let header = t.split('#').next().unwrap_or(t).trim();
            table_indices.push(entries.len());
            entries.push(Entry::new(i + 1, format!("table {header}")));
            continue;
        }
        if !seen_table {
            if let Some(key) = toml_top_key(raw, t) {
                key_indices.push(entries.len());
                entries.push(Entry::new(i + 1, format!("key {key}")));
            }
        }
    }
    for (k, &idx) in table_indices.iter().enumerate() {
        let start = entries[idx].line;
        let limit = table_indices
            .get(k + 1)
            .map_or(lines.len(), |&next| entries[next].line.saturating_sub(1));
        entries[idx].set_end(ends::trim_blank_end(lines, start, limit));
    }
    for &idx in &key_indices {
        let start = entries[idx].line;
        entries[idx].set_end(toml_value_end(lines, start));
    }
    entries
}

/// Top-level TOML key on a non-indented line (character rules of the outline
/// parser).
fn toml_top_key(raw: &str, t: &str) -> Option<String> {
    if raw.starts_with(char::is_whitespace) {
        return None;
    }
    let eq = t.find('=')?;
    let key = t[..eq].trim().trim_matches('"').trim_matches('\'');
    if !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '"' | '\''))
    {
        Some(key.to_string())
    } else {
        None
    }
}

/// Closing line of a top-level TOML key's value: bracket depth (`[`/`{`) and
/// tripled-quoted strings (`"""` / `'''`) may span lines; a scalar value ends
/// on the key's own line. Comments (`#`) outside strings end the line.
fn toml_value_end(lines: &[&str], start: usize) -> usize {
    let mut depth: i32 = 0;
    let mut triple: Option<char> = None;
    let mut quote: Option<char> = None;
    for ln in start..=lines.len() {
        let raw = lines[ln - 1];
        let begin = if ln == start {
            raw.find('=').map_or(raw.len(), |eq| eq + 1)
        } else {
            0
        };
        let mut chars = raw[begin..].chars().peekable();
        while let Some(ch) = chars.next() {
            if let Some(q) = triple {
                if ch == q {
                    let mut run = 1;
                    while run < 3 && chars.peek() == Some(&q) {
                        chars.next();
                        run += 1;
                    }
                    if run == 3 {
                        triple = None;
                    }
                }
                continue;
            }
            if let Some(q) = quote {
                if ch == '\\' && q == '"' {
                    chars.next();
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '#' => break,
                '"' | '\'' => {
                    let mut run = 1;
                    while run < 3 && chars.peek() == Some(&ch) {
                        chars.next();
                        run += 1;
                    }
                    match run {
                        3 => triple = Some(ch),
                        2 => {}
                        _ => quote = Some(ch),
                    }
                }
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                _ => {}
            }
        }
        if triple.is_none() && quote.is_none() && depth <= 0 {
            return ln;
        }
    }
    lines.len().max(start)
}

// ---------------------------------------------------------- INI / properties --

pub(crate) fn ini_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut section_indices = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') && t.len() > 2 {
            let name = t[1..t.len() - 1].trim();
            if !name.is_empty() {
                section_indices.push(entries.len());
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
    for (k, &idx) in section_indices.iter().enumerate() {
        let start = entries[idx].line;
        let limit = section_indices
            .get(k + 1)
            .map_or(lines.len(), |&next| entries[next].line.saturating_sub(1));
        entries[idx].set_end(ends::trim_blank_end(lines, start, limit));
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
        let start = i + 1;
        let mut entry = Entry::new(start, format!("target {lhs}"));
        entry.set_end(makefile_target_end(lines, start));
        entries.push(entry);
    }
    entries
}

/// Last line of a target's recipe / continuation block: scan down while lines
/// are blank, comments, tab-indented recipes, or follow a trailing `\`.
fn makefile_target_end(lines: &[&str], start: usize) -> usize {
    let mut limit = lines.len();
    for ln in start + 1..=lines.len() {
        let raw = lines[ln - 1];
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || raw.starts_with('\t') {
            continue;
        }
        if lines[ln - 2].trim_end().ends_with('\\') {
            continue;
        }
        limit = ln - 1;
        break;
    }
    ends::trim_blank_end(lines, start, limit)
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
            let start = i + 1;
            let end = if matches!(cmd.as_str(), "function" | "macro") {
                cmake_block_end(lines, start)
            } else {
                cmake_call_end(lines, start)
            };
            let mut entry = Entry::new(start, format!("{cmd} {name}"));
            entry.set_end(end);
            entries.push(entry);
        }
    }
    entries
}

/// Matching `endfunction` / `endmacro`: counts nested `function` / `macro`
/// command words (case-insensitive) from the first `(` on each line.
fn cmake_block_end(lines: &[&str], start: usize) -> usize {
    let mut depth: i32 = 0;
    for ln in start..=lines.len() {
        let t = lines[ln - 1].trim();
        let Some(open) = t.find('(') else { continue };
        let cmd = t[..open].trim().to_ascii_lowercase();
        match cmd.as_str() {
            "function" | "macro" => depth += 1,
            "endfunction" | "endmacro" => depth -= 1,
            _ => {}
        }
        if depth <= 0 {
            return ln;
        }
    }
    start
}

/// Line where a command invocation's `(` / `)` balance first returns to zero,
/// skipping double-quoted strings.
fn cmake_call_end(lines: &[&str], start: usize) -> usize {
    let mut depth: i32 = 0;
    let mut quote = false;
    for ln in start..=lines.len() {
        for ch in lines[ln - 1].chars() {
            if quote {
                if ch == '"' {
                    quote = false;
                }
                continue;
            }
            match ch {
                '"' => quote = true,
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        }
        if depth <= 0 {
            return ln;
        }
    }
    start
}

// --------------------------------------------------------------- Dockerfile --

pub(crate) fn dockerfile_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        if let Some(text) = dockerfile_stage_text(raw) {
            entries.push(Entry::new(i + 1, text));
        }
    }
    for entry in entries.iter_mut() {
        let start = entry.line;
        let limit = (start + 1..=lines.len())
            .find(|&ln| dockerfile_stage_text(lines[ln - 1]).is_some())
            .map_or(lines.len(), |boundary| boundary - 1);
        entry.set_end(ends::trim_blank_end(lines, start, limit));
    }
    entries
}

/// `FROM ...` stage header line, as the parser formats it.
fn dockerfile_stage_text(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.starts_with('#') {
        return None;
    }
    let rest = after_keyword_ci(t, "from")?;
    let joined = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text = format!("FROM {joined}");
    if text.chars().count() > 80 {
        text = text.chars().take(80).collect();
    }
    Some(text)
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
    let masked = ends::mask(lines, &ends::LEX_HCL);
    ends::brace_ends(lines, &masked, &mut entries, false);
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
        let block_idx = entries.len();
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
        let close_line = (j + 1).min(lines.len());
        entries[block_idx].set_end(close_line);
        if tag == "script" {
            let block = &lines[i + 1..end];
            let mut inner_entries = brace_outline(block, &JS_SPEC);
            for entry in &mut inner_entries {
                entry.line += i + 1;
                let shifted_end = entry.end + i + 1;
                entry.set_end(shifted_end);
            }
            entries.extend(inner_entries);
        }
        i = end.saturating_add(1).max(i + 1);
    }
    entries
}
