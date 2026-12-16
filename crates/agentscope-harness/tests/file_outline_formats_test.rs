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
        &["L4: # Title", "L12: ## Section", "L14: ### Deep"],
    );
}

#[test]
fn markdown_outline_handles_tilde_fences_crlf_and_unclosed_fences() {
    let tilde = "# A\n~~~\n# B\n~~~\n## C\n";
    assert_outline("/a.md", tilde, &["L1: # A", "L5: ## C"]);

    let unclosed = "# A\n```\n# B\n## C\n";
    assert_outline("/b.md", unclosed, &["L1: # A"]);

    let crlf = "# Title\r\n## Sub\r\n";
    assert_outline("/c.md", crlf, &["L1: # Title", "L2: ## Sub"]);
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
        &["L2: H1 Title", "L5: H2 Section", "L8: H3 Sub"],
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
        &["L1: = Document Title", "L3: == Section One", "L11: === Sub"],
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
        &["L3: * Heading One", "L4: ** Sub", "L10: *** Deep"],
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
            "L3: \\section{Intro}",
            "L4: \\subsection{Starred}",
            "L5: \\subsubsection{Long Title}",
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
            "L4: key nested",
            "L8: key list",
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
            "L3: key services",
            "L6: key quoted: key",
            "L7: key list",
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
            "L6: table [package]",
            "L12: table [dependencies]",
            "L14: table [[bin]]",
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
            "L2: section server",
            "L3: key host",
            "L4: key port",
            "L6: section db",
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
            "L3: target all",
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
            "L6: function setup_defaults",
            "L8: macro print_var",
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
            "L2: FROM rust:1.80 AS builder",
            "L5: FROM debian:bookworm-slim",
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
            "L1: terraform",
            "L4: resource aws_s3_bucket.logs",
            "L7: data aws_caller_identity.current",
            "L8: variable region",
            "L11: output bucket_id",
            "L14: module network",
            "L17: provider aws",
            "L20: locals",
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
            "L1: template",
            "L5: script setup lang=\"ts\"",
            "L8: function inc",
            "L13: style scoped",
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
        &["L1: script lang=\"ts\"", "L3: function greet", "L8: style"],
    );
}
