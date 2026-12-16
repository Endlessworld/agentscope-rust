//! Outline coverage for markup, configuration/data formats and path classification.

use agentscope_harness::tool::file_outline::{render, supports};

fn lines(path: &str, content: &str) -> Vec<String> {
    render(path, content)
        .lines()
        .filter(|line| line.starts_with('L'))
        .map(str::to_string)
        .collect()
}

fn assert_outline(path: &str, content: &str, expected: &[&str]) {
    assert_eq!(
        lines(path, content),
        expected,
        "outline mismatch for {path}"
    );
}

#[test]
fn classifier_covers_every_supported_extension_and_filename() {
    let supported = [
        // markup
        "README.md",
        "doc.markdown",
        "doc.mdx",
        "README.MD",
        "doc.rst",
        "doc.adoc",
        "notes.org",
        "paper.tex",
        "index.html",
        "config.xml",
        "App.vue",
        "App.svelte",
        // brace languages
        "Main.java",
        "App.kt",
        "build.gradle.kts",
        "Foo.scala",
        "build.gradle",
        "Program.cs",
        "main.c",
        "lib.h",
        "lib.hpp",
        "main.cpp",
        "main.cc",
        "main.cxx",
        "shader.glsl",
        "shader.wgsl",
        "app.d",
        "Main.hx",
        "index.php",
        "app.js",
        "app.jsx",
        "app.mjs",
        "app.ts",
        "app.tsx",
        "app.mts",
        "app.proto",
        "Token.sol",
        "api.thrift",
        "main.dart",
        "App.swift",
        // language-specific / keyword families
        "main.rs",
        "main.go",
        "app.py",
        "stub.pyi",
        "app.rb",
        "mix.exs",
        "foo.erl",
        "foo.hrl",
        "script.jl",
        "init.lua",
        "script.pl",
        "mod.pm",
        "analysis.r",
        "build.ps1",
        "init.vim",
        "script.awk",
        "script.tcl",
        "mod.nim",
        "Main.hs",
        "main.ml",
        "main.mli",
        "Program.fs",
        "core.clj",
        "app.cljs",
        "init.el",
        "foo.lisp",
        "foo.scm",
        "foo.rkt",
        "schema.sql",
        "run.sh",
        "run.bash",
        "run.zsh",
        "run.fish",
        "run.bat",
        "run.cmd",
        "boot.asm",
        "main.s",
        "top.v",
        "top.sv",
        "top.vhd",
        "top.vhdl",
        "main.f90",
        "main.f",
        "Program.vb",
        "Unit1.pas",
        "main.dpr",
        "main.m",
        "main.mm",
        "main.zig",
        "schema.graphql",
        "query.gql",
        // data / config / build + well-known names
        "package.json",
        "tsconfig.jsonc",
        "docker-compose.yml",
        "config.yaml",
        "Cargo.toml",
        "app.ini",
        "config.properties",
        "settings.cfg",
        "app.conf",
        ".env",
        ".env.local",
        ".env.example",
        "main.tf",
        "vars.tfvars",
        "main.hcl",
        "rules.mk",
        "CMakeLists.txt",
        "helper.cmake",
        "Dockerfile",
        "Containerfile",
        "web.dockerfile",
        "Dockerfile.prod",
        "Makefile",
        "GNUmakefile",
        "makefile.dev",
        "Rakefile",
        "Gemfile",
        ".bashrc",
        ".zshrc",
        ".vimrc",
        ".editorconfig",
        // path spelling and case
        "SRC\\MAIN.RS",
        "C:\\repo\\Makefile",
    ];
    for path in supported {
        assert!(supports(path), "expected outline support for {path}");
    }
    let unsupported = [
        "notes.txt",
        "data.bin",
        "image.png",
        "archive.tar.gz",
        "no_extension",
        ".gitignore",
        "LICENSE",
        "",
    ];
    for path in unsupported {
        assert!(!supports(path), "expected no outline support for {path}");
    }
}

// ------------------------------------------------------------------ Markdown --

#[test]
fn markdown_outline_lists_headings_and_skips_non_headings() {
    let content = concat!(
        "---\ntitle: x\n---\n",
        "# Title\n\n",
        "text\n\n",
        "```md\n# not a heading\n```\n\n",
        "## Section ##\n\n",
        "### Deep\n\n",
        "####### Seven\n",
        "#nospace\n",
        "    # indented code\n"
    );
    assert_outline(
        "/doc.md",
        content,
        &["L4-18: # Title", "L12-18: ## Section", "L14-18: ### Deep"],
    );
}

#[test]
fn markdown_outline_handles_tilde_fences_crlf_and_unclosed_fences() {
    let tilde = "# A\n~~~\n# B\n~~~\n## C\n";
    assert_outline("/a.md", tilde, &["L1-5: # A", "L5: ## C"]);

    let unclosed = "# A\n```\n# B\n## C\n";
    assert_outline("/b.md", unclosed, &["L1-4: # A"]);

    let crlf = "# Title\r\n## Sub\r\n";
    assert_outline("/c.md", crlf, &["L1-2: # Title", "L2: ## Sub"]);
}

#[test]
fn markdown_outline_reports_no_structure_for_empty_or_plain_text() {
    let empty = render("/doc.md", "");
    assert!(empty.starts_with("OUTLINE (0 lines;"), "{empty}");
    assert!(empty.contains("(no structure found)"), "{empty}");
    let plain = render("/doc.md", "just text\nno headings");
    assert!(plain.contains("(no structure found)"), "{plain}");
}

// --------------------------------------------- RST / AsciiDoc / Org / LaTeX --

#[test]
fn rst_outline_handles_underline_and_overline_headings() {
    let content = concat!(
        "======\n",
        "Title\n",
        "======\n",
        "\n",
        "Section\n",
        "-------\n",
        "\n",
        "Sub\n",
        "~~~\n",
        "\n",
        "A paragraph without an underline\n"
    );
    assert_outline(
        "/doc.rst",
        content,
        &["L2-11: H1 Title", "L5-11: H2 Section", "L8-11: H3 Sub"],
    );
}

#[test]
fn asciidoc_outline_skips_listing_blocks() {
    let content = concat!(
        "= Document Title\n\n",
        "== Section One\n\n",
        "[source,rust]\n",
        "----\n",
        "fn not_heading() {}\n",
        "= not a heading\n",
        "----\n\n",
        "=== Sub\n"
    );
    assert_outline(
        "/doc.adoc",
        content,
        &[
            "L1-11: = Document Title",
            "L3-11: == Section One",
            "L11: === Sub",
        ],
    );
}

#[test]
fn org_outline_skips_source_blocks() {
    let content = concat!(
        "#+TITLE: Notes\n\n",
        "* Heading One\n",
        "** Sub\n\n",
        "#+begin_src rust\n",
        "* not a heading\n",
        "#+end_src\n\n",
        "*** Deep\n"
    );
    assert_outline(
        "/notes.org",
        content,
        &["L3-10: * Heading One", "L4-10: ** Sub", "L10: *** Deep"],
    );
}

#[test]
fn latex_outline_lists_section_commands_and_ignores_comments_and_unknown_cmds() {
    let content = concat!(
        "\\documentclass{article}\n",
        "% \\section{Commented}\n",
        "\\section{Intro}\n",
        "\\subsection*{Starred}\n",
        "\\subsubsection[Short]{Long Title}\n",
        "\\sectionmark{Not a heading}\n"
    );
    assert_outline(
        "/paper.tex",
        content,
        &[
            "L3-6: \\section{Intro}",
            "L4-6: \\subsection{Starred}",
            "L5-6: \\subsubsection{Long Title}",
        ],
    );
}

// ---------------------------------------------------------------- HTML / XML --

#[test]
fn html_outline_lists_headings_and_ids_and_skips_comments_and_script_text() {
    let content = concat!(
        "<!DOCTYPE html>\n",
        "<html>\n",
        "<head><title>Demo</title></head>\n",
        "<body>\n",
        "  <h1 id=\"top\">Title</h1>\n",
        "  <h2>Subtitle</h2>\n",
        "  <div id=\"app\" class=\"main\">body</div>\n",
        "  <!-- <h2>commented</h2> -->\n",
        "  <!-- multi\n",
        "       line <h2>still commented</h2> -->\n",
        "  <p name=\"ignored\">x</p>\n",
        "  <span class=\"no-id\">y</span>\n",
        "  <script>\n",
        "    const s = \"<h2>not a heading</h2>\";\n",
        "  </script>\n",
        "</body>\n",
        "</html>\n"
    );
    assert_outline(
        "/index.html",
        content,
        &["L5: h1 Title", "L6: h2 Subtitle", "L7: div#app"],
    );
}

#[test]
fn xml_outline_lists_elements_with_id_or_name_attributes() {
    let content = concat!(
        "<?xml version=\"1.0\"?>\n",
        "<!-- comment -->\n",
        "<project name=\"demo\">\n",
        "  <item id=\"first\"/>\n",
        "  <item id=\"second\" name=\"dup\"/>\n",
        "  <use x:Name=\"Typed\" xmlns:x=\"urn:x\"/>\n",
        "  <plain>text</plain>\n",
        "</project>\n"
    );
    assert_outline(
        "/config.xml",
        content,
        &[
            "L3: project demo",
            "L4: item first",
            "L5: item second",
            "L6: use Typed",
        ],
    );
}

// --------------------------------------------------------------------- JSON --

#[test]
fn json_outline_lists_top_level_keys_only() {
    let content = concat!(
        "{\n",
        "  \"name\": \"demo\",\n",
        "  \"version\": 1,\n",
        "  \"nested\": {\n",
        "    \"inner\": true,\n",
        "    \"deep\": {\"k\": 1}\n",
        "  },\n",
        "  \"list\": [\n",
        "    {\"id\": 1},\n",
        "    {\"id\": 2}\n",
        "  ],\n",
        "  \"escaped \\\"quote\\\"\": \"x\",\n",
        "  \"数组键\": \"值\"\n",
        "}\n"
    );
    assert_outline(
        "/package.json",
        content,
        &[
            "L2: key name",
            "L3: key version",
            "L4-7: key nested",
            "L8-11: key list",
            "L12: key escaped \"quote\"",
            "L13: key 数组键",
        ],
    );
}

#[test]
fn json_outline_ignores_root_arrays() {
    let content = "[\n  {\"id\": 1},\n  {\"id\": 2}\n]\n";
    assert_outline("/data.json", content, &[]);
}

// --------------------------------------------------------------------- YAML --

#[test]
fn yaml_outline_lists_top_level_keys() {
    let content = concat!(
        "# top comment\n",
        "name: demo\n",
        "services: # comment\n",
        "  web:\n",
        "    image: nginx\n",
        "\"quoted: key\": value\n",
        "list:\n",
        "  - a: 1\n",
        "plain scalar line\n",
        "---\n",
        "second: doc\n"
    );
    assert_outline(
        "/docker-compose.yml",
        content,
        &[
            "L2: key name",
            "L3-5: key services",
            "L6: key quoted: key",
            "L7-9: key list",
            "L11: key second",
        ],
    );
}

// --------------------------------------------------------------------- TOML --

#[test]
fn toml_outline_lists_tables_and_leading_top_level_keys() {
    let content = concat!(
        "# comment\n",
        "title = \"Demo\"\n",
        "owner.name = \"alice\"\n",
        "version = \"1.0.0\"\n\n",
        "[package]\n",
        "name = \"demo\"\n",
        "description = \"\"\"\n",
        "multi = line\n",
        "\"\"\"\n\n",
        "[dependencies]\n",
        "serde = \"1\"\n",
        "[[bin]]\n",
        "name = \"app\"\n"
    );
    assert_outline(
        "/Cargo.toml",
        content,
        &[
            "L2: key title",
            "L3: key owner.name",
            "L4: key version",
            "L6-10: table [package]",
            "L12-13: table [dependencies]",
            "L14-15: table [[bin]]",
        ],
    );
}

// ---------------------------------------------------------- INI / dotenv --

#[test]
fn ini_outline_lists_sections_and_keys() {
    let content = concat!(
        "; comment\n",
        "[server]\n",
        "host = localhost\n",
        "port=8080\n",
        "# another comment\n",
        "[db]\n",
        "url = postgres://localhost/demo\n",
        "enabled = true\n"
    );
    assert_outline(
        "/app.ini",
        content,
        &[
            "L2-5: section server",
            "L3: key host",
            "L4: key port",
            "L6-8: section db",
            "L7: key url",
            "L8: key enabled",
        ],
    );
}

#[test]
fn dotenv_files_are_outlined_as_keys() {
    let content = "# env\nAPP_NAME=demo\nAPP_PORT=3000\n";
    assert_outline("/.env", content, &["L2: key APP_NAME", "L3: key APP_PORT"]);
}

// ------------------------------------------------------- Make / CMake / Docker --

#[test]
fn makefile_outline_lists_targets_and_skips_assignments_and_recipes() {
    let content = concat!(
        "CC := gcc\n",
        "CFLAGS += -O2\n",
        "all: build test\n",
        "\t@echo hi\n",
        "\t$(CC) -o app\n",
        "build:\n",
        "test: all\n",
        ".PHONY: all build\n",
        "src/%.o: src/%.c\n"
    );
    assert_outline(
        "/repo/Makefile",
        content,
        &[
            "L3-5: target all",
            "L6: target build",
            "L7: target test",
            "L8: target .PHONY",
            "L9: target src/%.o",
        ],
    );
}

#[test]
fn cmake_outline_lists_commands() {
    let content = concat!(
        "cmake_minimum_required(VERSION 3.20)\n",
        "project(demo LANGUAGES CXX)\n",
        "add_executable(app main.cc)\n",
        "add_library(core STATIC a.cc)\n\n",
        "function(setup_defaults target)\n",
        "endfunction()\n",
        "macro(print_var var)\n",
        "endmacro()\n"
    );
    assert_outline(
        "/repo/CMakeLists.txt",
        content,
        &[
            "L2: project demo",
            "L3: add_executable app",
            "L4: add_library core",
            "L6-7: function setup_defaults",
            "L8-9: macro print_var",
        ],
    );
    assert!(supports("/repo/helper.cmake"));
}

#[test]
fn dockerfile_outline_lists_stages() {
    let content = concat!(
        "# syntax=docker/dockerfile:1\n",
        "FROM rust:1.80 AS builder\n",
        "WORKDIR /app\n",
        "RUN cargo build --release\n",
        "FROM debian:bookworm-slim\n",
        "COPY --from=builder /app/target/release/app /usr/local/bin/app\n",
        "ENTRYPOINT [\"app\"]\n"
    );
    assert_outline(
        "/repo/Dockerfile",
        content,
        &[
            "L2-4: FROM rust:1.80 AS builder",
            "L5-7: FROM debian:bookworm-slim",
        ],
    );
    assert!(supports("/repo/web.dockerfile"));
    assert!(supports("/repo/Dockerfile.prod"));
}

// ---------------------------------------------------------------- Terraform --

#[test]
fn terraform_outline_lists_blocks() {
    let content = concat!(
        "terraform {\n",
        "  required_version = \">= 1.5\"\n",
        "}\n",
        "resource \"aws_s3_bucket\" \"logs\" {\n",
        "  bucket = \"x\"\n",
        "}\n",
        "data \"aws_caller_identity\" \"current\" {}\n",
        "variable \"region\" {\n",
        "  default = \"us-east-1\"\n",
        "}\n",
        "output \"bucket_id\" {\n",
        "  value = aws_s3_bucket.logs.id\n",
        "}\n",
        "module \"network\" {\n",
        "  source = \"./modules/net\"\n",
        "}\n",
        "provider \"aws\" {\n",
        "  region = var.region\n",
        "}\n",
        "locals {\n",
        "  env = \"dev\"\n",
        "}\n",
        "# comment\n"
    );
    assert_outline(
        "/main.tf",
        content,
        &[
            "L1-3: terraform",
            "L4-6: resource aws_s3_bucket.logs",
            "L7: data aws_caller_identity.current",
            "L8-10: variable region",
            "L11-13: output bucket_id",
            "L14-16: module network",
            "L17-19: provider aws",
            "L20-22: locals",
        ],
    );
}

// ---------------------------------------------------------- Vue / Svelte --

#[test]
fn vue_outline_lists_blocks_and_script_declarations_with_absolute_lines() {
    let content = concat!(
        "<template>\n",
        "  <h1>{{ title }}</h1>\n",
        "</template>\n\n",
        "<script setup lang=\"ts\">\n",
        "import { ref } from 'vue';\n",
        "const count = ref(0);\n",
        "function inc() {\n",
        "  count.value++;\n",
        "}\n",
        "</script>\n\n",
        "<style scoped>\n",
        ".a { color: red; }\n",
        "</style>\n"
    );
    assert_outline(
        "/App.vue",
        content,
        &[
            "L1-3: template",
            "L5-11: script setup lang=\"ts\"",
            "L8-10: function inc",
            "L13-15: style scoped",
        ],
    );
}

#[test]
fn svelte_outline_lists_script_and_style_blocks() {
    let content = concat!(
        "<script lang=\"ts\">\n",
        "  export let name: string;\n",
        "  function greet() {\n",
        "    return name;\n",
        "  }\n",
        "</script>\n\n",
        "<style>\n",
        "  h1 { color: red; }\n",
        "</style>\n"
    );
    assert_outline(
        "/App.svelte",
        content,
        &[
            "L1-6: script lang=\"ts\"",
            "L3-5: function greet",
            "L8-10: style",
        ],
    );
}

// ------------------------------------------------------- Range regressions --

#[test]
fn markdown_outline_heading_ranges_stop_at_same_or_higher_levels() {
    let content = concat!(
        "# Top\n",
        "## Sub\n",
        "\n",
        "### Deep\n",
        "text\n",
        "## Next\n",
        "# Other\n",
        "tail\n"
    );
    assert_outline(
        "/ranges.md",
        content,
        &[
            "L1-6: # Top",
            "L2-5: ## Sub",
            "L4-5: ### Deep",
            "L6: ## Next",
            "L7-8: # Other",
        ],
    );
}

#[test]
fn markdown_outline_heading_ranges_trim_trailing_blanks_and_reach_eof() {
    // Trailing blanks are trimmed back to the heading line itself.
    assert_outline("/solo.md", "# Solo\n\n\n", &["L1: # Solo"]);

    let content = concat!("# A\n", "## B\n", "\n", "# C\n", "\n", "body\n");
    assert_outline("/trim.md", content, &["L1-2: # A", "L2: ## B", "L4-6: # C"]);
}

#[test]
fn json_outline_ranges_follow_multiline_values_and_keep_inline_objects_single_line() {
    let content = concat!(
        "{\n",
        "  \"a\": {\n",
        "    \"b\": {\n",
        "      \"c\": [1, 2]\n",
        "    }\n",
        "  },\n",
        "  \"d\": [\n",
        "    {\"x\": 1}\n",
        "  ],\n",
        "  \"e\": {\"inline\": true},\n",
        "  \"f\": \"scalar\"\n",
        "}\n"
    );
    assert_outline(
        "/ranges.json",
        content,
        &["L2-6: key a", "L7-9: key d", "L10: key e", "L11: key f"],
    );
}

#[test]
fn yaml_outline_key_ranges_stop_at_next_key_or_document_marker() {
    let content = concat!(
        "first: 1\n",
        "second:\n",
        "  nested: true\n",
        "  more: 2\n",
        "\n",
        "third:\n",
        "- a\n",
        "- b\n",
        "---\n",
        "doc: after\n"
    );
    assert_outline(
        "/ranges.yaml",
        content,
        &[
            "L1: key first",
            "L2-4: key second",
            "L6-8: key third",
            "L10: key doc",
        ],
    );
}

#[test]
fn toml_outline_table_and_multiline_value_ranges() {
    let content = concat!(
        "title = \"Demo\"\n",
        "deps = [\n",
        "  \"serde\",\n",
        "  \"tokio\",\n",
        "]\n",
        "notes = \"\"\"\n",
        "multi\n",
        "line\n",
        "\"\"\"\n",
        "inline = { a = 1, b = 2 }\n",
        "\n",
        "[package]\n",
        "name = \"demo\"\n",
        "\n",
        "\n",
        "[dependencies]\n",
        "serde = \"1\"\n"
    );
    assert_outline(
        "/ranges.toml",
        content,
        &[
            "L1: key title",
            "L2-5: key deps",
            "L6-9: key notes",
            "L10: key inline",
            "L12-13: table [package]",
            "L16-17: table [dependencies]",
        ],
    );
}

#[test]
fn ini_outline_sections_span_until_the_next_section() {
    let content = concat!(
        "top = 1\n",
        "[a]\n",
        "x = 1\n",
        "\n",
        "\n",
        "[b]\n",
        "y = 2\n"
    );
    assert_outline(
        "/ranges.ini",
        content,
        &[
            "L1: key top",
            "L2-3: section a",
            "L3: key x",
            "L6-7: section b",
            "L7: key y",
        ],
    );
}

#[test]
fn makefile_outline_target_ranges_cover_recipes_and_continuations() {
    let content = concat!(
        "all: build\n",
        "\t@echo one\n",
        "\t@echo two \\\n",
        "  continued\n",
        "\n",
        "build:\n",
        "\t$(CC) -o app\n",
        "\n",
        "clean:\n",
        "\trm -f app\n"
    );
    assert_outline(
        "/Makefile",
        content,
        &[
            "L1-4: target all",
            "L6-7: target build",
            "L9-10: target clean",
        ],
    );
}

#[test]
fn cmake_outline_ranges_cover_nested_blocks_and_multiline_calls() {
    let content = concat!(
        "project(demo\n",
        "  VERSION 1.0\n",
        ")\n",
        "add_executable(app\n",
        "  main.cc\n",
        "  util.cc\n",
        ")\n",
        "function(outer arg)\n",
        "  message(\"(not a paren)\")\n",
        "  macro(inner)\n",
        "  endmacro()\n",
        "endfunction()\n"
    );
    assert_outline(
        "/repo/CMakeLists.txt",
        content,
        &[
            "L1-3: project demo",
            "L4-7: add_executable app",
            "L8-12: function outer",
            "L10-11: macro inner",
        ],
    );
}

#[test]
fn dockerfile_outline_stage_ranges_end_before_the_next_from() {
    let content = concat!(
        "# syntax=docker/dockerfile:1\n",
        "FROM rust:1.80 AS builder\n",
        "WORKDIR /app\n",
        "\n",
        "# build stage\n",
        "RUN cargo build --release\n",
        "\n",
        "FROM debian:bookworm-slim\n",
        "COPY --from=builder /app/target/release/app /usr/local/bin/app\n",
        "ENTRYPOINT [\"app\"]\n"
    );
    assert_outline(
        "/repo/Dockerfile",
        content,
        &[
            "L2-6: FROM rust:1.80 AS builder",
            "L8-10: FROM debian:bookworm-slim",
        ],
    );
}

#[test]
fn terraform_outline_ranges_follow_braces_across_nested_blocks() {
    let content = concat!(
        "resource \"aws_instance\" \"web\" {\n",
        "  tags = {\n",
        "    Name = \"web\"\n",
        "  }\n",
        "  count = 1\n",
        "}\n",
        "\n",
        "locals {\n",
        "  x = 1\n",
        "}\n",
        "// trailing comment\n"
    );
    assert_outline(
        "/nested.tf",
        content,
        &["L1-6: resource aws_instance.web", "L8-10: locals"],
    );
}

#[test]
fn vue_outline_block_and_script_function_ranges() {
    let content = concat!(
        "<template>\n",
        "  <div>{{ n }}</div>\n",
        "</template>\n",
        "\n",
        "<script setup lang=\"ts\">\n",
        "const n = 1;\n",
        "function double() {\n",
        "  return n * 2;\n",
        "}\n",
        "</script>\n",
        "\n",
        "<style scoped />\n"
    );
    assert_outline(
        "/Range.vue",
        content,
        &[
            "L1-3: template",
            "L5-10: script setup lang=\"ts\"",
            "L7-9: function double",
            "L12: style scoped",
        ],
    );
}
