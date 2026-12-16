//! End-line (range) completion for outline entries.
//!
//! Parsers emit entries with a 1-based start line; the helpers here raise
//! [`Entry::end`] for multi-line declarations so `render` prints `Lstart-end`.
//! Everything stays pure text: [`mask`] blanks comments/strings so bracket or
//! keyword scanners only see code.

use super::shared::*;

// -------------------------------------------------------------------- Lexing --

/// Quote/comment conventions of a language for [`mask`].
#[derive(Clone, Copy)]
pub(crate) struct LexSpec {
    pub(crate) line_comments: &'static [&'static str],
    /// `#`-style comments only start at a word boundary (shell, Tcl).
    pub(crate) hash_boundary: bool,
    pub(crate) blocks: &'static [(&'static str, &'static str)],
    pub(crate) nested_blocks: bool,
    pub(crate) double_quote: bool,
    pub(crate) single_quote: bool,
    /// Single-quoted literals may span lines.
    pub(crate) single_multiline: bool,
    /// `'` after an identifier/closing bracket is an operator (transpose), not a
    /// string start (MATLAB, Julia).
    pub(crate) single_transpose: bool,
    pub(crate) backtick: bool,
    pub(crate) triple_quote: bool,
    pub(crate) heredoc: bool,
    pub(crate) dollar_quotes: bool,
    pub(crate) escapes: bool,
    /// A doubled quote (`""` / `''`) escapes the quote inside a literal.
    pub(crate) doubled: bool,
    pub(crate) apostrophe_comment: bool,
    /// Lines starting with `\\` are literal text (Zig multiline strings).
    pub(crate) zig_multiline: bool,
}

impl LexSpec {
    pub(crate) const fn bare() -> Self {
        Self {
            line_comments: &[],
            hash_boundary: false,
            blocks: &[],
            nested_blocks: false,
            double_quote: false,
            single_quote: false,
            single_multiline: false,
            single_transpose: false,
            backtick: false,
            triple_quote: false,
            heredoc: false,
            dollar_quotes: false,
            escapes: false,
            doubled: false,
            apostrophe_comment: false,
            zig_multiline: false,
        }
    }

    /// `//` line comments, `/* */` block comments, `"`/`'` literals, `\` escapes.
    pub(crate) const fn c_like() -> Self {
        Self::bare()
            .with_line_comments(&["//"])
            .with_blocks(&[("/*", "*/")])
            .with_double()
            .with_single()
            .with_escapes()
    }

    pub(crate) const fn with_line_comments(mut self, tokens: &'static [&'static str]) -> Self {
        self.line_comments = tokens;
        self
    }
    pub(crate) const fn with_blocks(
        mut self,
        blocks: &'static [(&'static str, &'static str)],
    ) -> Self {
        self.blocks = blocks;
        self
    }
    pub(crate) const fn with_nested_blocks(mut self) -> Self {
        self.nested_blocks = true;
        self
    }
    pub(crate) const fn with_hash_boundary(mut self) -> Self {
        self.hash_boundary = true;
        self
    }
    pub(crate) const fn with_double(mut self) -> Self {
        self.double_quote = true;
        self
    }
    pub(crate) const fn with_single(mut self) -> Self {
        self.single_quote = true;
        self
    }
    pub(crate) const fn with_single_multiline(mut self) -> Self {
        self.single_multiline = true;
        self
    }
    pub(crate) const fn with_single_transpose(mut self) -> Self {
        self.single_transpose = true;
        self
    }
    pub(crate) const fn with_backtick(mut self) -> Self {
        self.backtick = true;
        self
    }
    pub(crate) const fn with_triple(mut self) -> Self {
        self.triple_quote = true;
        self
    }
    pub(crate) const fn with_heredoc(mut self) -> Self {
        self.heredoc = true;
        self
    }
    pub(crate) const fn with_dollar_quotes(mut self) -> Self {
        self.dollar_quotes = true;
        self
    }
    pub(crate) const fn with_escapes(mut self) -> Self {
        self.escapes = true;
        self
    }
    pub(crate) const fn with_doubled(mut self) -> Self {
        self.doubled = true;
        self
    }
    pub(crate) const fn with_apostrophe_comment(mut self) -> Self {
        self.apostrophe_comment = true;
        self
    }
    pub(crate) const fn with_zig_multiline(mut self) -> Self {
        self.zig_multiline = true;
        self
    }
}

// Presets shared with the language parsers.
pub(crate) const LEX_C: LexSpec = LexSpec::c_like();
pub(crate) const LEX_JAVA: LexSpec = LexSpec::c_like().with_triple();
pub(crate) const LEX_CSHARP: LexSpec = LexSpec::c_like().with_triple();
pub(crate) const LEX_KOTLIN: LexSpec = LexSpec::c_like().with_triple().with_backtick();
pub(crate) const LEX_SWIFT: LexSpec = LexSpec::c_like().with_triple();
pub(crate) const LEX_SCALA: LexSpec = LexSpec::c_like().with_triple().with_backtick();
pub(crate) const LEX_GROOVY: LexSpec = LexSpec::c_like().with_triple();
pub(crate) const LEX_DART: LexSpec = LexSpec::c_like().with_triple();
pub(crate) const LEX_D: LexSpec = LexSpec::c_like().with_backtick();
pub(crate) const LEX_HAXE: LexSpec = LexSpec::c_like();
pub(crate) const LEX_PHP: LexSpec = LexSpec::c_like()
    .with_line_comments(&["//", "#"])
    .with_backtick();
pub(crate) const LEX_JS: LexSpec = LexSpec::c_like().with_backtick();
pub(crate) const LEX_PROTO: LexSpec = LexSpec::c_like();
pub(crate) const LEX_SOLIDITY: LexSpec = LexSpec::c_like();
pub(crate) const LEX_THRIFT: LexSpec = LexSpec::c_like();
pub(crate) const LEX_WGSL: LexSpec = LexSpec::c_like();
pub(crate) const LEX_GO: LexSpec = LexSpec::c_like().with_backtick();
pub(crate) const LEX_ZIG: LexSpec = LexSpec::bare()
    .with_line_comments(&["//"])
    .with_double()
    .with_single()
    .with_escapes()
    .with_zig_multiline();
pub(crate) const LEX_GRAPHQL: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_double()
    .with_triple()
    .with_escapes();

pub(crate) const LEX_SHELL: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_hash_boundary()
    .with_double()
    .with_single()
    .with_single_multiline()
    .with_backtick()
    .with_escapes();
pub(crate) const LEX_POWERSHELL: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_hash_boundary()
    .with_double()
    .with_single()
    .with_single_multiline();
pub(crate) const LEX_PERL: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_double()
    .with_single()
    .with_single_multiline()
    .with_backtick()
    .with_escapes();
pub(crate) const LEX_TCL: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_hash_boundary()
    .with_double()
    .with_escapes();
pub(crate) const LEX_AWK: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_double()
    .with_escapes();
pub(crate) const LEX_HCL: LexSpec = LexSpec::c_like()
    .with_line_comments(&["#", "//"])
    .with_heredoc();

pub(crate) const LEX_PYTHON: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_double()
    .with_single()
    .with_triple()
    .with_escapes();
pub(crate) const LEX_RUBY: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_double()
    .with_single()
    .with_single_multiline()
    .with_backtick()
    .with_escapes();
pub(crate) const LEX_ELIXIR: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_double()
    .with_single()
    .with_single_multiline()
    .with_triple()
    .with_escapes();
pub(crate) const LEX_JULIA: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_blocks(&[("#=", "=#")])
    .with_nested_blocks()
    .with_double()
    .with_single()
    .with_single_transpose()
    .with_backtick()
    .with_triple()
    .with_escapes();

pub(crate) const LEX_VB: LexSpec = LexSpec::bare()
    .with_apostrophe_comment()
    .with_double()
    .with_doubled();
pub(crate) const LEX_FORTRAN: LexSpec = LexSpec::bare()
    .with_line_comments(&["!"])
    .with_double()
    .with_single()
    .with_doubled();
pub(crate) const LEX_VERILOG: LexSpec = LexSpec::c_like();
pub(crate) const LEX_VHDL: LexSpec = LexSpec::bare()
    .with_line_comments(&["--"])
    .with_blocks(&[("/*", "*/")])
    .with_double()
    .with_doubled();
pub(crate) const LEX_SQL: LexSpec = LexSpec::bare()
    .with_line_comments(&["--"])
    .with_blocks(&[("/*", "*/")])
    .with_double()
    .with_single()
    .with_single_multiline()
    .with_doubled()
    .with_dollar_quotes();
pub(crate) const LEX_PASCAL: LexSpec = LexSpec::bare()
    .with_line_comments(&["//"])
    .with_blocks(&[("{", "}"), ("(*", "*)")])
    .with_single()
    .with_doubled();
pub(crate) const LEX_HASKELL: LexSpec = LexSpec::bare()
    .with_line_comments(&["--"])
    .with_blocks(&[("{-", "-}")])
    .with_nested_blocks()
    .with_double()
    .with_single()
    .with_escapes();
pub(crate) const LEX_OCAML: LexSpec = LexSpec::bare()
    .with_blocks(&[("(*", "*)")])
    .with_nested_blocks()
    .with_double()
    .with_single()
    .with_escapes();
pub(crate) const LEX_FSHARP: LexSpec = LexSpec::bare()
    .with_line_comments(&["//"])
    .with_blocks(&[("(*", "*)")])
    .with_nested_blocks()
    .with_double()
    .with_single()
    .with_triple()
    .with_escapes();
pub(crate) const LEX_LISP: LexSpec = LexSpec::bare()
    .with_line_comments(&[";"])
    .with_blocks(&[("#|", "|#")])
    .with_nested_blocks()
    .with_double()
    .with_escapes();
pub(crate) const LEX_ERLANG: LexSpec = LexSpec::bare()
    .with_line_comments(&["%"])
    .with_double()
    .with_single()
    .with_escapes();
pub(crate) const LEX_R: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_double()
    .with_single()
    .with_single_transpose()
    .with_escapes();
pub(crate) const LEX_NIM: LexSpec = LexSpec::bare()
    .with_line_comments(&["#"])
    .with_blocks(&[("#[", "]#")])
    .with_nested_blocks()
    .with_double()
    .with_single()
    .with_triple()
    .with_escapes();
pub(crate) const LEX_OBJC: LexSpec = LexSpec::c_like();
pub(crate) const LEX_MATLAB: LexSpec = LexSpec::bare()
    .with_line_comments(&["%"])
    .with_double()
    .with_single()
    .with_single_transpose()
    .with_escapes();

/// Scans a quoted literal starting at `rest` (which begins with `quote`).
/// Returns `(consumed_bytes, closed_on_this_line)`.
fn scan_quote(rest: &str, quote: char, escapes: bool, doubled: bool) -> (usize, bool) {
    let mut chars = rest.char_indices();
    chars.next(); // opening quote
    while let Some((idx, ch)) = chars.next() {
        if escapes && ch == '\\' {
            let _ = chars.next();
            continue;
        }
        if ch == quote {
            if doubled && rest[idx + ch.len_utf8()..].starts_with(quote) {
                let _ = chars.next();
                continue;
            }
            return (idx + ch.len_utf8(), true);
        }
    }
    (rest.len(), false)
}

/// HCL heredoc opener `<<TAG` / `<<-TAG`: returns `(tag, consumed_bytes)`.
fn heredoc_tag(rest: &str) -> Option<(String, usize)> {
    let after = rest.strip_prefix("<<")?;
    let after = after.strip_prefix('-').unwrap_or(after).trim_start();
    let end = after
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(after.len());
    let tag = &after[..end];
    if tag.is_empty() || !tag.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let consumed = rest.len() - after.len() + end;
    Some((tag.to_string(), consumed))
}

/// PostgreSQL dollar-quote opener `$tag$`: returns `(delimiter, consumed_bytes)`.
fn dollar_tag(rest: &str) -> Option<(String, usize)> {
    let after = rest.strip_prefix('$')?;
    let end = after
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    if after[end..].starts_with('$') {
        let used = 1 + end + 1;
        Some((rest[..used].to_string(), used))
    } else {
        None
    }
}

/// Replaces comments and string/char literal contents with spaces so scanners
/// only see structural code. Line count and order are preserved.
pub(crate) fn mask(lines: &[&str], lex: &LexSpec) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut block: Option<(&'static str, &'static str, usize)> = None;
    let mut triple: Option<&'static str> = None;
    let mut backtick = false;
    let mut single_open = false;
    let mut heredoc: Option<String> = None;
    let mut dollar: Option<String> = None;

    for line in lines {
        let mut masked = String::new();
        if let Some(tag) = &heredoc {
            if line.trim() == tag {
                heredoc = None;
            }
            out.push(String::new());
            continue;
        }
        if lex.zig_multiline && line.trim_start().starts_with("\\\\") {
            out.push(String::new());
            continue;
        }
        let mut i = 0usize;
        while i < line.len() {
            let rest = &line[i..];
            // --- multi-line states first ---
            if let Some(delim) = dollar.clone() {
                if let Some(pos) = rest.find(delim.as_str()) {
                    i += pos + delim.len();
                    dollar = None;
                } else {
                    i = line.len();
                }
                masked.push(' ');
                continue;
            }
            if let Some(delim) = triple {
                if let Some(pos) = rest.find(delim) {
                    i += pos + delim.len();
                    triple = None;
                } else {
                    i = line.len();
                }
                masked.push(' ');
                continue;
            }
            if single_open {
                let ch = rest.chars().next().unwrap();
                let n = ch.len_utf8();
                if lex.escapes && ch == '\\' {
                    let extra = rest[n..].chars().next().map(|c| c.len_utf8()).unwrap_or(0);
                    i += n + extra;
                    masked.push(' ');
                    continue;
                }
                if ch == '\'' {
                    if lex.doubled && rest[n..].starts_with('\'') {
                        i += n + 1;
                        masked.push(' ');
                        continue;
                    }
                    single_open = false;
                }
                i += n;
                masked.push(' ');
                continue;
            }
            if backtick {
                let ch = rest.chars().next().unwrap();
                let n = ch.len_utf8();
                if lex.escapes && ch == '\\' {
                    let extra = rest[n..].chars().next().map(|c| c.len_utf8()).unwrap_or(0);
                    i += n + extra;
                    masked.push(' ');
                    continue;
                }
                if ch == '`' {
                    backtick = false;
                }
                i += n;
                masked.push(' ');
                continue;
            }
            if let Some((open, close, depth)) = block.as_mut() {
                if rest.starts_with(*close) {
                    *depth -= 1;
                    let done = *depth == 0;
                    i += close.len();
                    masked.push(' ');
                    if done {
                        block = None;
                    }
                    continue;
                }
                if lex.nested_blocks && rest.starts_with(*open) {
                    *depth += 1;
                    i += open.len();
                    masked.push(' ');
                    continue;
                }
                let ch = rest.chars().next().unwrap();
                i += ch.len_utf8();
                masked.push(' ');
                continue;
            }
            // --- block comment starts (before line comments: `#=` vs `#`) ---
            let mut started_block = false;
            for &(open, close) in lex.blocks {
                if rest.starts_with(open) {
                    block = Some((open, close, 1));
                    i += open.len();
                    masked.push(' ');
                    started_block = true;
                    break;
                }
            }
            if started_block {
                continue;
            }
            // --- line comments ---
            let mut comment = false;
            for &tok in lex.line_comments {
                if !rest.starts_with(tok) {
                    continue;
                }
                if lex.hash_boundary && tok.starts_with('#') {
                    let prev = line[..i].chars().next_back();
                    if prev.is_some_and(|c| !c.is_whitespace() && c != ';') {
                        continue;
                    }
                }
                comment = true;
                break;
            }
            if comment {
                i = line.len();
                masked.push(' ');
                continue;
            }
            if lex.apostrophe_comment && rest.starts_with('\'') {
                i = line.len();
                masked.push(' ');
                continue;
            }
            if lex.heredoc && rest.starts_with("<<") {
                if let Some((tag, used)) = heredoc_tag(rest) {
                    heredoc = Some(tag);
                    i += used;
                    masked.push(' ');
                    continue;
                }
            }
            if lex.dollar_quotes && rest.starts_with('$') {
                if let Some((delim, used)) = dollar_tag(rest) {
                    let after = &rest[used..];
                    if let Some(pos) = after.find(delim.as_str()) {
                        i += used + pos + delim.len();
                    } else {
                        dollar = Some(delim);
                        i = line.len();
                    }
                    masked.push(' ');
                    continue;
                }
            }
            if lex.triple_quote && (rest.starts_with("\"\"\"") || rest.starts_with("'''")) {
                let delim = if rest.starts_with("\"\"\"") {
                    "\"\"\""
                } else {
                    "'''"
                };
                let after = &rest[3..];
                if let Some(pos) = after.find(delim) {
                    i += 3 + pos + 3;
                } else {
                    triple = Some(delim);
                    i = line.len();
                }
                masked.push(' ');
                continue;
            }
            if lex.double_quote && rest.starts_with('"') {
                let (used, closed) = scan_quote(rest, '"', lex.escapes, lex.doubled);
                i += used;
                mask_span(&line[i - used..i], &mut masked);
                if !closed {
                    i = line.len();
                }
                continue;
            }
            if lex.single_quote && rest.starts_with('\'') {
                let prev = line[..i].chars().next_back();
                let transpose = lex.single_transpose
                    && prev.is_some_and(|c| {
                        c.is_alphanumeric() || matches!(c, '_' | ')' | ']' | '}' | '\'' | '.')
                    });
                if transpose {
                    masked.push('\'');
                    i += 1;
                    continue;
                }
                let (used, closed) = scan_quote(rest, '\'', lex.escapes, lex.doubled);
                if closed {
                    i += used;
                    mask_span(&line[i - used..i], &mut masked);
                } else if lex.single_multiline {
                    single_open = true;
                    i = line.len();
                    masked.push(' ');
                } else {
                    masked.push('\'');
                    i += 1;
                }
                continue;
            }
            if lex.backtick && rest.starts_with('`') {
                let (used, closed) = scan_quote(rest, '`', lex.escapes, false);
                if closed {
                    i += used;
                    mask_span(&line[i - used..i], &mut masked);
                } else {
                    backtick = true;
                    i = line.len();
                    masked.push(' ');
                }
                continue;
            }
            let ch = rest.chars().next().unwrap();
            masked.push(ch);
            i += ch.len_utf8();
        }
        out.push(masked);
    }
    out
}

/// Pushes one space per char of a masked span so word boundaries survive.
fn mask_span(span: &str, masked: &mut String) {
    for _ in span.chars() {
        masked.push(' ');
    }
}

// ----------------------------------------------------------------- Rust lex --

/// Masks Rust comments, string/byte/raw literals and char literals, keeping
/// lifetimes (`'a`, `'_`, `'static`) and loop labels as code.
pub(crate) fn mask_rust(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut block = 0usize;
    let mut in_string = false;
    let mut raw: Option<usize> = None;
    for line in lines {
        let mut masked = String::new();
        let mut i = 0usize;
        while i < line.len() {
            let rest = &line[i..];
            if let Some(hashes) = raw {
                let closing = format!("\"{}", "#".repeat(hashes));
                if let Some(pos) = rest.find(&closing) {
                    i += pos + closing.len();
                    raw = None;
                } else {
                    i = line.len();
                }
                masked.push(' ');
                continue;
            }
            if block > 0 {
                if rest.starts_with("/*") {
                    block += 1;
                    i += 2;
                } else if rest.starts_with("*/") {
                    block -= 1;
                    i += 2;
                } else {
                    i += rest.chars().next().unwrap().len_utf8();
                }
                masked.push(' ');
                continue;
            }
            if in_string {
                let ch = rest.chars().next().unwrap();
                if ch == '\\' {
                    let mut it = rest.chars();
                    it.next();
                    let skip = 1 + it.next().map(|c| c.len_utf8()).unwrap_or(0);
                    i += skip;
                    masked.push(' ');
                    continue;
                }
                if ch == '"' {
                    in_string = false;
                }
                i += ch.len_utf8();
                masked.push(' ');
                continue;
            }
            if rest.starts_with("//") {
                i = line.len();
                masked.push(' ');
                continue;
            }
            if rest.starts_with("/*") {
                block = 1;
                i += 2;
                masked.push(' ');
                continue;
            }
            if let Some((hashes, used)) = raw_string_start(rest, &line[..i]) {
                let closing = format!("\"{}", "#".repeat(hashes));
                let after = &rest[used..];
                if let Some(pos) = after.find(&closing) {
                    i += used + pos + closing.len();
                } else {
                    raw = Some(hashes);
                    i = line.len();
                }
                masked.push(' ');
                continue;
            }
            if rest.starts_with('"') {
                in_string = true;
                i += 1;
                masked.push(' ');
                continue;
            }
            if rest.starts_with('\'') {
                if let Some(used) = rust_char_literal_len(rest) {
                    i += used;
                    mask_span(&line[i - used..i], &mut masked);
                    continue;
                }
                masked.push('\'');
                i += 1;
                continue;
            }
            let ch = rest.chars().next().unwrap();
            masked.push(ch);
            i += ch.len_utf8();
        }
        out.push(masked);
    }
    out
}

/// `r"..."`, `r#"..."#`, `b"..."`, `br#"..."#`, `cr"..."` opener.
fn raw_string_start(rest: &str, before: &str) -> Option<(usize, usize)> {
    if before
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut k = 0usize;
    if matches!(bytes.first(), Some(b'b') | Some(b'c')) {
        if bytes.get(1) == Some(&b'r') {
            k = 1;
        } else {
            return None;
        }
    }
    if bytes.get(k) != Some(&b'r') {
        return None;
    }
    k += 1;
    let mut hashes = 0usize;
    while bytes.get(k) == Some(&b'#') {
        hashes += 1;
        k += 1;
    }
    (bytes.get(k) == Some(&b'"')).then_some((hashes, k + 1))
}

/// Byte length of a Rust char literal starting at `rest` (`'x'`, `'\n'`, ...),
/// or `None` when `'` introduces a lifetime/label instead.
fn rust_char_literal_len(rest: &str) -> Option<usize> {
    let mut it = rest.char_indices();
    it.next()?; // '
    let (_, c1) = it.next()?;
    if c1 == '\n' || c1 == '\r' {
        return None;
    }
    if c1 == '\\' {
        let mut steps = 0;
        while let Some((idx, ch)) = it.next() {
            steps += 1;
            if steps > 14 {
                return None;
            }
            if ch == '\\' {
                let _ = it.next();
                continue;
            }
            if ch == '\'' {
                return Some(idx + 1);
            }
        }
        return None;
    }
    let (idx, ch) = it.next()?;
    (ch == '\'').then_some(idx + 1)
}

// ------------------------------------------------------------------ Lua lex --

/// Masks Lua `--` comments, `--[[ ]]` block comments, `[[ ]]` long strings and
/// quoted strings (with `\` escapes).
pub(crate) fn mask_lua(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut long_close: Option<String> = None;
    let mut in_comment = false;
    for line in lines {
        let mut masked = String::new();
        let mut i = 0usize;
        while i < line.len() {
            let rest = &line[i..];
            if let Some(close) = long_close.clone() {
                if let Some(pos) = rest.find(close.as_str()) {
                    i += pos + close.len();
                    long_close = None;
                    in_comment = false;
                } else {
                    i = line.len();
                }
                masked.push(' ');
                continue;
            }
            if in_comment {
                i = line.len();
                masked.push(' ');
                continue;
            }
            if rest.starts_with("--") {
                if let Some((open_len, close)) = lua_long_open(&rest[2..]) {
                    i += 2 + open_len;
                    long_close = Some(close);
                    masked.push(' ');
                    continue;
                }
                i = line.len();
                masked.push(' ');
                continue;
            }
            if let Some((open_len, close)) = lua_long_open(rest) {
                i += open_len;
                long_close = Some(close);
                masked.push(' ');
                continue;
            }
            if rest.starts_with('"') || rest.starts_with('\'') {
                let quote = rest.chars().next().unwrap();
                let (used, _closed) = scan_quote(rest, quote, true, false);
                i += used;
                mask_span(&line[i - used..i], &mut masked);
                continue;
            }
            let ch = rest.chars().next().unwrap();
            masked.push(ch);
            i += ch.len_utf8();
        }
        out.push(masked);
    }
    out
}

/// Lua long bracket opener `[=*[`: returns `(opener_len, closer)`.
fn lua_long_open(rest: &str) -> Option<(usize, String)> {
    let after = rest.strip_prefix('[')?;
    let eq = after.chars().take_while(|c| *c == '=').count();
    let after = &after[eq..];
    if !after.starts_with('[') {
        return None;
    }
    let closer = format!("]{}]", "=".repeat(eq));
    Some((1 + eq + 1, closer))
}

// ------------------------------------------------------------------ Tokens --

/// One identifier-sized word found in masked code.
#[derive(Debug, Clone)]
pub(crate) struct Word<'a> {
    pub(crate) text: &'a str,
    /// Non-whitespace character immediately before this word; `'\0'` at start.
    pub(crate) prev: char,
    /// Last word before this word (cleared by punctuation); `""` if none.
    pub(crate) prev_word: &'a str,
    /// First character right after the word.
    pub(crate) next: char,
    /// Bracket depth (round/square/curly) at this word; 0 is top level.
    pub(crate) bracket: i32,
}

/// Tokenizes ASCII identifiers in one masked line while advancing `bracket`.
pub(crate) fn scan_words<'a>(code: &'a str, bracket: &mut i32) -> Vec<Word<'a>> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = code.char_indices().collect();
    let mut prev = '\0';
    let mut prev_word: &'a str = "";
    let mut k = 0usize;
    while k < chars.len() {
        let (byte, ch) = chars[k];
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = byte;
            let mut e = k;
            while e < chars.len() && (chars[e].1.is_ascii_alphanumeric() || chars[e].1 == '_') {
                e += 1;
            }
            let end_byte = if e < chars.len() {
                chars[e].0
            } else {
                code.len()
            };
            let text = &code[start..end_byte];
            let next = code[end_byte..].chars().next().unwrap_or('\0');
            out.push(Word {
                text,
                prev,
                prev_word,
                next,
                bracket: *bracket,
            });
            prev = text.chars().last().unwrap_or('\0');
            prev_word = text;
            k = e;
        } else {
            match ch {
                '(' | '[' | '{' => *bracket += 1,
                ')' | ']' | '}' => *bracket = (*bracket - 1).max(0),
                _ => {}
            }
            if !ch.is_whitespace() {
                prev = ch;
                prev_word = "";
            }
            k += 1;
        }
    }
    out
}

/// Case-insensitive ASCII check for a keyword list.
pub(crate) fn is_one_of(word: &str, list: &[&str]) -> bool {
    list.iter().any(|w| word.eq_ignore_ascii_case(w))
}

// --------------------------------------------------------------- Ranges --

/// 1-based end line clamped to `start..=lines.len()` and trimmed of trailing
/// blank lines (comment-only trailing lines stay part of the block).
pub(crate) fn trim_blank_end(lines: &[&str], start: usize, end: usize) -> usize {
    let mut e = end.min(lines.len()).max(start);
    while e > start && lines[e - 1].trim().is_empty() {
        e -= 1;
    }
    e
}

/// Leading indentation width, counting a tab as 4 columns.
pub(crate) fn indent_width(line: &str) -> usize {
    line.chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

/// Heading sections (markdown, RST, AsciiDoc, Org, LaTeX): an entry lasts until
/// the next heading of the same or a higher level, minus trailing blank lines.
pub(crate) fn heading_ends(
    lines: &[&str],
    entries: &mut [Entry],
    level_of: impl Fn(&str) -> usize,
) {
    let levels: Vec<usize> = entries.iter().map(|e| level_of(&e.text)).collect();
    for i in 0..entries.len() {
        let level = levels[i];
        let next = (i + 1..entries.len()).find(|&j| levels[j] <= level);
        let end = match next {
            Some(j) => trim_blank_end(lines, entries[i].line, entries[j].line.saturating_sub(1)),
            None => trim_blank_end(lines, entries[i].line, lines.len()),
        };
        entries[i].set_end(end);
    }
}

/// Indentation blocks (Python, Nim, YAML, Haskell/OCaml/F# top level): an entry
/// lasts until the next non-empty code line at the same or a shallower indent.
/// Bracket-opening lines continue the header even at shallow indent.
/// With `dash_continuation`, shallow lines starting with `-` belong to the block
/// (YAML sequences at column 0).
pub(crate) fn indent_ends(
    lines: &[&str],
    masked: &[String],
    entries: &mut [Entry],
    dash_continuation: bool,
) {
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let start_indent = indent_width(lines[start - 1]);
        let mut bracket: i32 = 0;
        for ch in masked[start - 1].chars() {
            match ch {
                '(' | '[' | '{' => bracket += 1,
                ')' | ']' | '}' => bracket = (bracket - 1).max(0),
                _ => {}
            }
        }
        let mut end = lines.len();
        for ln in start + 1..=lines.len() {
            let code = masked[ln - 1].trim();
            if bracket <= 0 && !code.is_empty() {
                let raw = lines[ln - 1];
                let shallow_dash = dash_continuation
                    && raw.trim_start().starts_with('-')
                    && indent_width(raw) <= start_indent;
                if !shallow_dash && indent_width(raw) <= start_indent {
                    end = ln - 1;
                    break;
                }
            }
            for ch in masked[ln - 1].chars() {
                match ch {
                    '(' | '[' | '{' => bracket += 1,
                    ')' | ']' | '}' => bracket = (bracket - 1).max(0),
                    _ => {}
                }
            }
        }
        entry.set_end(trim_blank_end(lines, start, end));
    }
}

/// Brace-delimited bodies (C-family, Rust, Go, JS/TS, ...): from each entry's
/// line, the matching `}` (or the terminating `;` for body-less declarations).
/// Parens/brackets mask braces inside argument lists and lambdas; a closing `}`
/// only ends the entry when nothing but a statement terminator follows it on the
/// line (constructor initializer lists continue to the real body). `allow_arrow`
/// lets expression-bodied arrow declarations end at `;`, `,` or ASI dedent.
pub(crate) fn brace_ends(
    lines: &[&str],
    masked: &[String],
    entries: &mut [Entry],
    allow_arrow: bool,
) {
    let mut starts: Vec<usize> = entries.iter().map(|e| e.line).collect();
    starts.sort_unstable();
    starts.dedup();
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let start_indent = indent_width(lines[start - 1]);
        let mut paren: i32 = 0;
        let mut depth: i32 = 0;
        let mut opened = false;
        let mut arrow_expr = false;
        let mut end: Option<usize> = None;
        'outer: for ln in start..=masked.len() {
            let code = &masked[ln - 1];
            if ln > start && !opened && paren <= 0 {
                if starts.binary_search(&ln).is_ok() {
                    break 'outer;
                }
                if arrow_expr {
                    let trimmed = code.trim();
                    if !trimmed.is_empty()
                        && indent_width(lines[ln - 1]) <= start_indent
                        && !matches!(trimmed.chars().next(), Some('.' | '?' | ':'))
                    {
                        end = Some(ln - 1);
                        break 'outer;
                    }
                }
            }
            let mut idx = 0usize;
            while idx < code.len() {
                let ch = code[idx..].chars().next().unwrap();
                let n = ch.len_utf8();
                match ch {
                    '(' | '[' => paren += 1,
                    ')' | ']' => paren = (paren - 1).max(0),
                    '{' if paren <= 0 => {
                        opened = true;
                        depth += 1;
                    }
                    '}' if paren <= 0 => {
                        if opened && depth > 0 {
                            depth -= 1;
                            if depth == 0 && !code[idx + n..].contains('{') {
                                end = Some(ln);
                                break 'outer;
                            }
                        } else if !opened {
                            break 'outer;
                        }
                    }
                    ';' if paren <= 0 && !opened => {
                        end = Some(ln);
                        break 'outer;
                    }
                    ',' if paren <= 0 && !opened && arrow_expr => {
                        end = Some(ln);
                        break 'outer;
                    }
                    '=' if allow_arrow && paren <= 0 && !opened => {
                        if code[idx + n..].starts_with('>') {
                            arrow_expr = true;
                        }
                    }
                    _ => {}
                }
                idx += n;
            }
        }
        let end = match end {
            Some(e) => trim_blank_end(lines, start, e.max(start)),
            None => start,
        };
        entry.set_end(end);
    }
}

/// Parenthesised forms (Lisp): entry ends on the line where the opening paren
/// (and any nested brackets) closes. `\x` character literals are skipped.
pub(crate) fn paren_ends(lines: &[&str], masked: &[String], entries: &mut [Entry]) {
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let mut depth: i32 = 0;
        let mut opened = false;
        let mut end: Option<usize> = None;
        'outer: for ln in start..=masked.len() {
            let mut chars = masked[ln - 1].chars();
            while let Some(ch) = chars.next() {
                match ch {
                    '\\' => {
                        chars.next();
                    }
                    '(' | '[' | '{' => {
                        depth += 1;
                        opened = true;
                    }
                    ')' | ']' | '}' => {
                        if opened {
                            depth -= 1;
                            if depth <= 0 {
                                end = Some(ln);
                                break 'outer;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let end = match end {
            Some(e) => trim_blank_end(lines, start, e.max(start)),
            None => start,
        };
        entry.set_end(end);
    }
}

// ------------------------------------------------------ Language keyword ends --

/// Closing rule used by the generic keyword parser (`languages::keywords_outline`).
#[derive(Clone, Copy)]
pub(crate) enum KeywordEnds {
    None,
    Indent,
    Ruby,
    Elixir,
    Brace(&'static LexSpec),
    Vim,
}

pub(crate) const LEX_VIM: LexSpec = LexSpec::bare()
    .with_line_comments(&["\""])
    .with_single()
    .with_doubled();

pub(crate) fn keywords_ends(lines: &[&str], entries: &mut [Entry], kind: KeywordEnds) {
    match kind {
        KeywordEnds::None => {}
        KeywordEnds::Indent => {
            let masked = mask(lines, &LEX_PYTHON);
            indent_ends(lines, &masked, entries, false);
        }
        KeywordEnds::Ruby => ruby_ends(lines, entries),
        KeywordEnds::Elixir => elixir_ends(lines, entries),
        KeywordEnds::Brace(lex) => {
            let masked = mask(lines, lex);
            brace_ends(lines, &masked, entries, false);
        }
        KeywordEnds::Vim => vim_ends(lines, entries),
    }
}

/// Shared word-depth scanner: `classify` returns +1 for an opener and -1 for a
/// closer (which only counts once an opener was seen and depth stays positive).
/// `line_flag` resets every line for context (e.g. Ruby `while ... do`).
fn word_depth_ends(
    lines: &[&str],
    masked: &[String],
    entries: &mut [Entry],
    mut classify: impl FnMut(&Word, &mut bool) -> i32,
) {
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let mut bracket = 0i32;
        let mut depth = 0i32;
        let mut opened = false;
        let mut end: Option<usize> = None;
        'outer: for ln in start..=masked.len() {
            let mut line_flag = false;
            let words = scan_words(&masked[ln - 1], &mut bracket);
            for w in &words {
                if w.bracket > 0 {
                    continue;
                }
                let d = classify(w, &mut line_flag);
                if d > 0 {
                    depth += d;
                    opened = true;
                } else if d < 0 && opened && depth > 0 {
                    depth += d;
                    if depth == 0 {
                        end = Some(ln);
                        break 'outer;
                    }
                }
            }
            if ln == start && !opened && bracket <= 0 {
                break;
            }
        }
        if let Some(e) = end {
            entry.set_end(trim_blank_end(lines, start, e.max(start)));
        }
    }
}

pub(crate) fn ruby_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask(lines, &LEX_RUBY);
    word_depth_ends(lines, &masked, entries, |w, loop_head| {
        if matches!(w.prev, '.' | ':' | '@' | '$') {
            return 0;
        }
        let t = w.text;
        if t == "do" {
            return if w.next == ':' || *loop_head { 0 } else { 1 };
        }
        if matches!(t, "def" | "class" | "module" | "case" | "begin") {
            return 1;
        }
        if matches!(t, "if" | "unless" | "while" | "until" | "for") {
            let stmt = w.prev == '\0'
                || matches!(w.prev, ';' | '=' | '(' | '[' | '{' | ',' | '|' | '&')
                || is_one_of(
                    w.prev_word,
                    &[
                        "then", "else", "elsif", "do", "begin", "and", "or", "not", "when",
                        "rescue", "ensure", "in",
                    ],
                );
            if stmt {
                if matches!(t, "while" | "until" | "for") {
                    *loop_head = true;
                }
                return 1;
            }
            return 0;
        }
        if t == "end" {
            return -1;
        }
        0
    });
}

pub(crate) fn elixir_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask(lines, &LEX_ELIXIR);
    word_depth_ends(lines, &masked, entries, |w, _| {
        if matches!(w.prev, '.' | ':') {
            return 0;
        }
        match w.text {
            "do" | "fn" if w.next != ':' => 1,
            "end" => -1,
            _ => 0,
        }
    });
}

pub(crate) fn lua_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask_lua(lines);
    word_depth_ends(lines, &masked, entries, |w, _| {
        if matches!(w.prev, '.' | ':') {
            return 0;
        }
        match w.text {
            "function" | "if" | "do" | "repeat" => 1,
            "end" | "until" => -1,
            _ => 0,
        }
    });
}

pub(crate) fn julia_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask(lines, &LEX_JULIA);
    word_depth_ends(lines, &masked, entries, |w, _| {
        if matches!(w.prev, '.' | ':') {
            return 0;
        }
        match w.text {
            "function" | "macro" | "module" | "baremodule" | "struct" | "if" | "for" | "while"
            | "begin" | "let" | "quote" | "try" | "do" => 1,
            "type" if matches!(w.prev_word, "abstract" | "primitive") => 1,
            "end" => -1,
            _ => 0,
        }
    });
}

pub(crate) fn vim_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask(lines, &LEX_VIM);
    word_depth_ends(lines, &masked, entries, |w, _| match w.text {
        "function" | "def" => 1,
        "endfunction" | "enddef" => -1,
        _ => 0,
    });
}

// ------------------------------------------------------------------ Verilog --

pub(crate) fn verilog_ends(lines: &[&str], entries: &mut [Entry]) {
    const MODS: &[&str] = &[
        "virtual",
        "extern",
        "local",
        "protected",
        "static",
        "automatic",
        "pure",
        "rand",
        "randc",
    ];
    const OPEN: &[&str] = &[
        "module",
        "interface",
        "package",
        "class",
        "function",
        "task",
        "program",
        "checker",
        "covergroup",
        "primitive",
        "property",
        "sequence",
    ];
    const CLOSE: &[&str] = &[
        "endmodule",
        "endinterface",
        "endpackage",
        "endclass",
        "endfunction",
        "endtask",
        "endprogram",
        "endchecker",
        "endgroup",
        "endprimitive",
        "endproperty",
        "endsequence",
    ];
    let masked = mask(lines, &LEX_VERILOG);
    word_depth_ends(lines, &masked, entries, |w, _| {
        if CLOSE.contains(&w.text) {
            return -1;
        }
        if OPEN.contains(&w.text) && (w.prev == '\0' || MODS.contains(&w.prev_word)) {
            return 1;
        }
        0
    });
}

// --------------------------------------------------------------------- VHDL --

fn vhdl_header_has_is(masked: &[String], start: usize) -> bool {
    let mut bracket = 0i32;
    for ln in start..=masked.len() {
        let code = &masked[ln - 1];
        let words = scan_words(code, &mut bracket);
        if words
            .iter()
            .any(|w| w.bracket == 0 && w.text.eq_ignore_ascii_case("is"))
        {
            return true;
        }
        let mut paren = 0i32;
        for ch in code.chars() {
            match ch {
                '(' | '[' => paren += 1,
                ')' | ']' => paren = (paren - 1).max(0),
                ';' if paren == 0 => return false,
                _ => {}
            }
        }
    }
    false
}

pub(crate) fn vhdl_ends(lines: &[&str], entries: &mut [Entry]) {
    const UNITS: &[&str] = &[
        "entity",
        "architecture",
        "package",
        "component",
        "configuration",
        "function",
        "procedure",
    ];
    const NON_UNIT_END: &[&str] = &[
        "if",
        "case",
        "loop",
        "generate",
        "record",
        "protected",
        "block",
        "process",
        "postponed",
    ];
    let masked = mask(lines, &LEX_VHDL);
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let head = entry.text.to_ascii_lowercase();
        if head.starts_with("type ") || head.starts_with("subtype ") {
            continue;
        }
        let mut bracket = 0i32;
        let mut depth = 0i32;
        let mut end: Option<usize> = None;
        'outer: for ln in start..=masked.len() {
            let words = scan_words(&masked[ln - 1], &mut bracket);
            let mut i = 0usize;
            while i < words.len() {
                let w = &words[i];
                if w.bracket == 0 {
                    if w.prev == '\0' && w.text.eq_ignore_ascii_case("end") {
                        let next = words.get(i + 1).filter(|n| n.bracket == 0);
                        let closes = match next {
                            None => true,
                            Some(n) => {
                                if UNITS.iter().any(|u| n.text.eq_ignore_ascii_case(u)) {
                                    true
                                } else {
                                    !NON_UNIT_END.iter().any(|u| n.text.eq_ignore_ascii_case(u))
                                }
                            }
                        };
                        if closes && depth > 0 {
                            depth -= 1;
                            if depth == 0 {
                                end = Some(ln);
                                break 'outer;
                            }
                        }
                        if next.is_some() {
                            i += 1;
                        }
                    } else if UNITS.iter().any(|u| w.text.eq_ignore_ascii_case(u))
                        && (w.prev == '\0' || is_one_of(w.prev_word, &["pure", "impure"]))
                    {
                        if is_one_of(w.text, &["function", "procedure"])
                            && !vhdl_header_has_is(&masked, start)
                        {
                            // subprogram declaration stub: no body
                        } else {
                            depth += 1;
                        }
                    }
                }
                i += 1;
            }
        }
        if let Some(e) = end {
            entry.set_end(trim_blank_end(lines, start, e.max(start)));
        }
    }
}

// ---------------------------------------------------------------------- SQL --

pub(crate) fn sql_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask(lines, &LEX_SQL);
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let mut paren = 0i32;
        let mut blocks: Vec<u8> = Vec::new();
        let mut after_end = false;
        let mut end: Option<usize> = None;
        'outer: for ln in start..=masked.len() {
            let code = &masked[ln - 1];
            let bytes = code.as_bytes();
            let mut k = 0usize;
            while k < bytes.len() {
                let c = bytes[k];
                if c == b'(' {
                    paren += 1;
                    k += 1;
                    continue;
                }
                if c == b')' {
                    paren = (paren - 1).max(0);
                    k += 1;
                    continue;
                }
                if c.is_ascii_alphabetic() || c == b'_' {
                    let s = k;
                    while k < bytes.len() && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_')
                    {
                        k += 1;
                    }
                    let word = &code[s..k];
                    if after_end {
                        after_end = false;
                        if !is_one_of(
                            word,
                            &[
                                "case", "if", "loop", "while", "for", "repeat", "try", "catch",
                                "select",
                            ],
                        ) {
                            blocks.pop();
                        }
                    } else if paren <= 0 {
                        if word.eq_ignore_ascii_case("begin") {
                            blocks.push(b'b');
                        } else if word.eq_ignore_ascii_case("case") {
                            blocks.push(b'c');
                        } else if word.eq_ignore_ascii_case("end") {
                            after_end = true;
                        }
                    }
                    continue;
                }
                if c == b';' {
                    if after_end {
                        after_end = false;
                        blocks.pop();
                    }
                    if paren <= 0 && blocks.is_empty() {
                        end = Some(ln);
                        break 'outer;
                    }
                }
                k += 1;
            }
            if after_end {
                after_end = false;
                blocks.pop();
            }
        }
        if let Some(e) = end {
            entry.set_end(trim_blank_end(lines, start, e.max(start)));
        }
    }
}

// ------------------------------------------------------------------- Erlang --

pub(crate) fn erlang_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask(lines, &LEX_ERLANG);
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let mut nest = 0i32;
        let mut end: Option<usize> = None;
        'outer: for ln in start..=masked.len() {
            let bytes = masked[ln - 1].as_bytes();
            let mut k = 0usize;
            while k < bytes.len() {
                match bytes[k] {
                    b'(' | b'[' | b'{' => nest += 1,
                    b')' | b']' | b'}' => nest = (nest - 1).max(0),
                    b'.' => {
                        let next = bytes.get(k + 1).copied();
                        let float_or_ident = matches!(
                            next,
                            Some(x)
                                if x.is_ascii_digit()
                                    || x.is_ascii_alphabetic()
                                    || x == b'_'
                                    || x == b'.'
                        );
                        if nest == 0 && !float_or_ident {
                            end = Some(ln);
                            break 'outer;
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
        }
        if let Some(e) = end {
            entry.set_end(trim_blank_end(lines, start, e.max(start)));
        }
    }
}

// ------------------------------------------------------------------------ R --

pub(crate) fn r_ends(lines: &[&str], entries: &mut [Entry]) {
    let masked = mask(lines, &LEX_R);
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let start_indent = indent_width(lines[start - 1]);
        let mut nest = 0i32;
        let mut end: Option<usize> = None;
        for ln in start..=masked.len() {
            for b in masked[ln - 1].bytes() {
                match b {
                    b'(' | b'[' | b'{' => nest += 1,
                    b')' | b']' | b'}' => nest = (nest - 1).max(0),
                    _ => {}
                }
            }
            if nest <= 0 {
                let next = (ln + 1..=masked.len()).find(|&l| !masked[l - 1].trim().is_empty());
                let continues = next.map_or(false, |l| indent_width(lines[l - 1]) > start_indent);
                if !continues {
                    end = Some(ln);
                    break;
                }
            }
        }
        if let Some(e) = end {
            entry.set_end(trim_blank_end(lines, start, e.max(start)));
        }
    }
}

// --------------------------------------------------------------- Visual Basic --

pub(crate) fn vb_ends(lines: &[&str], entries: &mut [Entry]) {
    const MODS: &[&str] = &[
        "public",
        "private",
        "protected",
        "friend",
        "shared",
        "static",
        "shadows",
        "overrides",
        "overridable",
        "notinheritable",
        "notoverridable",
        "partial",
        "async",
        "readonly",
        "default",
        "overloads",
        "mustoverride",
        "iterator",
        "widening",
        "narrowing",
        "custom",
        "declare",
        "with",
        "inherits",
        "implements",
    ];
    const BLOCKS: &[&str] = &[
        "namespace",
        "module",
        "class",
        "structure",
        "interface",
        "enum",
        "sub",
        "function",
        "property",
        "event",
    ];
    let masked = mask(lines, &LEX_VB);
    for entry in entries.iter_mut() {
        let start = entry.line;
        if start == 0 || start > masked.len() {
            continue;
        }
        let mut bracket = 0i32;
        let mut depth = 0i32;
        let mut opened = false;
        let mut end: Option<usize> = None;
        'outer: for ln in start..=masked.len() {
            let words = scan_words(&masked[ln - 1], &mut bracket);
            let mut i = 0usize;
            while i < words.len() {
                let w = &words[i];
                if w.bracket == 0 {
                    if w.text.eq_ignore_ascii_case("end") {
                        let next = words.get(i + 1).filter(|n| n.bracket == 0);
                        let closes = next.map_or(false, |n| {
                            BLOCKS.iter().any(|b| n.text.eq_ignore_ascii_case(b))
                        });
                        if closes {
                            if opened && depth > 0 {
                                depth -= 1;
                                if depth == 0 {
                                    end = Some(ln);
                                    break 'outer;
                                }
                            }
                            i += 1;
                        }
                    } else if BLOCKS.iter().any(|b| w.text.eq_ignore_ascii_case(b)) {
                        let head = w.prev == '\0' || w.prev == ':' || is_one_of(w.prev_word, MODS);
                        let custom_event = !w.text.eq_ignore_ascii_case("event")
                            || w.prev_word.eq_ignore_ascii_case("custom");
                        if head && custom_event {
                            depth += 1;
                            opened = true;
                        }
                    }
                }
                i += 1;
            }
            if ln == start && !opened && bracket <= 0 {
                break;
            }
        }
        if let Some(e) = end {
            entry.set_end(trim_blank_end(lines, start, e.max(start)));
        }
    }
}

// --------------------------------------------------------------------- OCaml --

/// End line of an OCaml `module ... = struct/sig ... end` body.
pub(crate) fn ocaml_module_end(masked: &[String], start: usize) -> Option<usize> {
    if start == 0 || start > masked.len() {
        return None;
    }
    let mut bracket = 0i32;
    let mut depth = 0i32;
    let mut opened = false;
    for ln in start..=masked.len() {
        let words = scan_words(&masked[ln - 1], &mut bracket);
        for w in &words {
            if w.bracket > 0 || matches!(w.prev, '.' | ':') {
                continue;
            }
            if matches!(w.text, "struct" | "sig" | "object" | "begin") {
                depth += 1;
                opened = true;
            } else if w.text == "end" && opened && depth > 0 {
                depth -= 1;
                if depth == 0 {
                    return Some(ln);
                }
            }
        }
    }
    None
}
