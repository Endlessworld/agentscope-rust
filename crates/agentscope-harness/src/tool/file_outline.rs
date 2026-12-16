//! Line-oriented structural outline for `read_file` in outline mode.
//!
//! [`render`] dispatches by file name / extension to a parser that lists the file's
//! declarations with 1-based line numbers: markdown headings, source declarations
//! (types, functions, methods), data-format keys, and so on. Multi-line declarations
//! print as `Lstart-end: text`; single-line ones as `Lline: text`. Pure text
//! functions so every filesystem backend renders the same outline.

mod brace;
mod data;
mod ends;
mod languages;
mod markup;
mod shared;

use brace::BraceSpec;
use languages::KeywordSpec;
use shared::{Entry, OutlineFn};

/// Outline entries past this count are dropped with a truncation notice.
const MAX_ENTRIES: usize = 200;
/// Files larger than this skip the outline scan.
const MAX_BYTES: usize = 2 * 1024 * 1024;

/// How a classified path is rendered.
enum Target {
    /// A dedicated parser over the file's lines.
    Parser(OutlineFn),
    /// One of the generic brace-language specs.
    Brace(&'static BraceSpec),
    /// One of the generic keyword-prefixed specs.
    Keywords(&'static KeywordSpec),
}

/// Whether `read_file` can outline this path (decided by file name / extension).
pub fn supports(path: &str) -> bool {
    classify(path).is_some()
}

/// Renders the outline of `content` for `path`.
pub fn render(path: &str, content: &str) -> String {
    if content.len() > MAX_BYTES {
        return format!(
            "OUTLINE unavailable: {} bytes exceeds the {MAX_BYTES}-byte outline limit; read with offset/limit or mode=\"content\".",
            content.len()
        );
    }
    let lines: Vec<&str> = content.lines().collect();
    let entries = match classify(path) {
        Some(Target::Parser(parser)) => parser(&lines),
        Some(Target::Brace(spec)) => brace::brace_outline(&lines, spec),
        Some(Target::Keywords(spec)) => languages::keywords_outline(&lines, spec),
        None => Vec::new(),
    };
    format_outline(lines.len(), entries)
}

fn format_outline(line_count: usize, entries: Vec<Entry>) -> String {
    let total = entries.len();
    let mut out = format!(
        "OUTLINE ({line_count} lines; use offset/limit or mode=\"content\" to read content)"
    );
    if total == 0 {
        out.push_str("\n(no structure found)");
        return out;
    }
    for entry in entries.into_iter().take(MAX_ENTRIES) {
        if entry.end > entry.line {
            out.push_str(&format!("\nL{}-{}: {}", entry.line, entry.end, entry.text));
        } else {
            out.push_str(&format!("\nL{}: {}", entry.line, entry.text));
        }
    }
    if total > MAX_ENTRIES {
        out.push_str(&format!(
            "\n(Truncated: showing {MAX_ENTRIES} of {total} outline entries. Use offset/limit to read a section.)"
        ));
    }
    out
}

/// Classifies a path by well-known file name first, then by extension.
fn classify(path: &str) -> Option<Target> {
    use brace::*;
    use data::*;
    use languages::*;
    use markup::*;

    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower_name = file_name.to_ascii_lowercase();

    // File-name conventions win over the extension table.
    match lower_name.as_str() {
        "makefile" | "gnumakefile" => return Some(Target::Parser(makefile_outline)),
        "dockerfile" | "containerfile" => return Some(Target::Parser(dockerfile_outline)),
        "cmakelists.txt" => return Some(Target::Parser(cmake_outline)),
        "rakefile" | "gemfile" | "guardfile" | "podfile" | "vagrantfile" | "brewfile"
        | "fastfile" => return Some(Target::Keywords(&RUBY_SPEC)),
        "vimrc" | ".vimrc" => return Some(Target::Keywords(&VIM_SPEC)),
        ".bashrc" | ".bash_profile" | ".bash_logout" | ".profile" | ".zshrc" | ".zprofile"
        | ".zshenv" => return Some(Target::Parser(shell_outline)),
        ".editorconfig" => return Some(Target::Parser(ini_outline)),
        _ => {}
    }
    if lower_name.starts_with(".env") {
        return Some(Target::Parser(ini_outline));
    }
    if lower_name.starts_with("makefile.") || lower_name.starts_with("gnumakefile.") {
        return Some(Target::Parser(makefile_outline));
    }
    if lower_name.starts_with("dockerfile.")
        || lower_name.starts_with("containerfile.")
        || lower_name.ends_with(".dockerfile")
    {
        return Some(Target::Parser(dockerfile_outline));
    }

    let ext = lower_name.rsplit_once('.').map(|(_, ext)| ext)?;
    Some(match ext {
        // ---- markup / prose ----
        "md" | "markdown" | "mdx" | "mdown" | "mkd" | "mkdn" => Target::Parser(markdown_outline),
        "rst" | "rest" => Target::Parser(rst_outline),
        "adoc" | "asciidoc" | "asc" => Target::Parser(asciidoc_outline),
        "org" => Target::Parser(org_outline),
        "tex" | "latex" | "ltx" | "sty" => Target::Parser(latex_outline),
        "html" | "htm" | "xhtml" | "shtml" => Target::Parser(html_outline),
        "xml" | "xsl" | "xslt" | "xsd" | "svg" | "xaml" | "plist" | "csproj" | "props"
        | "targets" | "resx" | "wsdl" | "rss" | "atom" => Target::Parser(xml_outline),

        // ---- brace languages ----
        "java" => Target::Brace(&JAVA_SPEC),
        "kt" | "kts" => Target::Brace(&KOTLIN_SPEC),
        "scala" | "sc" => Target::Brace(&SCALA_SPEC),
        "groovy" | "gradle" | "gvy" => Target::Brace(&GROOVY_SPEC),
        "cs" => Target::Brace(&CSHARP_SPEC),
        "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hxx" | "hh" | "h++" | "inl" | "ipp"
        | "tpp" | "ino" | "glsl" | "vert" | "frag" | "geom" | "comp" | "hlsl" | "metal" => {
            Target::Brace(&CPP_SPEC)
        }
        "wgsl" => Target::Brace(&WGSL_SPEC),
        "d" => Target::Brace(&D_SPEC),
        "hx" => Target::Brace(&HAXE_SPEC),
        "php" | "phtml" => Target::Brace(&PHP_SPEC),
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Target::Brace(&JS_SPEC),
        "proto" => Target::Brace(&PROTO_SPEC),
        "sol" => Target::Brace(&SOLIDITY_SPEC),
        "thrift" => Target::Brace(&THRIFT_SPEC),
        "dart" => Target::Brace(&DART_SPEC),
        "swift" => Target::Brace(&SWIFT_SPEC),

        // ---- language-specific parsers and keyword families ----
        "rs" => Target::Parser(rust_outline),
        "go" => Target::Parser(go_outline),
        "py" | "pyi" | "pyw" | "pyx" | "pxd" => Target::Keywords(&PYTHON_SPEC),
        "rb" | "rake" | "ru" | "gemspec" => Target::Keywords(&RUBY_SPEC),
        "ex" | "exs" => Target::Keywords(&ELIXIR_SPEC),
        "erl" | "hrl" => Target::Parser(erlang_outline),
        "jl" => Target::Parser(julia_outline),
        "lua" => Target::Parser(lua_outline),
        "pl" | "pm" => Target::Keywords(&PERL_SPEC),
        "r" => Target::Parser(r_outline),
        "ps1" | "psm1" | "psd1" => Target::Keywords(&POWERSHELL_SPEC),
        "vim" => Target::Keywords(&VIM_SPEC),
        "awk" => Target::Keywords(&AWK_SPEC),
        "tcl" | "tk" => Target::Keywords(&TCL_SPEC),
        "nim" => Target::Parser(nim_outline),
        "hs" | "lhs" => Target::Parser(haskell_outline),
        "ml" | "mli" => Target::Parser(ocaml_outline),
        "fs" | "fsi" | "fsx" | "fsscript" => Target::Parser(fsharp_outline),
        "clj" | "cljs" | "cljc" | "cljd" | "el" | "lisp" | "lsp" | "cl" | "scm" | "ss" | "rkt" => {
            Target::Parser(lisp_outline)
        }
        "sql" => Target::Parser(sql_outline),
        "sh" | "bash" | "zsh" | "ksh" | "fish" | "ash" | "dash" => Target::Parser(shell_outline),
        "bat" | "cmd" => Target::Parser(batch_outline),
        "asm" | "s" | "nasm" | "masm" => Target::Parser(assembly_outline),
        "v" | "sv" | "svh" | "vh" => Target::Parser(verilog_outline),
        "vhd" | "vhdl" => Target::Parser(vhdl_outline),
        "f" | "f90" | "f95" | "f03" | "f08" | "for" | "fpp" => Target::Parser(fortran_outline),
        "vb" | "vbs" => Target::Parser(vb_outline),
        "pas" | "pp" | "dpr" | "dpk" => Target::Parser(pascal_outline),
        "m" | "mm" => Target::Parser(objc_matlab_outline),
        "zig" => Target::Parser(zig_outline),
        "gql" | "graphql" | "graphqls" => Target::Parser(graphql_outline),

        // ---- data / config / build ----
        "json" | "jsonc" | "json5" | "geojson" | "webmanifest" | "har" => {
            Target::Parser(json_outline)
        }
        "yaml" | "yml" => Target::Parser(yaml_outline),
        "toml" => Target::Parser(toml_outline),
        "ini" | "cfg" | "conf" | "properties" | "env" | "editorconfig" => {
            Target::Parser(ini_outline)
        }
        "tf" | "tfvars" | "hcl" => Target::Parser(terraform_outline),
        "mk" | "make" => Target::Parser(makefile_outline),
        "cmake" => Target::Parser(cmake_outline),
        "dockerfile" => Target::Parser(dockerfile_outline),
        "vue" | "svelte" => Target::Parser(sfc_outline),
        _ => return None,
    })
}
