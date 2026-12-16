//! Outline coverage for supported programming languages.

use agentscope_harness::tool::file_outline::render;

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

// -------------------------------------------------------------------- Rust --

#[test]
fn rust_outline_lists_items_and_ignores_attributes_and_comments() {
    let content = concat!(
        "//! crate docs\n",
        "#[derive(Debug)]\n",
        "pub struct Foo<T> {\n",
        "    value: T,\n",
        "}\n",
        "pub(crate) async fn bar() -> u32 {\n",
        "    0\n",
        "}\n",
        "impl fmt::Display for Foo<u32> {\n",
        "    fn fmt(&self) {}\n",
        "}\n",
        "pub enum Kind { A, B }\n",
        "pub trait T {}\n",
        "pub mod inner;\n",
        "macro_rules! my_macro { () => {} }\n",
        "pub type Alias = u32;\n",
        "pub union U { a: u32 }\n",
        "unsafe impl Send for Foo<u32> {}\n"
    );
    assert_outline(
        "/src/lib.rs",
        content,
        &[
            "L3-5: struct Foo",
            "L6-8: fn bar",
            "L9-11: impl fmt::Display for Foo<u32>",
            "L10: fn fmt",
            "L12: enum Kind",
            "L13: trait T",
            "L14: mod inner",
            "L15: macro my_macro",
            "L16: type Alias",
            "L17: union U",
            "L18: impl Send for Foo<u32>",
        ],
    );
}

// ---------------------------------------------------------------------- Go --

#[test]
fn go_outline_lists_types_and_functions() {
    let content = concat!(
        "package main\n",
        "\n",
        "import \"fmt\"\n",
        "\n",
        "type Config struct {\n",
        "    Name string\n",
        "}\n",
        "\n",
        "type ID int\n",
        "\n",
        "type Handler interface {\n",
        "    Handle() error\n",
        "}\n",
        "\n",
        "func (c *Config) Handle() error {\n",
        "    return nil\n",
        "}\n",
        "\n",
        "func main() {\n",
        "    fmt.Println(\"hi\")\n",
        "}\n"
    );
    assert_outline(
        "/main.go",
        content,
        &[
            "L5-7: type Config struct",
            "L9: type ID",
            "L11-13: type Handler interface",
            "L15-17: func Handle",
            "L19-21: func main",
        ],
    );
}

// --------------------------------------------------------------------- Zig --

#[test]
fn zig_outline_lists_structs_enums_and_functions() {
    let content = concat!(
        "const std = @import(\"std\");\n",
        "\n",
        "pub const Point = struct {\n",
        "    x: f32,\n",
        "};\n",
        "\n",
        "pub const Color = enum { red, green };\n",
        "\n",
        "pub fn main() !void {\n",
        "    const local = 1;\n",
        "}\n",
        "\n",
        "inline fn helper(a: u32) u32 {\n",
        "    return a;\n",
        "}\n"
    );
    assert_outline(
        "/src/main.zig",
        content,
        &[
            "L3-5: type Point",
            "L7: type Color",
            "L9-11: fn main",
            "L13-15: fn helper",
        ],
    );
}

// ----------------------------------------------------------------- GraphQL --

#[test]
fn graphql_outline_lists_types_fields_and_directives() {
    let content = concat!(
        "schema { query: Query }\n",
        "\n",
        "\"\"\"\n",
        "type NotReal {\n",
        "\"\"\"\n",
        "\n",
        "type Query {\n",
        "  user(id: ID!): User\n",
        "  users: [User!]!\n",
        "  posts: [Post]\n",
        "}\n",
        "\n",
        "extend type Query {\n",
        "  health: Boolean\n",
        "}\n",
        "\n",
        "enum Role {\n",
        "  ADMIN\n",
        "  USER\n",
        "}\n",
        "\n",
        "directive @auth(role: Role) on FIELD_DEFINITION\n",
        "\n",
        "interface Node {\n",
        "  id: ID!\n",
        "}\n",
        "\n",
        "input UserFilter {\n",
        "  name: String\n",
        "}\n"
    );
    assert_outline(
        "/schema.graphql",
        content,
        &[
            "L7-11: type Query",
            "L8: field user",
            "L9: field users",
            "L10: field posts",
            "L13-15: type Query",
            "L14: field health",
            "L17-20: enum Role",
            "L22: directive auth",
            "L24-26: interface Node",
            "L25: field id",
            "L28-30: input UserFilter",
            "L29: field name",
        ],
    );
}

// ---------------------------------------------------------- Objective-C / MATLAB --

#[test]
fn objc_outline_lists_protocols_interfaces_methods_and_implementations() {
    let content = concat!(
        "#import <Foundation/Foundation.h>\n",
        "\n",
        "@protocol Drawable\n",
        "- (void)draw;\n",
        "@end\n",
        "\n",
        "@interface Canvas : NSObject\n",
        "- (void)draw;\n",
        "+ (instancetype)canvasWithWidth:(int)width;\n",
        "@end\n",
        "\n",
        "@implementation Canvas\n",
        "- (void)helper {\n",
        "}\n",
        "- (void)draw {\n",
        "}\n",
        "@end\n"
    );
    assert_outline(
        "/Canvas.m",
        content,
        &[
            "L3-5: protocol Drawable",
            "L4: method draw",
            "L7-10: interface Canvas",
            "L8: method draw",
            "L9: method canvasWithWidth",
            "L12-17: implementation Canvas",
            "L13-14: method helper",
            "L15-16: method draw",
        ],
    );
}

#[test]
fn matlab_outline_lists_functions_and_classes() {
    let content = concat!(
        "function out = double_it(x)\n",
        "    out = x * 2;\n",
        "end\n",
        "function [a, b] = pair(x)\n",
        "    a = x; b = x;\n",
        "end\n",
        "\n",
        "classdef Account < handle\n",
        "    properties\n",
        "        balance = 0;\n",
        "    end\n",
        "    function obj = Account(initial)\n",
        "        obj.balance = initial;\n",
        "    end\n",
        "end\n"
    );
    assert_outline(
        "/Account.m",
        content,
        &[
            "L1-3: function double_it",
            "L4-6: function pair",
            "L8-15: class Account",
            "L12-14: function Account",
        ],
    );
}

// --------------------------------------------------------------------- Lua --

#[test]
fn lua_outline_lists_functions_and_skips_block_comments() {
    let content = concat!(
        "-- comment\n",
        "function greet(name)\n",
        "  return \"hi \" .. name\n",
        "end\n",
        "local function helper(x)\n",
        "  return x\n",
        "end\n",
        "\n",
        "function M.run()\n",
        "end\n",
        "\n",
        "function M:stop()\n",
        "end\n",
        "\n",
        "--[[\n",
        "function hidden()\n",
        "]]\n",
        "function visible()\n",
        "end\n"
    );
    assert_outline(
        "/mod.lua",
        content,
        &[
            "L2-4: function greet",
            "L5-7: function helper",
            "L9-10: function M.run",
            "L12-13: function M:stop",
            "L18-19: function visible",
        ],
    );
}

// ----------------------------------------------------------------------- R --

#[test]
fn r_outline_lists_functions_classes_and_generics() {
    let content = concat!(
        "# sample\n",
        "add <- function(a, b) {\n",
        "  a + b\n",
        "}\n",
        "\n",
        "mul = function(a, b) a * b\n",
        "\n",
        "Acc <- R6Class(\"Acc\")\n",
        "\n",
        "setClass(\"Person\")\n",
        "\n",
        "if (x == 1) y <- 2\n",
        "\n",
        "setGeneric(\"area\")\n"
    );
    assert_outline(
        "/analysis.R",
        content,
        &[
            "L2-4: fn add",
            "L6: fn mul",
            "L8: class Acc",
            "L10: class Person",
            "L14: generic area",
        ],
    );
}

// -------------------------------------------------------------------- Julia --

#[test]
fn julia_outline_lists_modules_types_functions_and_short_forms() {
    let content = concat!(
        "# comment\n",
        "module Geometry\n",
        "\n",
        "abstract type Shape end\n",
        "primitive type Int8 8 end\n",
        "\n",
        "struct Point\n",
        "    x::Float64\n",
        "end\n",
        "\n",
        "mutable struct Rect\n",
        "    w::Float64\n",
        "end\n",
        "\n",
        "function area(r)\n",
        "    r.w^2\n",
        "end\n",
        "\n",
        "function Base.show(io::IO, p::Point)\n",
        "end\n",
        "\n",
        "# short form\n",
        "square(x) = x^2\n",
        "\n",
        "if (ok) println(1)\n",
        "end\n"
    );
    assert_outline(
        "/geometry.jl",
        content,
        &[
            "L2: module Geometry",
            "L4: abstract type Shape",
            "L5: primitive type Int8",
            "L7-9: struct Point",
            "L11-13: struct Rect",
            "L15-17: function area",
            "L19-20: function Base.show",
            "L23: fn square",
        ],
    );
}

// --------------------------------------------------------------------- Nim --

#[test]
fn nim_outline_lists_routines_and_types() {
    let content = concat!(
        "# sample\n",
        "import std/strutils\n",
        "\n",
        "proc add(a, b: int): int =\n",
        "  a + b\n",
        "\n",
        "func square(x: int): int = x * x\n",
        "\n",
        "method speak(self: Animal) =\n",
        "  discard\n",
        "\n",
        "template withLock(body: untyped) =\n",
        "  body\n",
        "\n",
        "type Point = object\n",
        "  x: int\n",
        "type Color = enum\n",
        "  Red\n"
    );
    assert_outline(
        "/mod.nim",
        content,
        &[
            "L4-5: proc add",
            "L7: func square",
            "L9-10: method speak",
            "L12-13: template withLock",
            "L15-16: type Point",
            "L17-18: type Color",
        ],
    );
}

// ----------------------------------------------------------------- Haskell --

#[test]
fn haskell_outline_lists_top_level_declarations() {
    let content = concat!(
        "{-# LANGUAGE OverloadedStrings #-}\n",
        "module Data.Sample where\n",
        "\n",
        "data Color = Red | Green | Blue\n",
        "newtype Wrapper = Wrapper Int\n",
        "type Name = String\n",
        "\n",
        "class Describable a where\n",
        "  describe :: a -> String\n",
        "\n",
        "instance Describable Color where\n",
        "  describe Red = \"red\"\n",
        "\n",
        "main :: IO ()\n",
        "main = putStrLn \"hi\"\n",
        "\n",
        "helper :: Int -> Int\n",
        "helper x = x + 1\n"
    );
    assert_outline(
        "/Sample.hs",
        content,
        &[
            "L2-18: module Data.Sample",
            "L4: data Color",
            "L5: newtype Wrapper",
            "L6: type Name",
            "L8-9: class Describable",
            "L11-12: instance Describable Color",
            "L14: fn main",
            "L17: fn helper",
        ],
    );
}

// ------------------------------------------------------------ OCaml / F# --

#[test]
fn ocaml_outline_lists_top_level_bindings_types_and_modules() {
    let content = concat!(
        "(* sample *)\n",
        "open Printf\n",
        "\n",
        "let pi = 3.14159\n",
        "let rec fact n = if n <= 1 then 1 else n * fact (n - 1)\n",
        "and add x y = x + y\n",
        "\n",
        "type 'a tree = Leaf | Node of 'a tree * 'a * 'a tree\n",
        "\n",
        "type ('k, 'v) map = ('k * 'v) list\n",
        "\n",
        "module type SIG = sig\n",
        "  val x : int\n",
        "end\n",
        "\n",
        "module Impl : SIG = struct\n",
        "  let y = 2\n",
        "end\n",
        "\n",
        "external c_add : int -> int -> int = \"c_add\"\n",
        "\n",
        "exception Not_found\n",
        "\n",
        "class virtual shape = object\n",
        "  method area = 0.0\n",
        "end\n"
    );
    assert_outline(
        "/sample.ml",
        content,
        &[
            "L4: fn pi",
            "L5: fn fact",
            "L6: fn add",
            "L8: type tree",
            "L10: type map",
            "L12-14: module SIG",
            "L16-18: module Impl",
            "L20: external c_add",
            "L22: exception Not_found",
            "L24-25: class shape",
        ],
    );
}

#[test]
fn fsharp_outline_lists_namespaces_types_and_members() {
    let content = concat!(
        "namespace Demo.Api\n",
        "open System\n",
        "\n",
        "type User = {\n",
        "    Name: string\n",
        "}\n",
        "type internal Internal = class end\n",
        "module Helpers =\n",
        "    let inline add x y = x + y\n",
        "\n",
        "type Calculator() =\n",
        "    member this.Add(a, b) = a + b\n",
        "    static member Create() = Calculator()\n",
        "    member _.Name = \"calc\"\n",
        "    let helper = 1\n"
    );
    assert_outline(
        "/api.fs",
        content,
        &[
            "L1-15: namespace Demo.Api",
            "L4-6: type User",
            "L7: type Internal",
            "L8-15: module Helpers",
            "L11-15: type Calculator",
            "L12: member Add",
            "L13: member Create",
            "L14: member Name",
        ],
    );
}

// ------------------------------------------------- Lisp / Scheme / Emacs Lisp --

#[test]
fn clojure_outline_lists_forms() {
    let content = concat!(
        "(ns my.app.core\n",
        "  (:require [clojure.string :as str]))\n",
        "\n",
        "(defn greet [name]\n",
        "  (str \"Hello \" name))\n",
        "\n",
        "(defn- helper [x] x)\n",
        "\n",
        "(defprotocol Shape\n",
        "  (area [this]))\n",
        "\n",
        "(defrecord Point [x y])\n",
        "\n",
        "(defmulti render :type)\n",
        "\n",
        "(defmethod render :circle [c] c)\n",
        "\n",
        "; comment (defn ignored [])\n"
    );
    assert_outline(
        "/core.clj",
        content,
        &[
            "L1-2: ns my.app.core",
            "L4-5: defn greet",
            "L7: defn- helper",
            "L9-10: defprotocol Shape",
            "L12: defrecord Point",
            "L14: defmulti render",
            "L16: defmethod render",
        ],
    );
}

#[test]
fn scheme_outline_lists_define_forms() {
    let content = concat!(
        "(import (scheme base))\n",
        "(define (square x) (* x x))\n",
        "\n",
        "(define cube\n",
        "  (lambda (x) (* x x x)))\n",
        "(define-syntax swap!\n",
        "  (syntax-rules () ...))\n",
        "(define-record-type <point>\n",
        "  (make-point x y) point? (x point-x))\n",
        "\n",
        "(define pi 3.14)\n"
    );
    assert_outline(
        "/sample.scm",
        content,
        &[
            "L2: define square",
            "L4-5: define cube",
            "L6-7: define-syntax swap!",
            "L8-9: define-record-type <point>",
            "L11: define pi",
        ],
    );
}

#[test]
fn emacs_lisp_outline_lists_defun_and_defvar() {
    let content = concat!(
        ";;; demo.el\n",
        "(defun my-command (arg)\n",
        "  (interactive \"p\")\n",
        "  (message \"%s\" arg))\n",
        "(defvar my-var 42)\n",
        "(setq other 1)\n"
    );
    assert_outline(
        "/demo.el",
        content,
        &["L2-4: defun my-command", "L5: defvar my-var"],
    );
}

// ------------------------------------------------------------------ Erlang --

#[test]
fn erlang_outline_lists_module_records_and_functions() {
    let content = concat!(
        "-module(demo).\n",
        "-export([start/0, add/2]).\n",
        "\n",
        "-record(user, {name, age}).\n",
        "\n",
        "start() ->\n",
        "    ok.\n",
        "\n",
        "add(A, B) when is_integer(A) ->\n",
        "    A + B.\n"
    );
    assert_outline(
        "/demo.erl",
        content,
        &[
            "L1: module demo",
            "L4: record user",
            "L6-7: fn start",
            "L9-10: fn add",
        ],
    );
}

// --------------------------------------------------------------------- SQL --

#[test]
fn sql_outline_lists_tables_views_indexes_functions_and_types() {
    let content = concat!(
        "-- schema\n",
        "CREATE TABLE users (\n",
        "    id INT PRIMARY KEY,\n",
        "    email TEXT\n",
        ");\n",
        "CREATE OR REPLACE VIEW active_users AS\n",
        "  SELECT * FROM users;\n",
        "CREATE UNIQUE INDEX idx_users_email ON users(email);\n",
        "CREATE MATERIALIZED VIEW mv_stats AS SELECT count(*) FROM users;\n",
        "CREATE FUNCTION my_schema.calc_tax(amount NUMERIC) RETURNS NUMERIC AS $$ BEGIN RETURN amount; END; $$ LANGUAGE plpgsql;\n",
        "CREATE TRIGGER trg_audit AFTER INSERT ON users FOR EACH ROW EXECUTE FUNCTION audit();\n",
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');\n",
        "CREATE TABLE IF NOT EXISTS tmp_items (id INT);\n"
    );
    assert_outline(
        "/schema.sql",
        content,
        &[
            "L2-5: table users",
            "L6-7: view active_users",
            "L8: index idx_users_email",
            "L9: materialized view mv_stats",
            "L10: function my_schema.calc_tax",
            "L11: trigger trg_audit",
            "L12: type mood",
            "L13: table tmp_items",
        ],
    );
}

// ------------------------------------------------------------------- Shell --

#[test]
fn shell_outline_lists_keyword_and_definition_functions() {
    let content = concat!(
        "#!/usr/bin/env bash\n",
        "set -euo pipefail\n",
        "\n",
        "function deploy {\n",
        "  echo deploy\n",
        "}\n",
        "cleanup() {\n",
        "  echo clean\n",
        "}\n",
        "\n",
        "build () {\n",
        "  echo build\n",
        "}\n",
        "\n",
        "function report {\n",
        "  echo report\n",
        "}\n",
        "\n",
        "if [ -f x ]; then\n",
        "  echo x\n",
        "fi\n"
    );
    assert_outline(
        "/deploy.sh",
        content,
        &[
            "L4-6: fn deploy",
            "L7-9: fn cleanup",
            "L11-13: fn build",
            "L15-17: fn report",
        ],
    );
}

// ------------------------------------------------------- Batch / Assembly --

#[test]
fn batch_outline_lists_labels_and_skips_comment_labels() {
    let content = concat!(
        "@echo off\n",
        ":: comment label\n",
        ":build\n",
        "echo building\n",
        "goto :eof\n",
        ":test-all\n",
        "echo testing\n",
        ":helper.label\n"
    );
    assert_outline(
        "/build.bat",
        content,
        &[
            "L3: label build",
            "L6: label test-all",
            "L8: label helper.label",
        ],
    );
}

#[test]
fn assembly_outline_lists_labels_and_skips_directives() {
    let content = concat!(
        "; comment\n",
        ".section .text\n",
        ".global _start\n",
        "\n",
        "_start:\n",
        "    mov rax, 1\n",
        "    jmp helper_func\n",
        "\n",
        "helper_func:\n",
        "    ret\n"
    );
    assert_outline(
        "/boot.asm",
        content,
        &["L5: label _start", "L9: label helper_func"],
    );
}

// ---------------------------------------------------- Verilog / SystemVerilog --

#[test]
fn verilog_outline_lists_design_units_and_subroutines() {
    let content = concat!(
        "`timescale 1ns/1ps\n",
        "module counter(clk, rst);\n",
        "  input clk;\n",
        "endmodule\n",
        "\n",
        "// bus interface\n",
        "interface bus_if #(parameter W = 8);\n",
        "endinterface\n",
        "\n",
        "virtual class Base;\n",
        "  pure virtual function int run();\n",
        "endclass\n",
        "\n",
        "package pkg;\n",
        "  function automatic int add(int a, int b);\n",
        "    return a + b;\n",
        "  endfunction\n",
        "endpackage\n",
        "\n",
        "task reset();\n",
        "endtask\n"
    );
    assert_outline(
        "/counter.sv",
        content,
        &[
            "L2-4: module counter",
            "L7-8: interface bus_if",
            "L10: class Base",
            "L11-12: function run",
            "L14-18: package pkg",
            "L15-17: function add",
            "L20-21: task reset",
        ],
    );
}

// -------------------------------------------------------------------- VHDL --

#[test]
fn vhdl_outline_lists_design_units_subprograms_and_components() {
    let content = concat!(
        "-- simple design\n",
        "library ieee;\n",
        "use ieee.std_logic_1164.all;\n",
        "\n",
        "entity counter is\n",
        "  port (clk : in std_logic);\n",
        "end entity;\n",
        "\n",
        "architecture rtl of counter is\n",
        "begin\n",
        "end architecture;\n",
        "\n",
        "package body util is\n",
        "  function add(a, b : integer) return integer is\n",
        "  begin\n",
        "    return a + b;\n",
        "  end function;\n",
        "end package body;\n",
        "\n",
        "pure function inc(x : integer) return integer is\n",
        "begin\n",
        "  return x + 1;\n",
        "end function;\n",
        "\n",
        "component sub_block is\n",
        "  port (a : in bit; b : out bit);\n",
        "end component;\n"
    );
    assert_outline(
        "/counter.vhd",
        content,
        &[
            "L5-7: entity counter",
            "L9-11: architecture rtl",
            "L13-18: package util",
            "L14-17: function add",
            "L20-23: function inc",
            "L25-27: component sub_block",
        ],
    );
}

// ----------------------------------------------------------------- Fortran --

#[test]
fn fortran_outline_lists_programs_modules_and_subprograms() {
    let content = concat!(
        "! sample program\n",
        "program main\n",
        "  integer :: x\n",
        "end program main\n",
        "\n",
        "module math_mod\n",
        "  implicit none\n",
        "contains\n",
        "  subroutine walk(n)\n",
        "    integer, intent(in) :: n\n",
        "  end subroutine walk\n",
        "  function double_it(x) result(y)\n",
        "    real, intent(in) :: x\n",
        "  end function double_it\n",
        "end module math_mod\n",
        "\n",
        "recursive function area(r) result(a)\n",
        "  real :: r, a\n",
        "end function\n",
        "\n",
        "pure subroutine module_proc(x)\n",
        "  integer :: x\n",
        "end subroutine\n",
        "\n",
        "type point\n",
        "  real :: x, y\n",
        "end type point\n"
    );
    assert_outline(
        "/math.f90",
        content,
        &[
            "L2-4: program main",
            "L6-15: module math_mod",
            "L9-11: subroutine walk",
            "L12-14: function double_it",
            "L17-19: function area",
            "L21-23: subroutine module_proc",
            "L25-27: type point",
        ],
    );
}

// ------------------------------------------------------------- Visual Basic --

#[test]
fn vb_outline_lists_namespaces_types_and_members() {
    let content = concat!(
        "' sample\n",
        "Option Strict On\n",
        "\n",
        "Namespace Demo\n",
        "    Public Class Greeter\n",
        "        Private name As String\n",
        "\n",
        "        Public Sub New(name As String)\n",
        "            Me.name = name\n",
        "        End Sub\n",
        "\n",
        "        Public Function Greet() As String\n",
        "            Return \"hi\"\n",
        "        End Function\n",
        "    End Class\n",
        "End Namespace\n",
        "\n",
        "Public Interface IRunner\n",
        "    Sub Run()\n",
        "End Interface\n",
        "\n",
        "Module Program\n",
        "    Sub Main()\n",
        "    End Sub\n",
        "End Module\n"
    );
    assert_outline(
        "/demo.vb",
        content,
        &[
            "L4-16: namespace Demo",
            "L5-15: class Greeter",
            "L8-10: sub New",
            "L12-14: function Greet",
            "L18: interface IRunner",
            "L19-20: sub Run",
            "L22-25: module Program",
            "L23-24: sub Main",
        ],
    );
}

// ------------------------------------------------------------------ Pascal --

#[test]
fn pascal_outline_lists_program_types_and_routines() {
    let content = concat!(
        "program Demo;\n",
        "\n",
        "{ sample unit }\n",
        "type\n",
        "  TPoint = record\n",
        "    x, y: Integer;\n",
        "  end;\n",
        "\n",
        "type\n",
        "  TShape = class\n",
        "  public\n",
        "    procedure Draw;\n",
        "  end;\n",
        "\n",
        "procedure TShape.Draw;\n",
        "var\n",
        "  i: Integer;\n",
        "begin\n",
        "  for i := 1 to 3 do\n",
        "  begin\n",
        "  end;\n",
        "end;\n",
        "\n",
        "constructor TPoint.Create;\n",
        "begin\n",
        "end;\n",
        "\n",
        "function Sum(a, b: Integer): Integer;\n",
        "begin\n",
        "  Result := a + b;\n",
        "end;\n"
    );
    assert_outline(
        "/demo.pas",
        content,
        &[
            "L1-31: program Demo",
            "L5-7: type TPoint",
            "L10-13: type TShape",
            "L12: procedure Draw",
            "L15-22: procedure TShape.Draw",
            "L24-26: constructor TPoint.Create",
            "L28-31: function Sum",
        ],
    );
}

// ---------------------------------------------------- Keyword-driven languages --

#[test]
fn python_outline_lists_classes_and_functions_and_skips_async_prefix() {
    let content = concat!(
        "# module docstring\n",
        "import os\n",
        "\n",
        "class Base:\n",
        "    \"\"\"A base class.\"\"\"\n",
        "    def __init__(self, name):\n",
        "        self.name = name\n",
        "\n",
        "class Child(Base):\n",
        "    @staticmethod\n",
        "    async def fetch():\n",
        "        return 1\n",
        "\n",
        "def helper(x):\n",
        "    return x * 2\n",
        "\n",
        "async def main():\n",
        "    pass\n",
        "\n",
        "class Empty:\n",
        "    pass\n",
        "\n",
        "@decorator\n",
        "def decorated(a, b):\n",
        "    pass\n"
    );
    assert_outline(
        "/app.py",
        content,
        &[
            "L4-7: class Base",
            "L6-7: def __init__",
            "L9-12: class Child",
            "L11-12: def fetch",
            "L14-15: def helper",
            "L17-18: def main",
            "L20-21: class Empty",
            "L24-25: def decorated",
        ],
    );
}

#[test]
fn python_outline_accepts_non_ascii_identifiers() {
    let content = "def 計算():\n    pass\n";
    assert_outline("/u.py", content, &["L1-2: def 計算"]);
}

#[test]
fn ruby_outline_lists_modules_classes_and_methods_including_punctuation() {
    let content = concat!(
        "# sample\n",
        "module App\n",
        "  class User\n",
        "    def initialize(name)\n",
        "      @name = name\n",
        "    end\n",
        "\n",
        "    def self.build(name)\n",
        "      new(name)\n",
        "    end\n",
        "\n",
        "    def valid?\n",
        "      true\n",
        "    end\n",
        "  end\n",
        "end\n",
        "\n",
        "module Helpers\n",
        "  def self.included(base)\n",
        "  end\n",
        "\n",
        "  def create!\n",
        "    true\n",
        "  end\n",
        "end\n"
    );
    assert_outline(
        "/user.rb",
        content,
        &[
            "L2-16: module App",
            "L3-15: class User",
            "L4-6: def initialize",
            "L8-10: def self.build",
            "L12-14: def valid?",
            "L18-25: module Helpers",
            "L19-20: def self.included",
            "L22-24: def create!",
        ],
    );
}

#[test]
fn elixir_outline_lists_defmodule_and_its_def_variants() {
    let content = concat!(
        "defmodule MyApp.Account do\n",
        "  @moduledoc \"\"\"\n",
        "  Account module\n",
        "  \"\"\"\n",
        "\n",
        "  defstruct [:id, :name]\n",
        "  def new(name), do: %__MODULE__{name: name}\n",
        "\n",
        "  defp assign_id(account) do\n",
        "    account\n",
        "  end\n",
        "\n",
        "  def valid?(account) do\n",
        "    is_binary(account.name)\n",
        "  end\n",
        "\n",
        "  defmacro debug(expr), do: expr\n",
        "end\n",
        "\n",
        "defprotocol Printable do\n",
        "  def print(value)\n",
        "end\n",
        "\n",
        "defimpl Printable, for: User do\n",
        "  def print(user), do: user.name\n",
        "end\n"
    );
    assert_outline(
        "/account.ex",
        content,
        &[
            "L1-18: defmodule MyApp.Account",
            "L7: def new",
            "L9-11: defp assign_id",
            "L13-15: def valid?",
            "L17: defmacro debug",
            "L20-22: defprotocol Printable",
            "L21: def print",
            "L24-26: defimpl Printable",
            "L25: def print",
        ],
    );
}

#[test]
fn perl_outline_lists_packages_and_subroutines() {
    let content = concat!(
        "#!/usr/bin/perl\n",
        "use strict;\n",
        "use warnings;\n",
        "package My::App;\n",
        "\n",
        "sub new {\n",
        "    my ($class) = @_;\n",
        "    return bless {}, $class;\n",
        "}\n",
        "\n",
        "sub helper_1 {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "package My::Util;\n",
        "sub trim {\n",
        "    my ($s) = @_;\n",
        "    return $s;\n",
        "}\n"
    );
    assert_outline(
        "/app.pl",
        content,
        &[
            "L4: package My::App",
            "L6-9: sub new",
            "L11-13: sub helper_1",
            "L15: package My::Util",
            "L16-19: sub trim",
        ],
    );
}

#[test]
fn tcl_outline_lists_procedures_including_namespaced_names() {
    let content = concat!(
        "# sample\n",
        "proc greet {name} {\n",
        "    puts \"Hello $name\"\n",
        "}\n",
        "\n",
        "proc ::app::run {args} {\n",
        "    puts $args\n",
        "}\n",
        "\n",
        "namespace eval app {\n",
        "    proc helper {} {\n",
        "        return 1\n",
        "    }\n",
        "}\n"
    );
    assert_outline(
        "/app.tcl",
        content,
        &[
            "L2-4: proc greet",
            "L6-8: proc ::app::run",
            "L11-13: proc helper",
        ],
    );
}

#[test]
fn awk_outline_lists_functions() {
    let content = concat!(
        "# sample\n",
        "function greet(name) {\n",
        "    print \"hi \" name\n",
        "}\n",
        "\n",
        "function sum(a, b) {\n",
        "    return a + b\n",
        "}\n",
        "\n",
        "{ print $1 }\n"
    );
    assert_outline(
        "/app.awk",
        content,
        &["L2-4: function greet", "L6-8: function sum"],
    );
}

#[test]
fn powershell_outline_lists_functions_with_scopes_and_types() {
    let content = concat!(
        "# script\n",
        "function Get-Item {\n",
        "    param($Path)\n",
        "}\n",
        "\n",
        "function Invoke-Task($x) {\n",
        "    return $x\n",
        "}\n",
        "\n",
        "function global:Start-Job {\n",
        "    param($Name)\n",
        "}\n",
        "\n",
        "class Logger {\n",
        "    [string]$Name\n",
        "    Logger([string]$name) { $this.Name = $name }\n",
        "    [void] Log([string]$msg) { Write-Host $msg }\n",
        "}\n",
        "\n",
        "enum LogLevel {\n",
        "    Debug\n",
        "    Info\n",
        "}\n"
    );
    assert_outline(
        "/script.ps1",
        content,
        &[
            "L2-4: function Get-Item",
            "L6-8: function Invoke-Task",
            "L10-12: function global:Start-Job",
            "L14-18: class Logger",
            "L20-23: enum LogLevel",
        ],
    );
}

#[test]
fn vim_outline_lists_function_and_vim9_def_including_bang() {
    let content = concat!(
        "\" sample vimrc\n",
        "function s:LoadConfig() abort\n",
        "  let g:loaded = 1\n",
        "endfunction\n",
        "\n",
        "function! g:GlobalFunc()\n",
        "  echo \"hi\"\n",
        "endfunction\n",
        "\n",
        "def Vim9Func(): void\n",
        "  echo \"vim9\"\n",
        "enddef\n",
        "\n",
        "func NotMatched()\n",
        "endfunc\n"
    );
    assert_outline(
        "/vimrc.vim",
        content,
        &[
            "L2-4: function s:LoadConfig",
            "L6-8: function g:GlobalFunc",
            "L10-12: def Vim9Func",
        ],
    );
}

// ---------------------------------------------------------- Brace languages --

#[test]
fn java_outline_lists_types_constructors_methods_and_records() {
    let content = concat!(
        "package demo;\n",
        "\n",
        "import java.util.List;\n",
        "\n",
        "public class Greeter extends Base implements Listener {\n",
        "    private final String name;\n",
        "\n",
        "    public Greeter(String name) {\n",
        "        this.name = name;\n",
        "    }\n",
        "\n",
        "    @Override\n",
        "    public String toString() {\n",
        "        return name;\n",
        "    }\n",
        "\n",
        "    static class Builder {\n",
        "        Builder named(String n) {\n",
        "            return this;\n",
        "        }\n",
        "\n",
        "        public Greeter build() {\n",
        "            return new Greeter(\"x\");\n",
        "        }\n",
        "    }\n",
        "\n",
        "    interface Listener {\n",
        "        void onDone();\n",
        "    }\n",
        "\n",
        "    enum State { ON, OFF }\n",
        "\n",
        "    record Pair(int a, int b) {}\n",
        "}\n"
    );
    assert_outline(
        "/Greeter.java",
        content,
        &[
            "L5-34: class Greeter",
            "L8-10: Greeter",
            "L13-15: toString",
            "L17-25: class Builder",
            "L18-20: named",
            "L22-24: build",
            "L27-29: interface Listener",
            "L31: enum State",
            "L33: record Pair",
        ],
    );
}

#[test]
fn cpp_outline_lists_namespaces_types_methods_and_free_functions() {
    let content = concat!(
        "#include <iostream>\n",
        "namespace app {\n",
        "\n",
        "class Widget {\n",
        "public:\n",
        "    explicit Widget(int id) : id_(id) {}\n",
        "    virtual ~Widget() = default;\n",
        "    int value() const { return id_; }\n",
        "    virtual void draw() = 0;\n",
        "private:\n",
        "    int id_;\n",
        "};\n",
        "\n",
        "struct Point {\n",
        "    int x;\n",
        "    int y;\n",
        "};\n",
        "\n",
        "enum class Color { Red, Green };\n",
        "union Data { int i; float f; };\n",
        "\n",
        "class Box : public Base {\n",
        "public:\n",
        "    Box(int v) : v_(v) {}\n",
        "    int get() { return v_; }\n",
        "    int get() const; // uses trailing const\n",
        "};\n",
        "\n",
        "int free_function(int a, int b) {\n",
        "    return a + b;\n",
        "}\n"
    );
    assert_outline(
        "/widget.cpp",
        content,
        &[
            "L2: namespace app",
            "L4-12: class Widget",
            "L6: Widget",
            "L8: value",
            "L14-17: struct Point",
            "L19: enum Color",
            "L20: union Data",
            "L22-27: class Box",
            "L24: Box",
            "L25: get",
            "L29-31: free_function",
        ],
    );
}

#[test]
fn csharp_outline_lists_namespaces_records_interfaces_structs_and_methods() {
    let content = concat!(
        "using System;\n",
        "\n",
        "namespace Demo.Api\n",
        "{\n",
        "    public record User(string Name);\n",
        "    public interface IRepository\n",
        "    {\n",
        "        Task<User> FindAsync(int id);\n",
        "    }\n",
        "\n",
        "    public class Service : IRepository {\n",
        "        public Service(IRepository repo) { }\n",
        "\n",
        "        public async Task<User> FindAsync(int id) {\n",
        "            return await Task.FromResult<User>(null);\n",
        "        }\n",
        "\n",
        "        public User Find(int id) { return null; }\n",
        "    }\n",
        "\n",
        "    public struct Point { public int X; public int Y; }\n",
        "    public enum Role { Admin, User }\n",
        "}\n"
    );
    assert_outline(
        "/Service.cs",
        content,
        &[
            "L3-23: namespace Demo.Api",
            "L5: record User",
            "L6-9: interface IRepository",
            "L11-19: class Service",
            "L12: Service",
            "L14-16: FindAsync",
            "L18: Find",
            "L21: struct Point",
            "L22: enum Role",
        ],
    );
}

#[test]
fn kotlin_outline_lists_types_functions_objects_and_typealiases() {
    let content = concat!(
        "package demo\n",
        "\n",
        "sealed class Shape\n",
        "data class Point(val x: Int, val y: Int)\n",
        "object Registry {\n",
        "    fun register(name: String) { }\n",
        "}\n",
        "\n",
        "interface Drawable {\n",
        "    fun draw()\n",
        "}\n",
        "\n",
        "typealias Callback = (Int) -> Unit\n",
        "suspend fun topLevel() { }\n",
        "\n",
        "fun create(): Shape { TODO() }\n"
    );
    assert_outline(
        "/Shape.kt",
        content,
        &[
            "L3: class Shape",
            "L4: class Point",
            "L5-7: object Registry",
            "L6: fun register",
            "L9-11: interface Drawable",
            "L10: fun draw",
            "L13: typealias Callback",
            "L14: fun topLevel",
            "L16: fun create",
        ],
    );
}

#[test]
fn swift_outline_lists_protocols_structs_extensions_and_functions() {
    let content = concat!(
        "import Foundation\n",
        "\n",
        "protocol Drawable {\n",
        "    func draw()\n",
        "}\n",
        "\n",
        "struct Point: Equatable {\n",
        "    let x: Double\n",
        "    let y: Double\n",
        "}\n",
        "\n",
        "extension Point {\n",
        "    func draw() { }\n",
        "}\n",
        "\n",
        "class Canvas {\n",
        "    class var shared: Canvas { Canvas() }\n",
        "    func make() -> Point { Point(x: 0, y: 0) }\n",
        "}\n",
        "\n",
        "enum Shape { case circle }\n",
        "typealias Handler = () -> Void\n"
    );
    assert_outline(
        "/Shape.swift",
        content,
        &[
            "L3-5: protocol Drawable",
            "L4: func draw",
            "L7-10: struct Point",
            "L12-14: extension Point",
            "L13: func draw",
            "L16-19: class Canvas",
            "L18: func make",
            "L21: enum Shape",
            "L22: typealias Handler",
        ],
    );
}

#[test]
fn scala_outline_lists_traits_classes_objects_and_defs() {
    let content = concat!(
        "package demo\n",
        "\n",
        "sealed trait Shape\n",
        "case class Circle(radius: Double) extends Shape\n",
        "object Shape {\n",
        "  def area(c: Circle): Double = math.Pi * c.radius * c.radius\n",
        "}\n",
        "\n",
        "case object Empty extends Shape\n",
        "object Main {\n",
        "  def helper(): Int = 1\n",
        "  def main(args: Array[String]): Unit = { }\n",
        "}\n",
        "opaque type Alias = Int\n"
    );
    assert_outline(
        "/Shape.scala",
        content,
        &[
            "L3: trait Shape",
            "L4: class Circle",
            "L5-7: object Shape",
            "L6: def area",
            "L9: object Empty",
            "L10-13: object Main",
            "L11: def helper",
            "L12: def main",
            "L14: type Alias",
        ],
    );
}

#[test]
fn groovy_outline_lists_classes_methods_and_tasks() {
    let content = concat!(
        "class BuildTool {\n",
        "    static void main(String[] args) {\n",
        "        println 'hi'\n",
        "    }\n",
        "\n",
        "    def helper(name) {\n",
        "        return name\n",
        "    }\n",
        "\n",
        "}\n",
        "\n",
        "task cleanTask {\n",
        "}\n"
    );
    assert_outline(
        "/build.groovy",
        content,
        &[
            "L1-10: class BuildTool",
            "L2-4: main",
            "L6-8: def helper",
            "L12-13: task cleanTask",
        ],
    );
}

#[test]
fn dart_outline_lists_mixins_classes_extensions_typedefs_and_methods() {
    let content = concat!(
        "import 'package:demo/demo.dart';\n",
        "\n",
        "mixin Logger {\n",
        "  void log(String msg) { print(msg); }\n",
        "}\n",
        "\n",
        "class App with Logger {\n",
        "  final String name;\n",
        "  App(this.name);\n",
        "\n",
        "  void run() {\n",
        "    log(name);\n",
        "  }\n",
        "}\n",
        "\n",
        "extension StringExt on String {\n",
        "  bool get isBlank => trim().isEmpty;\n",
        "}\n",
        "\n",
        "abstract interface class Repository {}\n",
        "\n",
        "enum Status { ok, fail }\n",
        "typedef Handler = void Function(int);\n"
    );
    assert_outline(
        "/app.dart",
        content,
        &[
            "L3-5: mixin Logger",
            "L4: log",
            "L7-14: class App",
            "L11-13: run",
            "L16-18: extension StringExt",
            "L20: class Repository",
            "L22: enum Status",
            "L23: typedef Handler",
        ],
    );
}

#[test]
fn d_outline_lists_classes_types_templates_and_methods() {
    let content = concat!(
        "module demo;\n",
        "\n",
        "import std.stdio;\n",
        "\n",
        "class Engine {\n",
        "    void start() { }\n",
        "}\n",
        "\n",
        "struct Config {\n",
        "    int a;\n",
        "}\n",
        "\n",
        "enum Mode { fast, slow }\n",
        "union Value { int i; float f; }\n",
        "interface Runnable {\n",
        "    void run();\n",
        "}\n",
        "\n",
        "template Box(T) {\n",
        "    T value;\n",
        "}\n",
        "\n",
        "void topLevel(int x) { }\n",
        "\n",
        "private immutable void hidden() { }\n"
    );
    assert_outline(
        "/engine.d",
        content,
        &[
            "L5-7: class Engine",
            "L6: start",
            "L9-11: struct Config",
            "L13: enum Mode",
            "L14: union Value",
            "L15-17: interface Runnable",
            "L19-21: template Box",
            "L23: topLevel",
            "L25: hidden",
        ],
    );
}

#[test]
fn haxe_outline_lists_types_interfaces_typedefs_and_abstracts() {
    let content = concat!(
        "class Main {\n",
        "    static function main() { }\n",
        "    function new() { }\n",
        "    function update(dt:Float) { }\n",
        "}\n",
        "\n",
        "interface IUpdatable {\n",
        "    function update(dt:Float):Void;\n",
        "}\n",
        "\n",
        "enum Color { Red, Green }\n",
        "typedef Point = { x: Int, y: Int };\n",
        "abstract Meter(Int) from Int to Int { }\n"
    );
    assert_outline(
        "/Main.hx",
        content,
        &[
            "L1-5: class Main",
            "L2: function main",
            "L3: function new",
            "L4: function update",
            "L7-9: interface IUpdatable",
            "L8: function update",
            "L11: enum Color",
            "L12: typedef Point",
            "L13: abstract Meter",
        ],
    );
}

#[test]
fn php_outline_lists_namespaces_types_and_functions() {
    let content = concat!(
        "<?php\n",
        "namespace App;\n",
        "\n",
        "use App\\Models\\User;\n",
        "\n",
        "interface Repository {\n",
        "    public function find(int $id): ?User;\n",
        "}\n",
        "\n",
        "trait Loggable {\n",
        "    protected function log(string $msg): void {\n",
        "        echo $msg;\n",
        "    }\n",
        "}\n",
        "\n",
        "class UserService {\n",
        "    public function __construct(private Repository $repo) {}\n",
        "    public function find(int $id): ?User {\n",
        "        return $this->repo->find($id);\n",
        "    }\n",
        "    public static function instance(): self {\n",
        "        return new self();\n",
        "    }\n",
        "}\n",
        "\n",
        "function helper($x) {\n",
        "    return $x;\n",
        "}\n",
        "\n",
        "enum Status: string {\n",
        "    case Active = 'active';\n",
        "}\n",
        "\n",
        "final class Base {\n",
        "    public function run() {}\n",
        "}\n"
    );
    assert_outline(
        "/service.php",
        content,
        &[
            "L2: namespace App",
            "L6-8: interface Repository",
            "L7: function find",
            "L10-14: trait Loggable",
            "L11-13: function log",
            "L16-24: class UserService",
            "L17: function __construct",
            "L18-20: function find",
            "L21-23: function instance",
            "L26-28: function helper",
            "L30-32: enum Status",
            "L34-36: class Base",
            "L35: function run",
        ],
    );
}

#[test]
fn protobuf_outline_lists_messages_enums_services_and_rpcs() {
    let content = concat!(
        "syntax = \"proto3\";\n",
        "\n",
        "package demo.v1;\n",
        "\n",
        "message User {\n",
        "  string id = 1;\n",
        "  optional string name = 2;\n",
        "  oneof contact {\n",
        "    string email = 3;\n",
        "  }\n",
        "}\n",
        "\n",
        "enum Role {\n",
        "  ROLE_UNSPECIFIED = 0;\n",
        "}\n",
        "\n",
        "service UserService {\n",
        "  rpc GetUser(GetUserRequest) returns (User);\n",
        "  rpc Stream(stream Req) returns (stream Resp) {\n",
        "    option (foo) = true;\n",
        "  }\n",
        "}\n"
    );
    assert_outline(
        "/user.proto",
        content,
        &[
            "L5-11: message User",
            "L8-10: oneof contact",
            "L13-15: enum Role",
            "L17-22: service UserService",
            "L18: rpc GetUser",
            "L19-21: rpc Stream",
        ],
    );
}

#[test]
fn solidity_outline_lists_contracts_events_errors_modifiers_and_functions() {
    let content = concat!(
        "// SPDX-License-Identifier: MIT\n",
        "pragma solidity ^0.8.0;\n",
        "\n",
        "interface IERC20 {\n",
        "    function transfer(address to, uint256 amount) external returns (bool);\n",
        "}\n",
        "\n",
        "contract Token is IERC20 {\n",
        "    event Transfer(address indexed from, address indexed to, uint256 value);\n",
        "    error InsufficientBalance(uint256 available, uint256 required);\n",
        "    modifier onlyOwner() {\n",
        "        _;\n",
        "    }\n",
        "    constructor(uint256 supply) {\n",
        "        totalSupply = supply;\n",
        "    }\n",
        "    function transfer(address to, uint256 amount) external returns (bool) {\n",
        "        return true;\n",
        "    }\n",
        "    function balanceOf(address who) public view returns (uint256) {\n",
        "        return 0;\n",
        "    }\n",
        "}\n"
    );
    assert_outline(
        "/Token.sol",
        content,
        &[
            "L4-6: interface IERC20",
            "L5: function transfer",
            "L8-23: contract Token",
            "L9: event Transfer",
            "L10: error InsufficientBalance",
            "L11-13: modifier onlyOwner",
            "L14-16: constructor",
            "L17-19: function transfer",
            "L20-22: function balanceOf",
        ],
    );
}

#[test]
fn thrift_outline_lists_structs_services_enums_exceptions_and_unions() {
    let content = concat!(
        "include \"shared.thrift\"\n",
        "\n",
        "namespace java demo\n",
        "\n",
        "struct User {\n",
        "  1: string name,\n",
        "}\n",
        "\n",
        "service UserService {\n",
        "  User getUser(1: i32 id);\n",
        "}\n",
        "\n",
        "enum Role {\n",
        "  ADMIN = 1,\n",
        "}\n",
        "\n",
        "exception NotFound {\n",
        "  1: string message,\n",
        "}\n",
        "\n",
        "union Result {\n",
        "  1: User user,\n",
        "}\n"
    );
    assert_outline(
        "/user.thrift",
        content,
        &[
            "L5-7: struct User",
            "L9-11: service UserService",
            "L13-15: enum Role",
            "L17-19: exception NotFound",
            "L21-23: union Result",
        ],
    );
}

#[test]
fn ts_outline_lists_interfaces_types_arrows_classes_and_methods() {
    let content = concat!(
        "import { x } from './x';\n",
        "\n",
        "export interface Options {\n",
        "  timeout: number;\n",
        "}\n",
        "\n",
        "export type Id = string;\n",
        "\n",
        "const make = (n: number) => n * 2;\n",
        "\n",
        "export function helper(input: string): string {\n",
        "  return input.trim();\n",
        "}\n",
        "\n",
        "export class Engine {\n",
        "  constructor(private readonly name: string) {}\n",
        "\n",
        "  start(): void {\n",
        "    console.log(this.name);\n",
        "  }\n",
        "\n",
        "  async stop() {\n",
        "    await this.start();\n",
        "  }\n",
        "\n",
        "  get running(): boolean {\n",
        "    return true;\n",
        "  }\n",
        "}\n",
        "\n",
        "export namespace Utils {\n",
        "  export const later = async (ms: number) => ms;\n",
        "}\n"
    );
    assert_outline(
        "/engine.ts",
        content,
        &[
            "L3-5: interface Options",
            "L7: type Id",
            "L9: fn make",
            "L11-13: function helper",
            "L15-29: class Engine",
            "L16: constructor",
            "L18-20: start",
            "L22-24: stop",
            "L26-28: running",
            "L31-33: namespace Utils",
            "L32: fn later",
        ],
    );
}

#[test]
fn wgsl_outline_lists_structs_and_functions() {
    let content = concat!(
        "struct VertexOutput {\n",
        "  @builtin(position) position: vec4<f32>,\n",
        "  @location(0) uv: vec2<f32>,\n",
        "}\n",
        "@vertex\n",
        "fn main(input: VertexOutput) -> @builtin(position) vec4<f32> {\n",
        "  return vec4<f32>(0.0);\n",
        "}\n"
    );
    assert_outline(
        "/shader.wgsl",
        content,
        &["L1-4: struct VertexOutput", "L6-8: fn main"],
    );
}

// -------------------------------------------------------------------- Edges --

#[test]
fn outline_header_reports_line_count_and_guidance() {
    let out = render("/a.rs", "fn main() {}\n");
    assert!(
        out.starts_with("OUTLINE (1 lines; use offset/limit or mode=\"content\" to read content)"),
        "{out}"
    );
    assert!(out.contains("L1: fn main"), "{out}");
}

#[test]
fn outline_of_empty_or_whitespace_content_has_no_structure() {
    for path in ["a.rs", "a.md", "a.json", "a.sql"] {
        let empty = render(path, "");
        assert!(empty.starts_with("OUTLINE (0 lines;"), "{empty}");
        assert!(empty.contains("(no structure found)"), "{empty}");
        let blank = render(path, "\n   \n\t\n");
        assert!(blank.contains("(no structure found)"), "{blank}");
    }
}

#[test]
fn outline_for_unsupported_paths_reports_no_structure_or_is_unavailable() {
    let out = render("notes.txt", "# heading\nclass X {}\n");
    assert!(out.contains("(no structure found)"), "{out}");
}

#[test]
fn outline_truncates_after_two_hundred_entries() {
    let content: String = (0..205).map(|i| format!("fn f{i}() {{}}\n")).collect();
    let out = render("/big.rs", &content);
    let entries: Vec<&str> = out.lines().filter(|l| l.starts_with('L')).collect();
    assert_eq!(entries.len(), 200);
    assert_eq!(entries[0], "L1: fn f0");
    assert_eq!(entries[199], "L200: fn f199");
    assert!(
        out.contains(
            "(Truncated: showing 200 of 205 outline entries. Use offset/limit to read a section.)"
        ),
        "{out}"
    );
}

#[test]
fn outline_rejects_oversize_content_with_guidance() {
    let huge = "a".repeat(2 * 1024 * 1024 + 1);
    let out = render("/huge.rs", &huge);
    assert!(out.starts_with("OUTLINE unavailable:"), "{out}");
    assert!(
        out.contains("exceeds the 2097152-byte outline limit"),
        "{out}"
    );
    assert!(out.contains("mode=\"content\""), "{out}");
}

#[test]
fn outline_handles_crlf_and_windows_paths() {
    let content = "fn a() {\r\nfn b() {\r\n";
    assert_outline("C:\\repo\\src\\main.rs", content, &["L1: fn a", "L2: fn b"]);
    let md = "# Title\r\n\r\n## Sub\r\n";
    assert_outline("D:\\docs\\README.MD", md, &["L1-3: # Title", "L3: ## Sub"]);
}
