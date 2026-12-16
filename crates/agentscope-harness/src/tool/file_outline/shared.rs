//! Shared types and token helpers for the outline parsers.

/// One outline entry: 1-based inclusive start/end lines and its rendered text.
///
/// `end` defaults to `line` for single-line declarations; the `ends` helpers
/// raise it for multi-line bodies so the outline can print `Lstart-end: text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) line: usize,
    pub(crate) end: usize,
    pub(crate) text: String,
}

impl Entry {
    pub(crate) fn new(line: usize, text: impl Into<String>) -> Self {
        Self {
            line,
            end: line,
            text: text.into(),
        }
    }

    /// Raises the closing line, never below the starting line.
    pub(crate) fn set_end(&mut self, end: usize) {
        self.end = end.max(self.line);
    }
}

/// Parser over a file's lines (newlines already stripped).
pub(crate) type OutlineFn = fn(&[&str]) -> Vec<Entry>;

/// Extracts one identifier from the start of `rest` (leading whitespace skipped).
/// `extra` lists identifier characters beyond alphanumerics and `_`.
pub(crate) fn take_ident_extra(rest: &str, extra: &str) -> String {
    rest.trim_start()
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || extra.contains(*c))
        .collect()
}

/// Extracts a plain identifier from the start of `rest`.
pub(crate) fn take_ident(rest: &str) -> String {
    take_ident_extra(rest, "")
}

/// Returns the remainder after `kw` standing on its own (not the prefix of a longer
/// identifier).
pub(crate) fn after_keyword<'a>(text: &'a str, kw: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(kw)?;
    if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        None
    } else {
        Some(rest.trim_start())
    }
}

/// Case-insensitive [`after_keyword`]; `kw` must be ASCII.
pub(crate) fn after_keyword_ci<'a>(text: &'a str, kw: &str) -> Option<&'a str> {
    let head = text.get(..kw.len())?;
    if !head.eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = text.get(kw.len()..)?;
    if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        None
    } else {
        Some(rest.trim_start())
    }
}

/// Strips leading modifier words (each followed by whitespace) repeatedly.
pub(crate) fn strip_modifiers<'a>(mut text: &'a str, modifiers: &[&str]) -> &'a str {
    loop {
        let trimmed = text.trim_start();
        let end = trimmed
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(trimmed.len());
        let word = &trimmed[..end];
        if modifiers.contains(&word) && trimmed[end..].starts_with(char::is_whitespace) {
            text = &trimmed[end..];
        } else {
            return trimmed;
        }
    }
}

/// Case-insensitive [`strip_modifiers`].
pub(crate) fn strip_modifiers_ci<'a>(mut text: &'a str, modifiers: &[&str]) -> &'a str {
    loop {
        let trimmed = text.trim_start();
        let end = trimmed
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(trimmed.len());
        let word = &trimmed[..end];
        if modifiers.iter().any(|m| word.eq_ignore_ascii_case(m))
            && trimmed[end..].starts_with(char::is_whitespace)
        {
            text = &trimmed[end..];
        } else {
            return trimmed;
        }
    }
}

/// First double-quoted string after the start of `text`.
pub(crate) fn first_quoted(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let mut started = false;
    let mut out = String::new();
    for ch in chars.by_ref() {
        if ch == '"' {
            if !started {
                started = true;
            } else {
                return Some(out);
            }
        } else if started {
            out.push(ch);
        }
    }
    None
}

/// All double-quoted strings inside `text`, in order.
pub(crate) fn quoted_strings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for ch in text.chars() {
        match &mut current {
            Some(buf) => {
                if ch == '"' {
                    out.push(std::mem::take(buf));
                    current = None;
                } else {
                    buf.push(ch);
                }
            }
            None => {
                if ch == '"' {
                    current = Some(String::new());
                }
            }
        }
    }
    out
}

/// First word (identifier chars) at the start of `text`.
pub(crate) fn first_word(text: &str) -> &str {
    let end = text
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(text.len());
    &text[..end]
}

/// Predicate used by line scanners: lines that are blank or start with a comment.
pub(crate) fn is_comment_or_blank(trimmed: &str, comments: &[&str]) -> bool {
    trimmed.is_empty() || comments.iter().any(|c| trimmed.starts_with(c))
}
