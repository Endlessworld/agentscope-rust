//! Generic declaration outlines for brace-delimited languages (C family, Java, Kotlin,
//! Scala, C#, JS/TS, PHP, D, Haxe, Swift, Solidity, Protobuf, Thrift, Dart, …).
//! Language differences are expressed as a [`BraceSpec`].

use super::ends;
use super::shared::*;

pub(crate) struct BraceSpec {
    /// Comment/quote conventions for masking before the brace scan.
    pub(crate) lex: &'static ends::LexSpec,
    /// Type-like declaration keywords (`class`, `struct`, `enum`, `interface`, …).
    pub(crate) types: &'static [&'static str],
    /// Function-like declaration keywords (`fn`, `function`, `fun`, `rpc`, …).
    pub(crate) funcs: &'static [&'static str],
    /// Extra leading modifiers beyond the shared base list.
    pub(crate) extra_modifiers: &'static [&'static str],
    /// Recognise method lines like `void foo() {` / `render() {`.
    pub(crate) method_heuristic: bool,
    /// Recognise `const f = (...) => ...` arrow declarations.
    pub(crate) arrow_functions: bool,
}

/// Modifiers shared by most brace languages (stripped repeatedly before matching).
const BASE_MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "internal",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "transient",
    "volatile",
    "strictfp",
    "async",
    "export",
    "default",
    "declare",
    "readonly",
    "override",
    "virtual",
    "sealed",
    "open",
    "suspend",
    "inline",
    "data",
    "partial",
    "operator",
    "const",
    "let",
    "var",
    "unsafe",
    "extern",
    "mutable",
    "friend",
    "explicit",
    "constexpr",
    "consteval",
    "constinit",
    "ref",
    "required",
    "file",
    "late",
    "covariant",
    "factory",
    "hidden",
    "dynamic",
    "macro",
    "annotation",
    "value",
    "inner",
    "expect",
    "actual",
    "tailrec",
    "infix",
    "companion",
    "mutating",
    "nonmutating",
    "convenience",
    "reified",
];

/// Java-like C-family languages (Java, C, C++, C#, D, Haxe, Dart, Groovy, GLSL, …).
pub(crate) const JAVA_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_JAVA,
    types: &["class", "interface", "enum", "record"],
    funcs: &[],
    extra_modifiers: &["strictfp"],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const CPP_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_C,
    types: &["class", "struct", "enum", "union", "namespace"],
    funcs: &[],
    extra_modifiers: &["constexpr", "consteval", "constinit", "typedef"],
    method_heuristic: true,
    arrow_functions: false,
};

/// Objective-C C-level declarations (classes come from the ObjC parser).
pub(crate) const C_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_C,
    types: &["struct", "enum", "union"],
    funcs: &[],
    extra_modifiers: &["typedef"],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const CSHARP_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_CSHARP,
    types: &[
        "class",
        "interface",
        "enum",
        "struct",
        "record",
        "namespace",
        "delegate",
    ],
    funcs: &[],
    extra_modifiers: &[
        "internal", "readonly", "virtual", "override", "abstract", "sealed", "static", "extern",
        "unsafe", "volatile",
    ],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const KOTLIN_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_KOTLIN,
    types: &["class", "interface", "enum", "object", "typealias"],
    funcs: &["fun"],
    extra_modifiers: &["boss", "crossinline", "noinline", "vararg", "lateinit"],
    method_heuristic: false,
    arrow_functions: false,
};

pub(crate) const SWIFT_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_SWIFT,
    types: &[
        "class",
        "struct",
        "enum",
        "protocol",
        "extension",
        "actor",
        "typealias",
    ],
    funcs: &["func"],
    extra_modifiers: &[
        "nonisolated",
        "indirect",
        "weak",
        "unowned",
        "consuming",
        "borrowing",
    ],
    method_heuristic: false,
    arrow_functions: false,
};

pub(crate) const SCALA_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_SCALA,
    types: &["class", "trait", "object", "enum", "type"],
    funcs: &["def"],
    extra_modifiers: &[
        "case",
        "implicit",
        "lazy",
        "opaque",
        "transparent",
        "given",
        "using",
        "erased",
    ],
    method_heuristic: false,
    arrow_functions: false,
};

pub(crate) const GROOVY_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_GROOVY,
    types: &["class", "interface", "trait", "enum", "record"],
    funcs: &["def", "task"],
    extra_modifiers: &["synchronized", "transient", "abstract", "final"],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const DART_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_DART,
    types: &["class", "mixin", "enum", "extension", "typedef"],
    funcs: &[],
    extra_modifiers: &["base", "interface", "sealed", "augment", "when"],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const D_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_D,
    types: &[
        "class",
        "struct",
        "interface",
        "enum",
        "union",
        "template",
        "mixin",
        "namespace",
    ],
    funcs: &[],
    extra_modifiers: &[
        "pure",
        "nothrow",
        "@safe",
        "@trusted",
        "@system",
        "immutable",
        "shared",
        "__gshared",
        "auto",
        "scope",
        "lazy",
        "final",
        "override",
        "synchronized",
        "typedef",
    ],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const HAXE_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_HAXE,
    types: &["class", "interface", "enum", "typedef", "abstract"],
    funcs: &["function"],
    extra_modifiers: &["extern", "override", "dynamic", "inline"],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const PHP_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_PHP,
    types: &["class", "interface", "trait", "enum", "namespace"],
    funcs: &["function"],
    extra_modifiers: &[],
    method_heuristic: false,
    arrow_functions: false,
};

pub(crate) const JS_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_JS,
    types: &["class", "interface", "enum", "namespace", "module", "type"],
    funcs: &["function"],
    extra_modifiers: &["get", "set"],
    method_heuristic: true,
    arrow_functions: true,
};

pub(crate) const PROTO_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_PROTO,
    types: &["message", "enum", "service", "oneof", "extend"],
    funcs: &["rpc"],
    extra_modifiers: &["optional", "repeated", "required"],
    method_heuristic: false,
    arrow_functions: false,
};

pub(crate) const SOLIDITY_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_SOLIDITY,
    types: &["contract", "library", "interface", "struct", "enum"],
    funcs: &["function", "modifier", "event", "error"],
    extra_modifiers: &[
        "external",
        "internal",
        "private",
        "public",
        "pure",
        "view",
        "payable",
        "constant",
        "immutable",
        "anonymous",
        "indexed",
        "override",
        "virtual",
    ],
    method_heuristic: true,
    arrow_functions: false,
};

pub(crate) const THRIFT_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_THRIFT,
    types: &[
        "struct",
        "service",
        "enum",
        "union",
        "exception",
        "typedef",
        "senum",
    ],
    funcs: &[],
    extra_modifiers: &[],
    method_heuristic: false,
    arrow_functions: false,
};

pub(crate) const WGSL_SPEC: BraceSpec = BraceSpec {
    lex: &ends::LEX_WGSL,
    types: &["struct"],
    funcs: &["fn"],
    extra_modifiers: &["override", "alias"],
    method_heuristic: false,
    arrow_functions: false,
};

/// Outlines one brace-language file.
pub(crate) fn brace_outline(lines: &[&str], spec: &BraceSpec) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (i, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || trimmed.starts_with("*/")
            || trimmed.starts_with('#')
            || trimmed.starts_with("```")
        {
            continue;
        }
        if let Some(text) = declaration_for_line(trimmed, spec) {
            entries.push(Entry::new(i + 1, text));
        }
    }
    if !entries.is_empty() {
        let masked = ends::mask(lines, spec.lex);
        ends::brace_ends(lines, &masked, &mut entries, spec.arrow_functions);
    }
    entries
}

/// Classifies one trimmed, non-comment line of a brace language.
pub(crate) fn declaration_for_line(trimmed: &str, spec: &BraceSpec) -> Option<String> {
    let base = strip_modifiers(trimmed, &["export", "default", "declare"]);
    if spec.arrow_functions {
        if let Some(text) = arrow_decl(base) {
            return Some(text);
        }
    }
    let core = strip_modifiers(base, BASE_MODIFIERS);
    let core = strip_modifiers(core, spec.extra_modifiers);
    // Swift type-level functions: `class func make() ...`.
    let core = if let Some(rest) = core.strip_prefix("class ") {
        if spec.funcs.iter().any(|f| after_keyword(rest, f).is_some()) {
            rest.trim_start()
        } else {
            core
        }
    } else {
        core
    };
    // Haxe `abstract Meter(Int)`: `abstract` is a type keyword here, not a modifier.
    if spec.types.contains(&"abstract") {
        if let Some(rest) = after_keyword(base, "abstract") {
            let first = first_word(rest);
            if !matches!(
                first,
                "class" | "interface" | "enum" | "record" | "struct" | "trait"
            ) {
                let name = take_ident(rest);
                if !name.is_empty() {
                    return Some(format!("abstract {name}"));
                }
            }
        }
    }
    if let Some(text) = brace_decl(core, spec) {
        return Some(text);
    }
    if spec.method_heuristic {
        return method_decl(core);
    }
    None
}

fn brace_decl(text: &str, spec: &BraceSpec) -> Option<String> {
    for kw in spec.types {
        if let Some(rest) = after_keyword(text, kw) {
            if *kw == "class"
                && matches!(
                    first_word(rest),
                    "func"
                        | "var"
                        | "let"
                        | "subscript"
                        | "init"
                        | "static"
                        | "override"
                        | "final"
                        | "public"
                        | "private"
                        | "internal"
                        | "open"
                        | "nonisolated"
                )
            {
                continue;
            }
            let rest = if *kw == "enum" {
                after_keyword(rest, "class")
                    .or_else(|| after_keyword(rest, "struct"))
                    .unwrap_or(rest)
            } else {
                rest
            };
            let name = if matches!(*kw, "namespace" | "module") {
                take_ident_extra(rest, ".")
            } else {
                take_ident(rest)
            };
            if !name.is_empty() {
                return Some(format!("{kw} {name}"));
            }
        }
    }
    for kw in spec.funcs {
        if let Some(rest) = after_keyword(text, kw) {
            let rest = rest
                .strip_prefix('*')
                .or_else(|| rest.strip_prefix('&'))
                .unwrap_or(rest)
                .trim_start();
            let name = take_ident(rest);
            if !name.is_empty() {
                return Some(format!("{kw} {name}"));
            }
        }
    }
    None
}

/// `const f = (...) => ...` / `const f = function ...` declarations.
fn arrow_decl(text: &str) -> Option<String> {
    let rest = ["const ", "let ", "var "]
        .iter()
        .find_map(|kw| text.strip_prefix(kw))?;
    let rest = rest.trim_start();
    let name = take_ident(rest);
    if name.is_empty() {
        return None;
    }
    let tail = rest[name.len()..].trim_start();
    let tail = tail.strip_prefix('=')?;
    if tail.contains("=>") || tail.trim_start().contains("function") {
        Some(format!("fn {name}"))
    } else {
        None
    }
}

/// Heuristic method/function line: a line whose head before `(` ends with a plain
/// identifier and whose tail after `)` opens a body (`void run() {`, `render() {`).
fn method_decl(text: &str) -> Option<String> {
    let open = text.find('(')?;
    let close = text[open..].find(')')? + open;
    if !text[close + 1..].contains('{') {
        return None;
    }
    let head = text[..open].trim_end();
    if head.is_empty() || head.contains('=') || head.contains('.') {
        return None;
    }
    let name = head.rsplit(char::is_whitespace).next().unwrap_or("");
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '~')
    {
        return None;
    }
    const CONTROL: &[&str] = &[
        "if",
        "for",
        "foreach",
        "while",
        "switch",
        "catch",
        "else",
        "return",
        "new",
        "do",
        "try",
        "match",
        "when",
        "with",
        "lock",
        "throw",
        "await",
        "yield",
        "case",
        "using",
        "synchronized",
        "sizeof",
        "delete",
        "elseif",
    ];
    if CONTROL.contains(&name) {
        return None;
    }
    Some(name.to_string())
}
