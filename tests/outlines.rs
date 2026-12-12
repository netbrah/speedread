//! Golden outlines for every fixture language. Regenerate with
//! `UPDATE_SNAPSHOTS=1 cargo test --test outlines` and review the diff.

use std::fmt::Write;
use std::path::Path;

use speedread::outline::parse_outline;
use speedread::source::Source;

fn render(path: &Path) -> String {
    let src = Source::load(path).unwrap();
    let lang = src.lang.expect("fixture language detected");
    let o = parse_outline(lang, &src.data, &src.lines).expect("outline");
    let mut out = String::new();
    for (i, s) in o.symbols.iter().enumerate() {
        let collapse = s
            .collapse
            .map(|(a, b)| format!(" ⋯{}-{}", a + 1, b + 1))
            .unwrap_or_default();
        writeln!(
            out,
            "{}{:?} {} {}-{}{} | {}",
            "  ".repeat(s.depth as usize),
            s.kind,
            o.qualified_name(i),
            s.start + 1,
            s.end + 1,
            collapse,
            s.label
        )
        .unwrap();
    }
    out
}

#[test]
fn outlines_match_snapshots() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let update = std::env::var_os("UPDATE_SNAPSHOTS").is_some();
    let mut failures = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e != "outline"))
        .collect();
    entries.sort();
    assert!(entries.len() >= 20, "fixtures missing");
    for path in entries {
        let got = render(&path);
        let snap = path.with_extension(format!(
            "{}.outline",
            path.extension().unwrap().to_string_lossy()
        ));
        if update || !snap.exists() {
            std::fs::write(&snap, &got).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&snap).unwrap();
        if want != got {
            failures.push(format!(
                "{}:\n--- want\n{want}--- got\n{got}",
                path.display()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "outline snapshots differ:\n{}",
        failures.join("\n")
    );
}

use speedread::lang::LangId;
use speedread::outline::{ByteSpan, DocLink, Outline, SpanKind, Symbol, Visibility};
use speedread::source::line_starts;

fn outline_of(lang: LangId, src: &str) -> Outline {
    let bytes = src.as_bytes();
    parse_outline(lang, bytes, &line_starts(bytes)).expect("outline")
}

fn sym<'a>(o: &'a Outline, query: &str) -> &'a Symbol {
    let hits = o.find(query);
    assert!(
        !hits.is_empty(),
        "symbol {query:?} not found; have: {:?}",
        o.symbols
            .iter()
            .enumerate()
            .map(|(i, _)| o.qualified_name(i))
            .collect::<Vec<_>>()
    );
    &o.symbols[hits[0]]
}

fn offset_of(src: &str, needle: &str) -> u32 {
    src.find(needle)
        .unwrap_or_else(|| panic!("needle {needle:?} not in source")) as u32
}

fn elided_contains_line(ranges: &[(u32, u32)], line: u32) -> bool {
    ranges.iter().any(|&(a, b)| a <= line && line <= b)
}

#[test]
fn rust_tier1_metadata_spans_and_elide() {
    let src = r##"#![cfg(target_os = "macos")]
#![no_std]
//! Fast parser for wire frames. Second sentence ignored.
//!
//! Extra paragraph.

use std::io;
pub(crate) use crate::internal;
pub use crate::exported::Frame;

// Pure prose comment line 1.
// Pure prose comment line 2.

// SAFETY: pointer is aligned and non-null
// clippy::too_many_arguments
// allow(dead_code)
// cfg(unix)

/// Doc comment on parser.
#[cfg(target_os = "macos")]
#[deprecated(note = "use v2")]
pub struct Parser<'a> {
    buf: &'a [u8],
}

pub(crate) struct CrateOnly;
struct PrivateStruct;

pub trait Reader: Clone + Send {
    fn read_byte(&mut self) -> u8;
}

pub trait PlainTrait {
    fn ping(&self);
}

trait PrivateTrait {
    fn secret(&self);
}

impl<'a> Parser<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        let s = "hello"; // trailing comment
        let raw = r#"world"#;
        let _ = (s, raw);
        Self { buf }
    }

    pub(crate) fn crate_fn(&self) {}
    fn private_fn(&self) {}
}

impl std::fmt::Display for PrivateStruct {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        /* block prose */
        /* inline */ let _x = 1;
        f.write_str("ok")
    }
}

#[macro_export]
macro_rules! pub_mac {
    () => {};
}

macro_rules! priv_mac {
    () => {};
}

#[cfg(not(test))]
pub fn prod_only() {}

#[tokio::test(flavor = "multi_thread")]
async fn async_case() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper() {}

    struct TestFixture;

    impl TestFixture {
        fn build() {}
    }

    #[test]
    fn unit_case() {}

    #[rstest]
    fn param_case() {}

    #[bench]
    fn bench_case() {}
}
"##;
    let o = outline_of(LangId::Rust, src);
    assert_eq!(
        o.module_doc.as_deref(),
        Some("Fast parser for wire frames.")
    );
    assert_eq!(o.file_attrs, vec!["cfg(target_os = \"macos\")", "no_std"]);
    assert!(o.links.is_empty());

    let parser = sym(&o, "Parser");
    assert_eq!(parser.visibility, Visibility::Public);
    assert!(!parser.is_test);
    assert_eq!(
        parser.attrs,
        vec![
            "cfg(target_os = \"macos\")",
            "deprecated(note = \"use v2\")"
        ]
    );
    assert_eq!(parser.container_sig, None);
    assert_eq!(parser.value_shape, None);

    assert_eq!(sym(&o, "CrateOnly").visibility, Visibility::Private);
    assert_eq!(sym(&o, "PrivateStruct").visibility, Visibility::Private);

    let reader = sym(&o, "Reader");
    assert_eq!(reader.visibility, Visibility::Public);
    assert_eq!(
        reader.container_sig.as_deref(),
        Some("trait Reader: Clone + Send")
    );
    assert_eq!(sym(&o, "Reader.read_byte").visibility, Visibility::Public);
    assert_eq!(sym(&o, "PlainTrait").container_sig, None);
    assert_eq!(sym(&o, "PrivateTrait").visibility, Visibility::Private);
    assert_eq!(
        sym(&o, "PrivateTrait.secret").visibility,
        Visibility::Private
    );

    let impl_parser = o
        .symbols
        .iter()
        .find(|s| s.kind == speedread::outline::Kind::Impl && s.name == "Parser")
        .unwrap();
    assert_eq!(impl_parser.visibility, Visibility::Unknown);
    assert_eq!(
        impl_parser.container_sig.as_deref(),
        Some("impl<'a> Parser<'a>")
    );
    assert_eq!(sym(&o, "Parser.new").visibility, Visibility::Public);
    assert_eq!(sym(&o, "Parser.crate_fn").visibility, Visibility::Private);
    assert_eq!(sym(&o, "Parser.private_fn").visibility, Visibility::Private);

    let impl_display = o
        .symbols
        .iter()
        .find(|s| s.kind == speedread::outline::Kind::Impl && s.name == "PrivateStruct")
        .unwrap();
    assert_eq!(
        impl_display.container_sig.as_deref(),
        Some("impl std::fmt::Display for PrivateStruct")
    );
    assert_eq!(sym(&o, "PrivateStruct.fmt").visibility, Visibility::Public);

    assert_eq!(sym(&o, "pub_mac").visibility, Visibility::Public);
    assert_eq!(sym(&o, "priv_mac").visibility, Visibility::Private);

    assert!(!sym(&o, "prod_only").is_test);
    assert!(sym(&o, "async_case").is_test);
    assert!(sym(&o, "tests").is_test);
    assert!(sym(&o, "tests.helper").is_test);
    assert!(sym(&o, "tests.TestFixture").is_test);
    assert!(sym(&o, "tests.TestFixture.build").is_test);
    assert!(sym(&o, "tests.unit_case").is_test);
    assert!(sym(&o, "tests.param_case").is_test);
    assert!(sym(&o, "tests.bench_case").is_test);

    assert_eq!(
        o.span_kind_at(offset_of(src, "std::io")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "crate::internal")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "crate::exported")),
        Some(SpanKind::ReExport)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "Pure prose")),
        Some(SpanKind::Comment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "SAFETY:")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "clippy::")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "allow(dead_code)")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "cfg(unix)")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "\"hello\"")),
        Some(SpanKind::String)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "r#\"world\"#")),
        Some(SpanKind::String)
    );
    assert_eq!(o.span_kind_at(offset_of(src, "let _ =")), None);

    let line_of = |needle: &str| {
        src[..offset_of(src, needle) as usize]
            .bytes()
            .filter(|&b| b == b'\n')
            .count() as u32
    };
    let p1 = line_of("Pure prose comment line 1.");
    let p2 = line_of("Pure prose comment line 2.");
    assert!(o.elide_comments.contains(&(p1, p2)));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("/* block prose */")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("//! Fast parser")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("/// Doc comment")
    ));
    assert!(!elided_contains_line(&o.elide_comments, line_of("SAFETY:")));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("clippy::")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("allow(dead_code)")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("cfg(unix)")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("trailing comment")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("/* inline */")
    ));
}

#[test]
fn rust_file_level_cfg_test_marks_symbols() {
    let src = "#![cfg(test)]\n\nfn helper() {}\n";
    let o = outline_of(LangId::Rust, src);
    assert_eq!(o.file_attrs, vec!["cfg(test)"]);
    assert!(sym(&o, "helper").is_test);

    let block_doc = format!(
        "/*! {} Second sentence. */\n#[cfg_attr(test, derive(Debug))]\npub struct CfgAttrItem;\n#[cfg(all(test, unix))]\nfn unix_test() {{}}\n#[async_std::test]\nasync fn async_std_case() {{}}\n",
        "word ".repeat(40)
    );
    let o2 = outline_of(LangId::Rust, &block_doc);
    let doc = o2.module_doc.as_deref().expect("block module_doc");
    assert!(doc.chars().count() <= 120);
    assert!(doc.ends_with('…'));
    assert!(!sym(&o2, "CfgAttrItem").is_test);
    assert!(sym(&o2, "unix_test").is_test);
    assert!(sym(&o2, "async_std_case").is_test);
}

#[test]
fn js_and_tsx_edge_cases() {
    let js_src = r#"export const a = () => `outer ${`inner ${"lit"}`} tail`, b = () => 2;
function localOnly() {}
"#;
    let o = outline_of(LangId::JavaScript, js_src);
    assert_eq!(sym(&o, "a").visibility, Visibility::Public);
    assert_eq!(sym(&o, "b").visibility, Visibility::Public);
    assert_eq!(sym(&o, "localOnly").visibility, Visibility::Private);
    assert_eq!(
        o.span_kind_at(offset_of(js_src, "outer")),
        Some(SpanKind::String)
    );
    assert_eq!(
        o.span_kind_at(offset_of(js_src, "inner")),
        Some(SpanKind::String)
    );
    assert_eq!(
        o.span_kind_at(offset_of(js_src, "\"lit\"")),
        Some(SpanKind::String)
    );
    assert_eq!(
        o.span_kind_at(offset_of(js_src, "tail")),
        Some(SpanKind::String)
    );

    let tsx_src = r#"import React from "react";
export function Card() {
  return (
    <div className="card">
      {/* jsx comment */}
    </div>
  );
}
"#;
    let ot = outline_of(LangId::Tsx, tsx_src);
    assert_eq!(sym(&ot, "Card").visibility, Visibility::Public);
    assert_eq!(
        ot.span_kind_at(offset_of(tsx_src, "\"react\"")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        ot.span_kind_at(offset_of(tsx_src, "\"card\"")),
        Some(SpanKind::String)
    );
    assert_eq!(
        ot.span_kind_at(offset_of(tsx_src, "/* jsx comment */")),
        Some(SpanKind::Comment)
    );
    let jsx_line = tsx_src[..offset_of(tsx_src, "/* jsx comment */") as usize]
        .bytes()
        .filter(|&b| b == b'\n')
        .count() as u32;
    assert!(!elided_contains_line(&ot.elide_comments, jsx_line));
}

#[test]
fn go_multiline_import_with_multiple_comments() {
    let src = r#"package demo

import (
	// first group
	"fmt" // inline import comment
	// second group
	"os"
)

func Use() {
	fmt.Println(os.Args)
}
"#;
    let o = outline_of(LangId::Go, src);
    assert_eq!(o.module_doc, None);
    for w in o.spans.windows(2) {
        assert!(w[0].start < w[0].end && w[0].end <= w[1].start);
    }
    assert_eq!(
        o.span_kind_at(offset_of(src, "// first group")),
        Some(SpanKind::Comment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "\"fmt\"")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "// inline import comment")),
        Some(SpanKind::Comment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "// second group")),
        Some(SpanKind::Comment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "\"os\"")),
        Some(SpanKind::Import)
    );
    let line_of = |needle: &str| {
        src[..offset_of(src, needle) as usize]
            .bytes()
            .filter(|&b| b == b'\n')
            .count() as u32
    };
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("// first group")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("// inline import comment")
    ));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("// second group")
    ));
}

#[test]
fn typescript_and_js_tier1_metadata_spans_and_elide() {
    let src = r#"/// <reference types="node" />
/** @jsx h */
// @ts-nocheck
import { Base } from "./base";
export { Helper } from "./helper";
export * from "./all";

// Plain TS comment line 1.
// Plain TS comment line 2.

// @ts-expect-error legacy call
// @ts-ignore next line
/* eslint-disable no-console */

@Injectable()
export class Server<T> extends Base implements Runnable {
  @Get("/health")
  public health(): string {
    const label = `status: ${compute("ok")}`; // inline note
    return label;
  }

  private secret(): void {}
  protected internal(): void {}
  #hashPriv(): void {}
  private privArrow = () => 1;
  pubArrow = () => 2;
}

@Sealed
class LocalBox extends Base {}

export abstract class Worker extends Base {
  protected abstract step(): void;
}

export interface Stream extends Base {
  read(): void;
}

export function pubFn() {}
function privFn() {}
export const pubArrow = () => 1;
const privArrow = () => 2;

describe("Server", () => {
  it("runs", () => {
    pubFn();
  });
});
"#;
    let o = outline_of(LangId::TypeScript, src);
    assert_eq!(o.module_doc, None);
    assert!(o.file_attrs.is_empty());

    let server = sym(&o, "Server");
    assert_eq!(server.visibility, Visibility::Public);
    assert!(!server.is_test);
    assert_eq!(server.attrs, vec!["Injectable()"]);
    assert_eq!(
        server.container_sig.as_deref(),
        Some("class Server<T> extends Base implements Runnable")
    );

    let health = sym(&o, "Server.health");
    assert_eq!(health.visibility, Visibility::Public);
    assert_eq!(health.attrs, vec!["Get(\"/health\")"]);

    assert_eq!(sym(&o, "Server.secret").visibility, Visibility::Private);
    assert_eq!(sym(&o, "Server.internal").visibility, Visibility::Private);
    assert_eq!(sym(&o, "Server.#hashPriv").visibility, Visibility::Private);
    assert_eq!(sym(&o, "Server.privArrow").visibility, Visibility::Private);
    assert_eq!(sym(&o, "Server.pubArrow").visibility, Visibility::Public);

    let local_box = sym(&o, "LocalBox");
    assert_eq!(local_box.visibility, Visibility::Private);
    assert_eq!(local_box.attrs, vec!["Sealed"]);
    assert_eq!(
        local_box.container_sig.as_deref(),
        Some("class LocalBox extends Base")
    );

    let worker = sym(&o, "Worker");
    assert_eq!(worker.visibility, Visibility::Public);
    assert_eq!(
        worker.container_sig.as_deref(),
        Some("abstract class Worker extends Base")
    );
    assert_eq!(sym(&o, "Worker.step").visibility, Visibility::Private);

    let stream = sym(&o, "Stream");
    assert_eq!(stream.visibility, Visibility::Public);
    assert_eq!(
        stream.container_sig.as_deref(),
        Some("interface Stream extends Base")
    );
    assert_eq!(sym(&o, "Stream.read").visibility, Visibility::Public);

    assert_eq!(sym(&o, "pubFn").visibility, Visibility::Public);
    assert_eq!(sym(&o, "privFn").visibility, Visibility::Private);
    assert_eq!(sym(&o, "pubArrow").visibility, Visibility::Public);
    assert_eq!(sym(&o, "privArrow").visibility, Visibility::Private);

    assert!(!sym(&o, "Server").is_test);
    let suite = o
        .symbols
        .iter()
        .find(|s| s.kind == speedread::outline::Kind::Test && s.name == "Server")
        .unwrap();
    assert!(suite.is_test);
    let case = o
        .symbols
        .iter()
        .find(|s| s.kind == speedread::outline::Kind::Test && s.name == "runs")
        .unwrap();
    assert!(case.is_test);

    assert_eq!(
        o.span_kind_at(offset_of(src, "/// <reference")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "@jsx h")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "@ts-nocheck")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "@ts-expect-error")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "@ts-ignore")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "eslint-disable")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "Plain TS comment")),
        Some(SpanKind::Comment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "./base")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "./helper")),
        Some(SpanKind::ReExport)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "./all")),
        Some(SpanKind::ReExport)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "export function pubFn")),
        None
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "status:")),
        Some(SpanKind::String)
    );
    assert_eq!(o.span_kind_at(offset_of(src, "compute")), None);
    assert_eq!(
        o.span_kind_at(offset_of(src, "\"ok\"")),
        Some(SpanKind::String)
    );

    let line_of = |needle: &str| {
        src[..offset_of(src, needle) as usize]
            .bytes()
            .filter(|&b| b == b'\n')
            .count() as u32
    };
    assert!(o.elide_comments.contains(&(
        line_of("Plain TS comment line 1."),
        line_of("Plain TS comment line 2.")
    )));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("/// <reference")
    ));
    assert!(!elided_contains_line(&o.elide_comments, line_of("@jsx h")));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("@ts-nocheck")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("@ts-expect-error")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("@ts-ignore")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("eslint-disable")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("inline note")
    ));
}

#[test]
fn python_tier1_metadata_spans_and_elide() {
    let src = r#"#!/usr/bin/env python3
"""Service runtime helpers. Second sentence.

Extra paragraph.
"""
from __future__ import annotations
import os
from pathlib import Path

# Regular prose comment
# Second prose line

# type: ignore[misc]
# noqa: F401
# pragma: no cover
# pylint: disable=too-few-public-methods
# pyright: ignore
# fmt: off
# isort: skip

def public_fn(x):
    """Multi-statement docstring."""
    msg = f"val={compute('x')}"  # trailing comment
    return msg

def _private_fn():
    pass

def __mangled_fn():
    pass

def sole_docstring():
    """Cannot elide sole statement."""

def sole_with_comment():
    # safe comment
    """Cannot elide sole statement either."""

def fstring_first(x):
    f"""not a docstring {x}"""
    return x

def bstring_first():
    b"""not a docstring"""
    return 1

@dataclass
class MyApp(BaseApp, Mixin):
    """Class doc."""
    x: int = 0

    def __init__(self):
        self.x = 1

    @property
    def name(self):
        return "app"

    def _helper(self):
        return 0

    def __secret(self):
        return 0

class Plain:
    pass

@pytest.mark.skip(reason="slow")
def check_marked():
    pass

def test_direct():
    pass

class TestSuite:
    def setup_method(self):
        pass

    def test_case(self):
        pass
"#;
    let o = outline_of(LangId::Python, src);
    assert_eq!(o.module_doc.as_deref(), Some("Service runtime helpers."));
    assert!(o.file_attrs.is_empty());

    assert_eq!(sym(&o, "public_fn").visibility, Visibility::Public);
    assert!(!sym(&o, "public_fn").is_test);
    assert_eq!(sym(&o, "_private_fn").visibility, Visibility::Private);
    assert_eq!(sym(&o, "__mangled_fn").visibility, Visibility::Private);

    let app = sym(&o, "MyApp");
    assert_eq!(app.visibility, Visibility::Public);
    assert_eq!(app.attrs, vec!["dataclass"]);
    assert_eq!(
        app.container_sig.as_deref(),
        Some("class MyApp(BaseApp, Mixin)")
    );
    assert_eq!(sym(&o, "MyApp.__init__").visibility, Visibility::Public);
    assert_eq!(sym(&o, "MyApp.name").attrs, vec!["property"]);
    assert_eq!(sym(&o, "MyApp._helper").visibility, Visibility::Private);
    assert_eq!(sym(&o, "MyApp.__secret").visibility, Visibility::Private);
    assert_eq!(sym(&o, "Plain").container_sig, None);

    let marked = sym(&o, "check_marked");
    assert!(marked.is_test);
    assert_eq!(marked.attrs, vec!["pytest.mark.skip(reason=\"slow\")"]);
    assert!(sym(&o, "test_direct").is_test);
    assert!(sym(&o, "TestSuite").is_test);
    assert!(sym(&o, "TestSuite.setup_method").is_test);
    assert!(sym(&o, "TestSuite.test_case").is_test);

    assert_eq!(
        o.span_kind_at(offset_of(src, "#!/usr/bin/env")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "type: ignore")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "noqa: F401")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "pragma: no cover")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "pylint:")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "pyright:")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "fmt: off")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "isort: skip")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "Regular prose")),
        Some(SpanKind::Comment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "import os")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "from pathlib")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "from __future__")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "val=")),
        Some(SpanKind::String)
    );
    assert_eq!(o.span_kind_at(offset_of(src, "compute")), None);
    assert_eq!(
        o.span_kind_at(offset_of(src, "'x'")),
        Some(SpanKind::String)
    );

    let line_of = |needle: &str| {
        src[..offset_of(src, needle) as usize]
            .bytes()
            .filter(|&b| b == b'\n')
            .count() as u32
    };
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("Regular prose comment")
    ));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("Service runtime helpers.")
    ));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("Multi-statement docstring.")
    ));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("Class doc.")
    ));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("# safe comment")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("#!/usr/bin/env")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("type: ignore")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("noqa: F401")
    ));
    assert!(!elided_contains_line(&o.elide_comments, line_of("pragma:")));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("trailing comment")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("Cannot elide sole statement.")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("Cannot elide sole statement either.")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("f\"\"\"not a docstring")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("b\"\"\"not a docstring")
    ));

    let f_mod = outline_of(LangId::Python, "f\"\"\"dynamic {x}\"\"\"\nimport os\n");
    assert_eq!(f_mod.module_doc, None);
    let b_mod = outline_of(LangId::Python, "b\"\"\"bytes\"\"\"\nimport os\n");
    assert_eq!(b_mod.module_doc, None);
}

#[test]
fn go_tier1_metadata_spans_and_elide() {
    let src = r#"//go:build linux && amd64
// +build linux,amd64

// Package server serves HTTP endpoints. Second sentence.
//
// More details.
package server

import (
	// standard library
	"fmt"
)

//go:generate stringer -type=Mode
//export ExportedToC

// Pure prose comment.

// Server handles incoming requests.
// Additional Go godoc line.
type Server struct{}
type helper struct{}

func NewServer() *Server {
	s := "hello" // trailing note
	r := `raw`
	fmt.Println(s, r)
	return &Server{}
}

func internal() {}
func TestParse() {}
func Test_edge() {}
func BenchmarkSort() {}
func FuzzDecode() {}
func ExampleServer() {}
func TestingHelper() {}
"#;
    let o = outline_of(LangId::Go, src);
    assert_eq!(
        o.file_attrs,
        vec!["go:build linux && amd64", "+build linux,amd64"]
    );
    assert_eq!(
        o.module_doc.as_deref(),
        Some("Package server serves HTTP endpoints.")
    );

    assert_eq!(sym(&o, "Server").visibility, Visibility::Public);
    assert_eq!(sym(&o, "helper").visibility, Visibility::Private);
    assert_eq!(sym(&o, "NewServer").visibility, Visibility::Public);
    assert_eq!(sym(&o, "internal").visibility, Visibility::Private);

    assert!(sym(&o, "TestParse").is_test);
    assert!(sym(&o, "Test_edge").is_test);
    assert!(sym(&o, "BenchmarkSort").is_test);
    assert!(sym(&o, "FuzzDecode").is_test);
    assert!(sym(&o, "ExampleServer").is_test);
    assert!(!sym(&o, "TestingHelper").is_test);
    assert!(!sym(&o, "NewServer").is_test);

    assert_eq!(
        o.span_kind_at(offset_of(src, "//go:build")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "// +build")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "//go:generate")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "//export")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "\"fmt\"")),
        Some(SpanKind::Import)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "// standard library")),
        Some(SpanKind::Comment)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "\"hello\"")),
        Some(SpanKind::String)
    );
    assert_eq!(
        o.span_kind_at(offset_of(src, "`raw`")),
        Some(SpanKind::String)
    );
    assert_eq!(o.span_kind_at(offset_of(src, "fmt.Println")), None);

    let line_of = |needle: &str| {
        src[..offset_of(src, needle) as usize]
            .bytes()
            .filter(|&b| b == b'\n')
            .count() as u32
    };
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("Pure prose comment.")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("Server handles incoming requests.")
    ));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("Additional Go godoc line.")
    ));
    assert!(elided_contains_line(
        &o.elide_comments,
        line_of("// standard library")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("//go:build")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("// +build")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("//go:generate")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("//export")
    ));
    assert!(!elided_contains_line(
        &o.elide_comments,
        line_of("trailing note")
    ));
}

#[test]
fn spans_and_elide_invariants_across_all_fixtures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "outline") {
            continue;
        }
        let src = Source::load(&path).unwrap();
        let lang = src.lang.unwrap();
        let o = parse_outline(lang, &src.data, &src.lines).unwrap();
        if lang.is_structured_data() {
            assert!(
                o.spans.is_empty(),
                "{}: structured has spans",
                path.display()
            );
            assert!(
                o.elide_comments.is_empty(),
                "{}: structured has elide_comments",
                path.display()
            );
            assert!(o.module_doc.is_none());
            assert!(o.file_attrs.is_empty());
            continue;
        }
        for w in o.spans.windows(2) {
            assert!(
                w[0].start < w[0].end && w[0].end <= w[1].start,
                "{}: spans not sorted/non-overlapping: {:?} vs {:?}",
                path.display(),
                w[0],
                w[1]
            );
        }
        for s in &o.spans {
            assert_eq!(o.span_kind_at(s.start), Some(s.kind));
            assert_eq!(o.span_kind_at(s.end - 1), Some(s.kind));
        }
        for w in o.elide_comments.windows(2) {
            assert!(
                w[0].0 <= w[0].1 && w[0].1 + 1 < w[1].0,
                "{}: elide_comments not merged/sorted: {:?} vs {:?}",
                path.display(),
                w[0],
                w[1]
            );
        }
    }
}

#[test]
fn heap_bytes_accounts_for_metadata_fields() {
    let mut o = Outline::default();
    let base = o.heap_bytes();
    o.module_doc = Some("a".repeat(80));
    o.file_attrs.push("cfg(unix)".to_string());
    o.links.push(DocLink {
        label: "Guide".into(),
        target: "docs/guide.md".into(),
        anchor: Some("install".into()),
        line: 4,
    });
    o.spans.push(ByteSpan {
        start: 0,
        end: 10,
        kind: SpanKind::Comment,
    });
    o.elide_comments.push((0, 3));
    assert!(o.heap_bytes() > base + 100);
}

#[test]
fn trailing_comments_on_attrs_and_decorators_preserved() {
    let rust_src = r#"#[test]
#[ignore] // slow network test
fn slow() {}

#[cfg(test)] // unit tests
mod tests {
    fn helper() {}
}

#[macro_export] // crate root
macro_rules! exported_mac {
    () => {};
}
"#;
    let ro = outline_of(LangId::Rust, rust_src);
    let slow = sym(&ro, "slow");
    assert_eq!(slow.attrs, vec!["test", "ignore"]);
    assert!(slow.is_test);
    assert_eq!(sym(&ro, "tests").attrs, vec!["cfg(test)"]);
    assert!(sym(&ro, "tests").is_test);
    assert!(sym(&ro, "tests.helper").is_test);
    let mac = sym(&ro, "exported_mac");
    assert_eq!(mac.attrs, vec!["macro_export"]);
    assert_eq!(mac.visibility, Visibility::Public);

    let ts_src = r#"class Api {
  @Auth()
  @Get("/h") // probe
  health() {}
}
"#;
    let to = outline_of(LangId::TypeScript, ts_src);
    assert_eq!(sym(&to, "Api.health").attrs, vec!["Auth()", "Get(\"/h\")"]);
}

#[test]
fn ts_and_js_container_sig_requires_heritage() {
    let ts_src = r#"export class Plain {}
export interface PlainIface {
  id: string;
}
export abstract class PlainAbstract {}
export class ImplOnly implements Runnable {}
export class Sub extends Base {}
export interface SubIface extends PlainIface {}
"#;
    let to = outline_of(LangId::TypeScript, ts_src);
    assert_eq!(sym(&to, "Plain").container_sig, None);
    assert_eq!(sym(&to, "PlainIface").container_sig, None);
    assert_eq!(sym(&to, "PlainAbstract").container_sig, None);
    assert_eq!(
        sym(&to, "ImplOnly").container_sig.as_deref(),
        Some("class ImplOnly implements Runnable")
    );
    assert_eq!(
        sym(&to, "Sub").container_sig.as_deref(),
        Some("class Sub extends Base")
    );
    assert_eq!(
        sym(&to, "SubIface").container_sig.as_deref(),
        Some("interface SubIface extends PlainIface")
    );

    let js_src = "class JsPlain {}\nclass JsSub extends Base {}\n";
    let jo = outline_of(LangId::JavaScript, js_src);
    assert_eq!(sym(&jo, "JsPlain").container_sig, None);
    assert_eq!(
        sym(&jo, "JsSub").container_sig.as_deref(),
        Some("class JsSub extends Base")
    );
}

#[test]
fn mypy_and_case_insensitive_nolint_directives() {
    let py_src = "# mypy: ignore-errors\n# plain python prose\n\ndef f():\n    return 1\n";
    let po = outline_of(LangId::Python, py_src);
    assert_eq!(
        po.span_kind_at(offset_of(py_src, "mypy:")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        po.span_kind_at(offset_of(py_src, "plain python prose")),
        Some(SpanKind::Comment)
    );
    assert!(!elided_contains_line(&po.elide_comments, 0));
    assert!(elided_contains_line(&po.elide_comments, 1));

    let cpp_src = "// NOLINT\n// NOLINTNEXTLINE(modernize-use-auto)\n// regular cpp comment\n\nint main() { return 0; }\n";
    let co = outline_of(LangId::Cpp, cpp_src);
    assert_eq!(
        co.span_kind_at(offset_of(cpp_src, "NOLINT")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        co.span_kind_at(offset_of(cpp_src, "NOLINTNEXTLINE")),
        Some(SpanKind::DirectiveComment)
    );
    assert_eq!(
        co.span_kind_at(offset_of(cpp_src, "regular cpp comment")),
        Some(SpanKind::Comment)
    );
    assert!(!elided_contains_line(&co.elide_comments, 0));
    assert!(!elided_contains_line(&co.elide_comments, 1));
    assert!(elided_contains_line(&co.elide_comments, 2));
}

#[test]
fn outline_find_and_suggest_handle_abbreviations_camelcase_and_normalization() {
    let rs = r#"
pub mod auth_svc {
    pub fn parseConfiguration() {}
    pub fn xml_parser() {}
    pub fn build_database_transaction() {}
    pub fn handle_http_request() {}
    pub fn process_response() {}
    pub fn initialize_workspace() {}
    pub fn verify_token() {}
}
"#;
    let o = outline_of(LangId::Rust, rs);
    assert_eq!(o.find("crate::auth_svc::xml_parser").len(), 1);
    assert_eq!(o.find("self::auth_svc::xml_parser").len(), 1);
    assert_eq!(o.find("super::xml_parser").len(), 1);
    assert_eq!(o.find("auth_svc:xml_parser/2").len(), 1);
    assert_eq!(o.find("xml_parser/1").len(), 1);

    let s_cfg = o.suggest("parseCfg", 3);
    assert_eq!(
        s_cfg.first().map(String::as_str),
        Some("auth_svc.parseConfiguration"),
        "{s_cfg:?}"
    );
    let s_xml = o.suggest("XMLParser", 3);
    assert_eq!(
        s_xml.first().map(String::as_str),
        Some("auth_svc.xml_parser"),
        "{s_xml:?}"
    );
    let s_mod = o.suggest("auth_svc:parseCfg/2", 3);
    assert_eq!(
        s_mod.first().map(String::as_str),
        Some("auth_svc.parseConfiguration"),
        "{s_mod:?}"
    );
    let s_db = o.suggest("buildDbTxn", 3);
    assert_eq!(
        s_db.first().map(String::as_str),
        Some("auth_svc.build_database_transaction"),
        "{s_db:?}"
    );
    let s_req = o.suggest("handleHttpReq", 3);
    assert_eq!(
        s_req.first().map(String::as_str),
        Some("auth_svc.handle_http_request"),
        "{s_req:?}"
    );
    let s_resp = o.suggest("procResp", 3);
    assert_eq!(
        s_resp.first().map(String::as_str),
        Some("auth_svc.process_response"),
        "{s_resp:?}"
    );
    let s_ws = o.suggest("initWs", 3);
    assert_eq!(
        s_ws.first().map(String::as_str),
        Some("auth_svc.initialize_workspace"),
        "{s_ws:?}"
    );
    let s_tok = o.suggest("verifyTok", 3);
    assert_eq!(
        s_tok.first().map(String::as_str),
        Some("auth_svc.verify_token"),
        "{s_tok:?}"
    );
}

#[test]
fn c_extern_c_header_and_split_if_else_branch_views_outline_cleanly() {
    let header = r#"
#ifndef DEMO_H
#define DEMO_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct Context {
    int fd;
} Context;

int ctx_open(Context *ctx, const char *path);
void ctx_close(Context *ctx);

#ifdef __cplusplus
}
#endif

#endif
"#;
    let ho = outline_of(LangId::C, header);
    assert_eq!(ho.find("Context").len(), 1, "{:?}", ho.symbols);
    assert_eq!(ho.find("ctx_open").len(), 1, "{:?}", ho.symbols);
    assert_eq!(ho.find("ctx_close").len(), 1, "{:?}", ho.symbols);

    let split_sig = r#"
#if defined(USE_FAST)
int compute(int a, int b)
#else
int compute(int a, int b, int flags)
#endif
{
    return a + b;
}

#ifdef PLATFORM_A
void init_platform_a(void) {
#else
void init_platform_b(void) {
#endif
    int x = 1;
    (void)x;
}
"#;
    let so = outline_of(LangId::C, split_sig);
    let computes = so.find("compute");
    assert_eq!(computes.len(), 2, "{:?}", so.symbols);
    assert_ne!(so.symbols[computes[0]].def, so.symbols[computes[1]].def);
    assert_eq!(so.find("init_platform_a").len(), 1, "{:?}", so.symbols);
    assert_eq!(so.find("init_platform_b").len(), 1, "{:?}", so.symbols);
}

#[test]
fn asciidoc_outline_slugs_includes_and_link_annotations() {
    assert_eq!(
        speedread::lang::detect(Path::new("docs/guide.adoc"), b""),
        Some(LangId::AsciiDoc)
    );
    assert_eq!(
        speedread::lang::detect(Path::new("docs/spec.asciidoc"), b""),
        Some(LangId::AsciiDoc)
    );

    let adoc = "\
= Architecture

Overview paragraph.

== Networking

Detail line 1.
include::chapters/net.adoc[leveloffset=+1]
Detail line 2.
Detail line 3.

----
== Fake Heading
include::chapters/fake.adoc[]
----

=== TLS Handshake

Step 1.
Step 2.
include::chapters/tls.adoc[]
Step 3.
";
    let o = outline_of(LangId::AsciiDoc, adoc);
    assert_eq!(o.symbols.len(), 3);
    assert_eq!(o.symbols[0].label, "= Architecture");
    assert_eq!(o.symbols[1].label, "== Networking");
    assert_eq!(o.symbols[2].label, "=== TLS Handshake");
    assert_eq!(o.find("networking"), vec![1]);
    assert_eq!(o.find("tls-handshake"), vec![2]);
    assert_eq!(o.symbols[0].collapse, None);
    assert_eq!(o.symbols[1].collapse, None);
    assert!(o.symbols[2].collapse.is_some());

    let links: Vec<(u32, String)> = o.links.iter().map(|l| (l.line, l.target.clone())).collect();
    assert_eq!(
        links,
        vec![
            (7, "chapters/net.adoc".to_string()),
            (20, "chapters/tls.adoc".to_string()),
        ]
    );

    let rendered = speedread::render::outline_text_with_links(
        &o,
        0,
        adoc.lines().count().saturating_sub(1),
        None,
        &links,
    );
    assert!(
        rendered.contains("→ chapters/net.adoc"),
        "expected networking include annotation:\n{rendered}"
    );
    assert!(
        rendered.contains("→ chapters/tls.adoc"),
        "expected tls include annotation:\n{rendered}"
    );
    assert!(
        !rendered.contains("fake.adoc"),
        "delimited block include leaked:\n{rendered}"
    );
}
