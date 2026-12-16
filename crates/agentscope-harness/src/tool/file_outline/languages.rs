//! Language-specific outlines for non-brace languages: keyword-prefixed declarations,
//! indentation languages, paren-based languages, and a few dedicated parsers.

use super::brace::{declaration_for_line, C_SPEC};
use super::shared::*;

// ------------------------------------------------------------ Generic keywords --

pub(crate) struct KeywordSpec {
    /// Declaration keywords (e.g. `class`, `def`, `function`).
    pub(crate) keywords: &'static [&'static str],
    /// Leading modifier words stripped before matching.
    pub(crate) modifiers: &'static [&'static str],
    /// Extra identifier characters beyond alphanumerics and `_`.
    pub(crate) extra_ident: &'static str,
    /// Match keywords and modifiers case-insensitively.
    pub(crate) case_insensitive: bool,
    /// Strip a leading `async ` before matching (Python).
    pub(crate) strip_async: bool,
    /// Allow `function! name` (Vimscript).
    pub(crate) allow_bang: bool,
}

pub(crate) fn keywords_outline(lines: &[&str], spec: &KeywordSpec) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let mut rest = raw.trim_start();
        if is_comment_or_blank(rest, &["#", "//", "--", ";", "%", "\""]) {
            continue;
        }
        if spec.strip_async {
            if let Some(after) = after_keyword(rest, "async") {
                rest = after;
            }
        }
        if !spec.modifiers.is_empty() {
            rest = if spec.case_insensitive {
                strip_modifiers_ci(rest, spec.modifiers)
            } else {
                strip_modifiers(rest, spec.modifiers)
            };
        }
        for kw in spec.keywords {
            let after = if spec.case_insensitive {
                after_keyword_ci(rest, kw)
            } else {
                after_keyword(rest, kw)
            };
            let Some(mut after) = after else { continue };
            if spec.allow_bang {
                if let Some(stripped) = after.strip_prefix('!') {
                    after = stripped.trim_start();
                }
            }
            let name = take_ident_extra(after, spec.extra_ident);
            let name = name.trim_end_matches('*');
            if !name.is_empty() {
                entries.push(Entry::new(i + 1, format!("{kw} {name}")));
            }
            break;
        }
    }
    entries
}

pub(crate) const PYTHON_SPEC: KeywordSpec = KeywordSpec {
    keywords: &["class", "def"],
    modifiers: &[],
    extra_ident: "",
    case_insensitive: false,
    strip_async: true,
    allow_bang: false,
};

pub(crate) const RUBY_SPEC: KeywordSpec = KeywordSpec {
    keywords: &["module", "class", "def"],
    modifiers: &[],
    extra_ident: ".:?!",
    case_insensitive: false,
    strip_async: false,
    allow_bang: false,
};

pub(crate) const ELIXIR_SPEC: KeywordSpec = KeywordSpec {
    keywords: &[
        "defmodule",
        "defprotocol",
        "defimpl",
        "defstruct",
        "defdelegate",
        "defmacrop",
        "defmacro",
        "defguardp",
        "defguard",
        "defp",
        "def",
    ],
    modifiers: &[],
    extra_ident: ".?!",
    case_insensitive: false,
    strip_async: false,
    allow_bang: false,
};

pub(crate) const PERL_SPEC: KeywordSpec = KeywordSpec {
    keywords: &["package", "sub"],
    modifiers: &[],
    extra_ident: ":",
    case_insensitive: false,
    strip_async: false,
    allow_bang: false,
};

pub(crate) const TCL_SPEC: KeywordSpec = KeywordSpec {
    keywords: &["proc"],
    modifiers: &[],
    extra_ident: ":",
    case_insensitive: false,
    strip_async: false,
    allow_bang: false,
};

pub(crate) const AWK_SPEC: KeywordSpec = KeywordSpec {
    keywords: &["function"],
    modifiers: &[],
    extra_ident: "",
    case_insensitive: false,
    strip_async: false,
    allow_bang: false,
};

pub(crate) const POWERSHELL_SPEC: KeywordSpec = KeywordSpec {
    keywords: &["function", "filter", "class", "enum", "namespace"],
    modifiers: &["public", "private", "protected", "static", "hidden"],
    extra_ident: ":-",
    case_insensitive: true,
    strip_async: false,
    allow_bang: false,
};

pub(crate) const VIM_SPEC: KeywordSpec = KeywordSpec {
    keywords: &["function", "def"],
    modifiers: &[],
    extra_ident: ":",
    case_insensitive: false,
    strip_async: false,
    allow_bang: true,
};

// -------------------------------------------------------------------- Rust --

pub(crate) fn rust_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || trimmed.starts_with("#[")
            || trimmed.starts_with("#![")
        {
            continue;
        }
        let stripped = strip_rust_modifiers(trimmed);
        if let Some(text) = rust_decl(stripped) {
            entries.push(Entry::new(i + 1, text));
        }
    }
    entries
}

/// Strips Rust visibility and qualifier prefixes (`pub(crate)`, `async`, `unsafe`,
/// `const`, `default`, `extern "C"`).
fn strip_rust_modifiers(mut text: &str) -> &str {
    loop {
        let current = text.trim_start();
        if let Some(rest) = current.strip_prefix("pub") {
            if let Some(inner) = rest.strip_prefix('(') {
                if let Some(close) = inner.find(')') {
                    text = &inner[close + 1..];
                    continue;
                }
            } else if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                text = rest;
                continue;
            }
        }
        let end = current.find(char::is_whitespace).unwrap_or(current.len());
        let word = &current[..end];
        if matches!(
            word,
            "async" | "unsafe" | "const" | "default" | "extern" | "move"
        ) && end < current.len()
        {
            let mut rest = &current[end..];
            if word == "extern" {
                let after = rest.trim_start();
                if let Some(quoted) = after.strip_prefix('"') {
                    if let Some(close) = quoted.find('"') {
                        rest = &quoted[close + 1..];
                    }
                }
            }
            text = rest;
            continue;
        }
        return current;
    }
}

fn rust_decl(text: &str) -> Option<String> {
    if let Some(rest) = after_keyword(text, "macro_rules!") {
        let name = take_ident(rest);
        return (!name.is_empty()).then(|| format!("macro {name}"));
    }
    for kw in ["fn", "struct", "enum", "trait", "union", "mod", "type"] {
        if let Some(rest) = after_keyword(text, kw) {
            let name = take_ident(rest);
            if !name.is_empty() {
                return Some(format!("{kw} {name}"));
            }
        }
    }
    if let Some(rest) = after_keyword(text, "impl") {
        let head = rest.split('{').next().unwrap_or(rest).trim();
        let head = head.split(" where ").next().unwrap_or(head).trim();
        if !head.is_empty() {
            let joined = head.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut text = format!("impl {joined}");
            if text.chars().count() > 80 {
                text = text.chars().take(80).collect();
            }
            return Some(text);
        }
    }
    None
}

// ---------------------------------------------------------------------- Go --

pub(crate) fn go_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim_start();
        if let Some(rest) = trimmed.strip_prefix("func ") {
            let rest = rest.trim_start();
            let rest = if rest.starts_with('(') {
                match rest.find(')') {
                    Some(close) => rest[close + 1..].trim_start(),
                    None => rest,
                }
            } else {
                rest
            };
            let name = take_ident(rest);
            if !name.is_empty() {
                entries.push(Entry::new(i + 1, format!("func {name}")));
            }
        } else if let Some(rest) = trimmed.strip_prefix("type ") {
            let name = take_ident(rest);
            if !name.is_empty() {
                let after = rest.trim_start()[name.len()..].trim_start();
                let kind = after
                    .split(|c: char| c.is_whitespace() || c == '{' || c == '[')
                    .next()
                    .unwrap_or("");
                let text = if matches!(kind, "struct" | "interface") {
                    format!("type {name} {kind}")
                } else {
                    format!("type {name}")
                };
                entries.push(Entry::new(i + 1, text));
            }
        }
    }
    entries
}

// -------------------------------------------------------------------- Zig --

pub(crate) fn zig_outline(lines: &[&str]) -> Vec<Entry> {
    const MODS: &[&str] = &["pub", "export", "extern", "inline", "noinline"];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        let t = strip_modifiers(t, MODS);
        if let Some(rest) = after_keyword(t, "fn") {
            let name = take_ident(rest);
            if !name.is_empty() {
                entries.push(Entry::new(i + 1, format!("fn {name}")));
            }
            continue;
        }
        if let Some(rest) = after_keyword(t, "const") {
            let name = take_ident(rest);
            if name.is_empty() {
                continue;
            }
            let tail = rest.trim_start()[name.len()..].trim_start();
            if let Some(rhs) = tail.strip_prefix('=') {
                let rhs = rhs.trim_start();
                let kind = rhs
                    .split(|c: char| c.is_whitespace() || c == '(' || c == '{')
                    .next()
                    .unwrap_or("");
                if matches!(kind, "struct" | "enum" | "union" | "opaque" | "error") {
                    entries.push(Entry::new(i + 1, format!("type {name}")));
                }
            }
        }
    }
    entries
}

// ---------------------------------------------------------------- GraphQL --

pub(crate) fn graphql_outline(lines: &[&str]) -> Vec<Entry> {
    const DECLS: &[&str] = &[
        "type",
        "interface",
        "input",
        "enum",
        "union",
        "scalar",
        "schema",
        "directive",
        "query",
        "mutation",
        "subscription",
    ];
    let mut entries = Vec::new();
    let mut depth: usize = 0;
    let mut in_block_string = false;
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if in_block_string {
            if t.contains("\"\"\"") {
                in_block_string = false;
            }
            continue;
        }
        if t.contains("\"\"\"") {
            if t.matches("\"\"\"").count() % 2 == 1 {
                in_block_string = true;
            }
            continue;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let body = t.strip_prefix("extend ").map(str::trim_start).unwrap_or(t);
        let mut matched = false;
        for kw in DECLS {
            if let Some(rest) = after_keyword(body, kw) {
                let rest = if *kw == "directive" {
                    rest.strip_prefix('@').unwrap_or(rest)
                } else {
                    rest
                };
                let name = take_ident(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(i + 1, format!("{kw} {name}")));
                    matched = true;
                }
                break;
            }
        }
        if !matched && depth == 1 {
            if let Some(open) = t.find(|c: char| c == '(' || c == ':') {
                let name = t[..open].trim_end();
                if !name.is_empty()
                    && name.chars().all(|c| c.is_alphanumeric() || c == '_')
                    && !matches!(name, "query" | "mutation" | "subscription" | "fragment")
                {
                    entries.push(Entry::new(i + 1, format!("field {name}")));
                }
            }
        }
        let (open, close) = brace_counts(t);
        depth = depth.saturating_add(open).saturating_sub(close);
    }
    entries
}

/// Counts `{` and `}` outside string literals on one line.
fn brace_counts(text: &str) -> (usize, usize) {
    let mut open = 0;
    let mut close = 0;
    let mut quote = false;
    let mut escaped = false;
    for ch in text.chars() {
        if quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quote = false;
            }
            continue;
        }
        match ch {
            '"' => quote = true,
            '{' => open += 1,
            '}' => close += 1,
            _ => {}
        }
    }
    (open, close)
}

// ------------------------------------------------------- Objective-C / MATLAB --

pub(crate) fn objc_matlab_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        let line_no = i + 1;
        // MATLAB
        if let Some(rest) = after_keyword(t, "function") {
            let name = matlab_function_name(rest);
            if !name.is_empty() {
                entries.push(Entry::new(line_no, format!("function {name}")));
                continue;
            }
        }
        if let Some(rest) = after_keyword(t, "classdef") {
            let rest = rest.trim_start();
            let rest = if let Some(inner) = rest.strip_prefix('(') {
                inner
                    .split_once(')')
                    .map_or(rest, |(_, after)| after.trim_start())
            } else {
                rest
            };
            let name = take_ident_extra(rest, ".");
            if !name.is_empty() {
                entries.push(Entry::new(line_no, format!("class {name}")));
                continue;
            }
        }
        // Objective-C
        let mut matched = false;
        for (kw, kind) in [
            ("@interface", "interface"),
            ("@implementation", "implementation"),
            ("@protocol", "protocol"),
        ] {
            if let Some(rest) = after_keyword(t, kw) {
                let name = take_ident(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(line_no, format!("{kind} {name}")));
                    matched = true;
                }
                break;
            }
        }
        if !matched
            && (t.starts_with("- ")
                || t.starts_with("+ ")
                || t.starts_with("-(")
                || t.starts_with("+("))
        {
            let rest = t[1..].trim_start();
            let after = if let Some(inner) = rest.strip_prefix('(') {
                inner
                    .split_once(')')
                    .map_or(rest, |(_, after)| after.trim_start())
            } else {
                rest
            };
            let name = take_ident(after);
            if !name.is_empty() {
                entries.push(Entry::new(line_no, format!("method {name}")));
                matched = true;
            }
        }
        if !matched {
            if let Some(text) = declaration_for_line(t, &C_SPEC) {
                entries.push(Entry::new(line_no, text));
            }
        }
    }
    entries
}

fn matlab_function_name(rest: &str) -> String {
    let rest = rest.trim_start();
    if rest.starts_with('[') {
        if let Some(close) = rest.find(']') {
            let after = rest[close + 1..].trim_start();
            if let Some(after_eq) = after.strip_prefix('=') {
                return take_ident(after_eq.trim_start());
            }
            return String::new();
        }
    }
    if let Some(eq) = rest.find('=') {
        let rhs = rest[eq + 1..].trim_start();
        if rhs.contains('(') {
            return take_ident(rhs);
        }
    }
    take_ident(rest)
}

// -------------------------------------------------------------------- Lua --

pub(crate) fn lua_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut block_comment = false;
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if block_comment {
            if t.contains("]]") {
                block_comment = false;
            }
            continue;
        }
        if t.starts_with("--") {
            if t.starts_with("--[[") && !t.contains("]]") {
                block_comment = true;
            }
            continue;
        }
        let t = t.strip_prefix("local ").map(str::trim_start).unwrap_or(t);
        if let Some(rest) = after_keyword(t, "function") {
            let name = take_ident_extra(rest, ".:");
            if !name.is_empty() {
                entries.push(Entry::new(i + 1, format!("function {name}")));
            }
        }
    }
    entries
}

// ---------------------------------------------------------------------- R --

pub(crate) fn r_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let line_no = i + 1;
        if let Some(rest) = t.strip_prefix("setClass(") {
            if let Some(name) = first_quoted(rest) {
                entries.push(Entry::new(line_no, format!("class {name}")));
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("setGeneric(") {
            if let Some(name) = first_quoted(rest) {
                entries.push(Entry::new(line_no, format!("generic {name}")));
            }
            continue;
        }
        let Some((lhs, rhs)) = r_assignment(t) else {
            continue;
        };
        let name = lhs.trim().trim_matches('`');
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
        {
            continue;
        }
        let rhs = rhs.trim_start();
        if rhs.starts_with("function")
            && rhs["function".len()..].starts_with(|c: char| c.is_whitespace() || c == '(')
        {
            entries.push(Entry::new(line_no, format!("fn {name}")));
        } else if rhs.starts_with("R6Class") {
            entries.push(Entry::new(line_no, format!("class {name}")));
        }
    }
    entries
}

/// Splits `lhs <- rhs` or a single assignment `lhs = rhs` (ignoring `==`, `!=`, `<=`, `>=`).
fn r_assignment(t: &str) -> Option<(&str, &str)> {
    if let Some(pos) = t.find("<-") {
        return Some((&t[..pos], &t[pos + 2..]));
    }
    let bytes = t.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'=' {
            continue;
        }
        let prev = if i > 0 { bytes[i - 1] } else { 0 };
        let next = bytes.get(i + 1).copied().unwrap_or(0);
        if prev != b'=' && prev != b'!' && prev != b'<' && prev != b'>' && next != b'=' {
            return Some((&t[..i], &t[i + 1..]));
        }
    }
    None
}

// ------------------------------------------------------------------- Julia --

pub(crate) fn julia_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let line_no = i + 1;
        let t_struct = t.strip_prefix("mutable ").map(str::trim_start).unwrap_or(t);
        if let Some(rest) = after_keyword(t_struct, "struct") {
            let name = take_ident_extra(rest, ".");
            if !name.is_empty() {
                entries.push(Entry::new(line_no, format!("struct {name}")));
                continue;
            }
        }
        let mut matched = false;
        for kw in [
            "module",
            "baremodule",
            "struct",
            "function",
            "macro",
            "abstract type",
            "primitive type",
        ] {
            if let Some(rest) = after_keyword(t, kw) {
                let name = take_ident_extra(rest, ".");
                if !name.is_empty() {
                    entries.push(Entry::new(line_no, format!("{kw} {name}")));
                    matched = true;
                }
                break;
            }
        }
        if matched {
            continue;
        }
        // Short function form: `f(x) = ...`
        if let Some(open) = t.find('(') {
            let name = t[..open].trim_end();
            let valid = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '!'))
                && !matches!(
                    name,
                    "if" | "while" | "for" | "elseif" | "catch" | "function" | "return" | "macro"
                );
            if valid && t[open..].contains(") =") {
                entries.push(Entry::new(line_no, format!("fn {name}")));
            }
        }
    }
    entries
}

// -------------------------------------------------------------------- Nim --

pub(crate) fn nim_outline(lines: &[&str]) -> Vec<Entry> {
    let spec = KeywordSpec {
        keywords: &[
            "proc",
            "func",
            "method",
            "iterator",
            "converter",
            "template",
            "macro",
        ],
        modifiers: &["exportc", "inline"],
        extra_ident: "*",
        case_insensitive: false,
        strip_async: false,
        allow_bang: false,
    };
    let mut entries = keywords_outline(lines, &spec);
    let mut type_entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(eq) = t.find('=') else { continue };
        if t.as_bytes().get(eq + 1) == Some(&b'=') {
            continue;
        }
        let lhs = t[..eq].trim();
        let lhs = after_keyword(lhs, "type").unwrap_or(lhs);
        if lhs.is_empty()
            || !lhs
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '*')
        {
            continue;
        }
        let rhs = t[eq + 1..].trim_start();
        let is_type = [
            "object",
            "enum",
            "distinct",
            "tuple",
            "ref object",
            "ptr object",
            "ref",
            "ptr",
        ]
        .iter()
        .any(|prefix| rhs.starts_with(prefix));
        if is_type {
            let name = lhs.trim_end_matches('*');
            type_entries.push(Entry::new(i + 1, format!("type {name}")));
        }
    }
    entries.extend(type_entries);
    entries.sort_by_key(|e| e.line);
    entries
}

// ----------------------------------------------------------------- Haskell --

pub(crate) fn haskell_outline(lines: &[&str]) -> Vec<Entry> {
    const KW: &[&str] = &["module", "data", "newtype", "type", "class", "pattern"];
    let mut entries = Vec::new();
    let mut block_comment = false;
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim_end();
        if block_comment {
            if t.contains("-}") {
                block_comment = false;
            }
            continue;
        }
        if t.starts_with("{-") {
            if !t.contains("-}") {
                block_comment = true;
            }
            continue;
        }
        if t.is_empty() || raw.starts_with(char::is_whitespace) || t.starts_with("--") {
            continue;
        }
        let line_no = i + 1;
        let mut matched = false;
        for kw in KW {
            if let Some(rest) = after_keyword(t, kw) {
                let rest = rest.split(" where").next().unwrap_or(rest);
                let rest = rest
                    .split_once("=>")
                    .map(|(_, rhs)| rhs.trim_start())
                    .unwrap_or(rest);
                if *kw == "module" {
                    let name = take_ident_extra(rest, ".");
                    if !name.is_empty() {
                        entries.push(Entry::new(line_no, format!("module {name}")));
                        matched = true;
                    }
                } else {
                    let mut name = take_ident(rest);
                    if *kw == "type" && name == "family" {
                        name = take_ident(rest.trim_start().strip_prefix("family").unwrap_or(""));
                    }
                    if !name.is_empty() {
                        entries.push(Entry::new(line_no, format!("{kw} {name}")));
                        matched = true;
                    }
                }
                break;
            }
        }
        if matched {
            continue;
        }
        if let Some(rest) = after_keyword(t, "instance") {
            let head = rest.split(" where").next().unwrap_or(rest).trim();
            if !head.is_empty() {
                entries.push(Entry::new(line_no, format!("instance {head}")));
            }
            continue;
        }
        // Top-level type signature: `name :: Type`.
        if let Some(colons) = t.find("::") {
            let lhs = t[..colons].trim();
            if !lhs.is_empty()
                && lhs
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '\'')
                && !KW.contains(&lhs)
            {
                entries.push(Entry::new(line_no, format!("fn {lhs}")));
            }
        }
    }
    entries
}

// --------------------------------------------------------- OCaml / F# --

fn ml_name_after_params(mut rest: &str) -> String {
    loop {
        let cur = rest.trim_start();
        if cur.starts_with('\'') || cur.starts_with('`') {
            let cut = cur.find(char::is_whitespace).unwrap_or(cur.len());
            rest = &cur[cut..];
            continue;
        }
        if cur.starts_with('(') {
            if let Some(close) = cur.find(')') {
                rest = &cur[close + 1..];
                continue;
            }
        }
        return take_ident(cur);
    }
}

pub(crate) fn ocaml_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        if raw.starts_with(char::is_whitespace) {
            continue;
        }
        let t = raw.trim_start();
        if t.is_empty() || t.starts_with("(*") {
            continue;
        }
        let word_end = t
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(t.len());
        let first = &t[..word_end];
        let rest = t[word_end..].trim_start();
        let line_no = i + 1;
        match first {
            "let" | "and" => {
                let rest = strip_modifiers(rest, &["rec", "nonrec"]);
                let name = take_ident(rest);
                if !name.is_empty() && name != "_" {
                    entries.push(Entry::new(line_no, format!("fn {name}")));
                }
            }
            "external" | "val" => {
                let name = take_ident(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(line_no, format!("{first} {name}")));
                }
            }
            "type" | "class" => {
                let rest = if first == "class" {
                    let rest = strip_modifiers(rest, &["virtual"]);
                    rest.strip_prefix("type")
                        .map(str::trim_start)
                        .unwrap_or(rest)
                } else {
                    rest
                };
                let name = ml_name_after_params(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(line_no, format!("{first} {name}")));
                }
            }
            "module" => {
                let rest = rest
                    .strip_prefix("type")
                    .map(str::trim_start)
                    .unwrap_or(rest);
                let name = take_ident(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(line_no, format!("module {name}")));
                }
            }
            "exception" | "method" => {
                let name = take_ident(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(line_no, format!("{first} {name}")));
                }
            }
            _ => {}
        }
    }
    entries
}

pub(crate) fn fsharp_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim_start();
        if t.is_empty() || t.starts_with("//") || t.starts_with("(*") {
            continue;
        }
        let top_level = !raw.starts_with(char::is_whitespace);
        let word_end = t
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(t.len());
        let first = &t[..word_end];
        let rest = t[word_end..].trim_start();
        let line_no = i + 1;
        if top_level {
            match first {
                "namespace" => {
                    let name = take_ident_extra(rest, ".");
                    if !name.is_empty() {
                        entries.push(Entry::new(line_no, format!("namespace {name}")));
                    }
                }
                "module" => {
                    let rest = rest
                        .strip_prefix("type")
                        .map(str::trim_start)
                        .unwrap_or(rest);
                    let name = take_ident_extra(rest, ".");
                    if !name.is_empty() {
                        entries.push(Entry::new(line_no, format!("module {name}")));
                    }
                }
                "type" => {
                    let rest = strip_modifiers(
                        rest,
                        &[
                            "private",
                            "internal",
                            "public",
                            "struct",
                            "class",
                            "interface",
                        ],
                    );
                    let name = ml_name_after_params(rest);
                    if !name.is_empty() {
                        entries.push(Entry::new(line_no, format!("type {name}")));
                    }
                }
                "let" => {
                    let rest = strip_modifiers(
                        rest,
                        &["rec", "inline", "private", "internal", "public", "mutable"],
                    );
                    let name = take_ident_extra(rest, "'");
                    if !name.is_empty() && name != "_" {
                        entries.push(Entry::new(line_no, format!("let {name}")));
                    }
                }
                _ => {}
            }
            continue;
        }
        // Indented members: `member this.Foo(...) =`, `static member Create() =`
        let member_line = match first {
            "member" | "override" | "default" => Some(rest),
            "static" => after_keyword_ci(rest, "member"),
            "abstract" => after_keyword_ci(rest, "member"),
            _ => None,
        };
        if let Some(after) = member_line {
            let after = strip_modifiers_ci(
                after,
                &[
                    "private", "internal", "public", "static", "override", "default", "abstract",
                ],
            );
            let raw_name = take_ident_extra(after, ".");
            let name = raw_name.rsplit('.').next().unwrap_or(&raw_name);
            if !name.is_empty() && name != "_" {
                entries.push(Entry::new(line_no, format!("member {name}")));
            }
        }
    }
    entries
}

// ------------------------------------------------ Lisp / Scheme / Clojure --

pub(crate) fn lisp_outline(lines: &[&str]) -> Vec<Entry> {
    const FORMS: &[&str] = &[
        "defn-",
        "defn",
        "defmacro",
        "defmethod",
        "defmulti",
        "defonce",
        "defprotocol",
        "defrecord",
        "deftype",
        "defstruct",
        "definline",
        "definterface",
        "defdelegate",
        "def",
        "ns",
        "defpackage",
        "in-package",
        "defun",
        "defvar",
        "defparameter",
        "defconstant",
        "defgeneric",
        "defclass",
        "define-syntax",
        "define-record-type",
        "define-values",
        "define-method",
        "define-generic",
        "define-library",
        "define",
    ];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim_start();
        let Some(body) = t.strip_prefix('(') else {
            continue;
        };
        let body = body.trim_start();
        let kw_end = body
            .find(|c: char| c.is_whitespace() || c == '(' || c == ')')
            .unwrap_or(body.len());
        let kw = &body[..kw_end];
        if !FORMS.contains(&kw) {
            continue;
        }
        let mut after = body[kw_end..].trim_start();
        loop {
            if let Some(after_caret) = after.strip_prefix('^') {
                let cur = after_caret.trim_start();
                if let Some(inner) = cur.strip_prefix('{') {
                    if let Some(close) = inner.find('}') {
                        after = inner[close + 1..].trim_start();
                        continue;
                    }
                }
                let end = cur.find(char::is_whitespace).unwrap_or(cur.len());
                after = cur[end..].trim_start();
                continue;
            }
            if let Some(stripped) =
                after.strip_prefix(|c: char| matches!(c, '#' | '\'' | '~' | ',' | '@'))
            {
                after = stripped.trim_start();
                continue;
            }
            if let Some(inner) = after.strip_prefix('(') {
                after = inner.trim_start();
                continue;
            }
            break;
        }
        let name: String = after
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, '(' | ')' | '[' | ']'))
            .collect();
        if name.is_empty() || name.starts_with(':') {
            continue;
        }
        entries.push(Entry::new(i + 1, format!("{kw} {name}")));
    }
    entries
}

// ------------------------------------------------------------------ Erlang --

pub(crate) fn erlang_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('%') {
            continue;
        }
        let line_no = i + 1;
        if let Some(rest) = t.strip_prefix("-module(") {
            if let Some(name) = rest.split(')').next() {
                if !name.trim().is_empty() {
                    entries.push(Entry::new(line_no, format!("module {}", name.trim())));
                }
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("-record(") {
            let name = take_ident(rest);
            if !name.is_empty() {
                entries.push(Entry::new(line_no, format!("record {name}")));
            }
            continue;
        }
        if raw.starts_with(char::is_whitespace) {
            continue;
        }
        if let Some(open) = t.find('(') {
            let name = &t[..open];
            let valid = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '@'))
                && name.starts_with(|c: char| c.is_lowercase());
            if valid && t[open..].contains("->") {
                entries.push(Entry::new(line_no, format!("fn {name}")));
            }
        }
    }
    entries
}

// --------------------------------------------------------------------- SQL --

pub(crate) fn sql_outline(lines: &[&str]) -> Vec<Entry> {
    const KINDS: &[&str] = &[
        "table",
        "view",
        "function",
        "procedure",
        "proc",
        "index",
        "trigger",
        "schema",
        "database",
        "sequence",
        "type",
        "event",
        "role",
        "user",
        "extension",
        "package",
        "materialized view",
    ];
    const MODS: &[&str] = &[
        "global",
        "temporary",
        "temp",
        "unique",
        "unlogged",
        "clustered",
        "nonclustered",
        "virtual",
        "external",
        "force",
        "or replace",
        "or alter",
    ];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with("--") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        let without_comment = t.split("--").next().unwrap_or(t).trim();
        let Some(mut rest) = after_keyword_ci(without_comment, "create") else {
            continue;
        };
        let mut progress = true;
        while progress {
            progress = false;
            for mod_kw in MODS {
                if let Some(after) = after_keyword_ci(rest, mod_kw) {
                    rest = after;
                    progress = true;
                    break;
                }
            }
        }
        let mut matched = None;
        for kw in KINDS {
            if let Some(after) = after_keyword_ci(rest, kw) {
                matched = Some((kw, after));
                break;
            }
        }
        let Some((kw, mut after)) = matched else {
            continue;
        };
        if let Some(without_if) = after_keyword_ci(after, "if") {
            if let Some(not) = after_keyword_ci(without_if, "not") {
                if let Some(exists) = after_keyword_ci(not, "exists") {
                    after = exists;
                }
            }
        }
        let name: String = after
            .trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '"' | '`' | '[' | ']'))
            .collect();
        let name = name.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
        if !name.is_empty() {
            entries.push(Entry::new(i + 1, format!("{kw} {name}")));
        }
    }
    entries
}

// ------------------------------------------------------------------ Shell --

pub(crate) fn shell_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let line_no = i + 1;
        if let Some(rest) = after_keyword(t, "function") {
            let name = take_ident_extra(rest, "-.:");
            if !name.is_empty() {
                entries.push(Entry::new(line_no, format!("fn {name}")));
                continue;
            }
        }
        if let Some(open) = t.find('(') {
            let name = t[..open].trim_end();
            let valid = !name.is_empty()
                && name.chars().all(|c| {
                    c.is_alphanumeric()
                        || matches!(c, '_' | '-' | '.' | ':' | '@' | '+' | '?' | '!')
                });
            if valid {
                let after = t[open + 1..].trim_start();
                if let Some(rest) = after.strip_prefix(')') {
                    let rest = rest.trim_start();
                    if rest.is_empty() || rest.starts_with('{') {
                        entries.push(Entry::new(line_no, format!("fn {name}")));
                    }
                }
            }
        }
    }
    entries
}

// ------------------------------------------------------------------ Batch --

pub(crate) fn batch_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.starts_with("::") {
            continue;
        }
        if let Some(rest) = t.strip_prefix(':') {
            let name = take_ident_extra(rest, "._-");
            if !name.is_empty() {
                entries.push(Entry::new(i + 1, format!("label {name}")));
            }
        }
    }
    entries
}

// --------------------------------------------------------------- Assembly --

pub(crate) fn assembly_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim_start();
        if t.is_empty()
            || t.starts_with(';')
            || t.starts_with('#')
            || t.starts_with("//")
            || t.starts_with('.')
        {
            continue;
        }
        let Some(colon) = t.find(':') else { continue };
        let name = &t[..colon];
        if !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '$'))
        {
            entries.push(Entry::new(i + 1, format!("label {name}")));
        }
    }
    entries
}

// ------------------------------------------------------- Verilog / SystemVerilog --

pub(crate) fn verilog_outline(lines: &[&str]) -> Vec<Entry> {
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
    const KW: &[&str] = &[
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
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty()
            || t.starts_with("//")
            || t.starts_with("/*")
            || t.starts_with('*')
            || t.starts_with('`')
        {
            continue;
        }
        let t = strip_modifiers(t, MODS);
        for kw in KW {
            if let Some(rest) = after_keyword(t, kw) {
                let name = if matches!(*kw, "function" | "task") {
                    match rest.find('(') {
                        Some(open) => rest[..open]
                            .split_whitespace()
                            .last()
                            .unwrap_or("")
                            .to_string(),
                        None => take_ident(rest),
                    }
                } else {
                    take_ident(rest)
                };
                if !name.is_empty() {
                    entries.push(Entry::new(i + 1, format!("{kw} {name}")));
                    break;
                }
            }
        }
    }
    entries
}

// ------------------------------------------------------------------- VHDL --

pub(crate) fn vhdl_outline(lines: &[&str]) -> Vec<Entry> {
    const MODS: &[&str] = &["pure", "impure"];
    const KW: &[&str] = &[
        "entity",
        "architecture",
        "package",
        "body",
        "component",
        "configuration",
        "function",
        "procedure",
        "type",
        "subtype",
    ];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with("--") {
            continue;
        }
        let first = first_word(t);
        if first.to_ascii_lowercase().starts_with("end") {
            continue;
        }
        let t = strip_modifiers_ci(t, MODS);
        for kw in KW {
            if *kw == "body" {
                continue;
            }
            if let Some(rest) = after_keyword_ci(t, kw) {
                let rest = if *kw == "package" {
                    after_keyword_ci(rest, "body").unwrap_or(rest)
                } else {
                    rest
                };
                let name = take_ident(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(i + 1, format!("{kw} {name}")));
                    break;
                }
            }
        }
    }
    entries
}

// ---------------------------------------------------------------- Fortran --

pub(crate) fn fortran_outline(lines: &[&str]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('!') {
            continue;
        }
        let t = t.split('!').next().unwrap_or(t).trim();
        if t.is_empty() {
            continue;
        }
        let first = first_word(t);
        if first.eq_ignore_ascii_case("end") || first.to_ascii_lowercase().starts_with("end") {
            continue;
        }
        let mut rest = t;
        loop {
            let cur = rest.trim_start();
            let word_end = cur
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(cur.len());
            let word = &cur[..word_end];
            let lower = word.to_ascii_lowercase();
            let tail = &cur[word_end..];
            if matches!(
                lower.as_str(),
                "recursive" | "pure" | "elemental" | "impure" | "non_recursive"
            ) && tail.starts_with(char::is_whitespace)
            {
                rest = tail;
                continue;
            }
            if matches!(
                lower.as_str(),
                "integer" | "real" | "logical" | "character" | "complex" | "double" | "precision"
            ) {
                if tail.starts_with('(') {
                    if let Some(close) = tail.find(')') {
                        rest = &tail[close + 1..];
                        continue;
                    }
                } else if tail.starts_with(char::is_whitespace) {
                    rest = tail;
                    continue;
                }
            }
            if lower == "type" && tail.starts_with('(') {
                if let Some(close) = tail.find(')') {
                    rest = &tail[close + 1..];
                    continue;
                }
            }
            break;
        }
        let cur = rest.trim_start();
        let word_end = cur
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(cur.len());
        let word = cur[..word_end].to_ascii_lowercase();
        if !matches!(
            word.as_str(),
            "program"
                | "module"
                | "submodule"
                | "subroutine"
                | "function"
                | "interface"
                | "type"
                | "procedure"
        ) {
            continue;
        }
        let tail = &cur[word_end..];
        if word == "type" {
            if !(tail.starts_with(char::is_whitespace)
                || tail.starts_with(',')
                || tail.starts_with(':'))
            {
                continue;
            }
        } else if !tail.starts_with(char::is_whitespace) {
            continue;
        }
        let after = match tail.find("::") {
            Some(pos) => &tail[pos + 2..],
            None => tail,
        };
        let name = take_ident(after);
        if name.is_empty() || name.eq_ignore_ascii_case("is") {
            continue;
        }
        if word == "module" && name.eq_ignore_ascii_case("procedure") {
            continue;
        }
        entries.push(Entry::new(i + 1, format!("{word} {name}")));
    }
    entries
}

// ------------------------------------------------------------- Visual Basic --

pub(crate) fn vb_outline(lines: &[&str]) -> Vec<Entry> {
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
    const KW: &[&str] = &[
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
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty()
            || t.starts_with('\'')
            || t.starts_with("REM ")
            || t.starts_with("rem ")
            || t.starts_with('#')
        {
            continue;
        }
        let stripped = strip_modifiers_ci(t, MODS);
        for kw in KW {
            if let Some(rest) = after_keyword_ci(stripped, kw) {
                let name = take_ident(rest);
                if !name.is_empty() {
                    entries.push(Entry::new(i + 1, format!("{kw} {name}")));
                    break;
                }
            }
        }
    }
    entries
}

// ------------------------------------------------------------------ Pascal --

pub(crate) fn pascal_outline(lines: &[&str]) -> Vec<Entry> {
    const KW: &[&str] = &[
        "program",
        "unit",
        "library",
        "procedure",
        "function",
        "constructor",
        "destructor",
    ];
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty()
            || t.starts_with("//")
            || t.starts_with('{')
            || t.starts_with("(*")
            || t.starts_with('\'')
        {
            continue;
        }
        let first_word_end = t
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(t.len());
        let first_lower = t[..first_word_end].to_ascii_lowercase();
        if first_lower == "end" {
            continue;
        }
        if KW.contains(&first_lower.as_str()) {
            let name = take_ident_extra(&t[first_word_end..], ".");
            if !name.is_empty() {
                entries.push(Entry::new(i + 1, format!("{first_lower} {name}")));
                continue;
            }
        }
        if let Some(eq) = t.find('=') {
            let prev = if eq > 0 { t.as_bytes()[eq - 1] } else { 0 };
            if prev != b':' && t.as_bytes().get(eq + 1) != Some(&b'=') {
                let lhs = t[..eq].trim();
                let rhs = t[eq + 1..].trim_start().to_ascii_lowercase();
                let ok = [
                    "class",
                    "record",
                    "packed record",
                    "object",
                    "interface",
                    "dispinterface",
                ]
                .iter()
                .any(|kw| {
                    rhs.starts_with(kw)
                        && rhs.as_bytes().get(kw.len()).map_or(true, |b| {
                            b.is_ascii_whitespace() || matches!(b, b'(' | b';' | b'.')
                        })
                });
                if ok && !lhs.is_empty() && lhs.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    entries.push(Entry::new(i + 1, format!("type {lhs}")));
                }
            }
        }
    }
    entries
}
