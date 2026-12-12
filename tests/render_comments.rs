use std::path::{Path, PathBuf};

use speedread::engine::{Config, Engine};
use speedread::outline::{Outline, parse_outline};
use speedread::read::{Mode, ReadRequest, read};
use speedread::render::{compact_skeleton, push_lines, skeleton};
use speedread::source::{Source, Stamp};
use speedread::tokens;
use speedread::workspace::Workspace;

fn make_source(name: &str, text: &str) -> Source {
    Source::from_bytes(
        PathBuf::from(name),
        text.as_bytes().to_vec(),
        Stamp {
            len: text.len() as u64,
            mtime_ns: 0,
            ino: 0,
            dev: 0,
        },
    )
}

fn outline_for(src: &Source) -> Outline {
    src.lang
        .and_then(|l| parse_outline(l, &src.data, &src.lines))
        .unwrap_or_default()
}

fn full_rendered(src: &Source, a: usize, b: usize, numbers: bool) -> String {
    let mut out = String::new();
    push_lines(
        &mut out,
        src,
        a,
        b,
        numbers,
        speedread::render::MAX_LINE,
        usize::MAX,
    );
    out
}

fn assert_valid_elided_partition(src: &Source, a: usize, b: usize, rendered: &str) {
    let last = b.min(src.line_count().saturating_sub(1));
    if src.lines.is_empty() || a > last {
        assert!(rendered.is_empty(), "{rendered}");
        return;
    }
    let mut expected_line = a + 1;
    let mut prev_was_marker = false;
    for raw_line in rendered.lines() {
        let (prefix, body) = raw_line
            .split_once('\t')
            .unwrap_or_else(|| panic!("missing tab in line: {raw_line:?}"));
        if let Some((start_s, end_s)) = prefix.split_once('-') {
            let start: usize = start_s.parse().expect("start number");
            let end: usize = end_s.parse().expect("end number");
            assert!(
                !prev_was_marker,
                "adjacent elision markers around line {start} in:\n{rendered}"
            );
            assert_eq!(start, expected_line, "gap before marker in:\n{rendered}");
            assert!(start <= end && end <= last + 1, "bad range {start}-{end}");
            assert!(body.ends_with('⋯'), "marker missing ellipsis: {raw_line:?}");
            expected_line = end + 1;
            prev_was_marker = true;
        } else {
            let line_no: usize = prefix.parse().expect("line number");
            assert_eq!(line_no, expected_line, "gap before line in:\n{rendered}");
            let orig = String::from_utf8_lossy(src.line(line_no - 1));
            if src.line(line_no - 1).len() <= speedread::render::MAX_LINE {
                assert_eq!(body, orig, "line {line_no} content mismatch");
            }
            expected_line = line_no + 1;
            prev_was_marker = false;
        }
    }
    assert_eq!(
        expected_line,
        last + 2,
        "incomplete partition (ended at {expected_line}, want {}) in:\n{rendered}",
        last + 2
    );
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "speedread-render-comments-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn non_code_files_never_strip_comments_or_imports() {
    let md = concat!(
        "# Main Heading\n",
        "## Second Heading\n",
        "### Third Heading\n",
        "* Bullet item one explaining architecture\n",
        "* Bullet item two explaining protocol\n",
        "* Bullet item three explaining retries\n",
        "* Bullet item four explaining metrics\n",
        "// literal slashes in prose one\n",
        "// literal slashes in prose two\n",
        "// literal slashes in prose three\n",
        "from alpha to beta\n",
        "from beta to gamma\n",
        "from gamma to delta\n",
        "from delta to epsilon\n",
    );
    let md_src = make_source("README.md", md);
    let md_o = outline_for(&md_src);
    let md_last = md_src.line_count() - 1;
    let md_sk = skeleton(&md_src, &md_o, 0, md_last, true);
    let md_cp = compact_skeleton(&md_src, &md_o, 0, md_last, true);
    assert_eq!(md_cp, md_sk);
    assert!(md_cp.contains("# Main Heading"));
    assert!(md_cp.contains("## Second Heading"));
    assert!(md_cp.contains("### Third Heading"));
    assert_valid_elided_partition(&md_src, 0, md_last, &md_cp);

    let toml = concat!(
        "# Top-level TOML comment line 1 explaining configuration\n",
        "# Top-level TOML comment line 2 explaining defaults\n",
        "# Top-level TOML comment line 3 explaining overrides\n",
        "# Top-level TOML comment line 4 explaining environments\n",
        "[package]\n",
        "name = \"demo\"\n",
        "version = \"0.1.0\"\n",
    );
    let toml_src = make_source("Cargo.toml", toml);
    let toml_o = outline_for(&toml_src);
    let toml_last = toml_src.line_count() - 1;
    let toml_sk = skeleton(&toml_src, &toml_o, 0, toml_last, true);
    let toml_cp = compact_skeleton(&toml_src, &toml_o, 0, toml_last, true);
    assert_eq!(toml_cp, toml_sk);
    for needle in [
        "line 1 explaining configuration",
        "line 2 explaining defaults",
        "line 3 explaining overrides",
        "line 4 explaining environments",
    ] {
        assert!(toml_cp.contains(needle), "missing {needle} in:\n{toml_cp}");
    }
    assert_valid_elided_partition(&toml_src, 0, toml_last, &toml_cp);

    let yaml = concat!(
        "# YAML comment line 1 describing pipeline\n",
        "# YAML comment line 2 describing stages\n",
        "# YAML comment line 3 describing cache\n",
        "# YAML comment line 4 describing triggers\n",
        "name: ci\n",
        "on: push\n",
    );
    let yaml_src = make_source("ci.yaml", yaml);
    let yaml_o = outline_for(&yaml_src);
    let yaml_last = yaml_src.line_count() - 1;
    let yaml_sk = skeleton(&yaml_src, &yaml_o, 0, yaml_last, true);
    let yaml_cp = compact_skeleton(&yaml_src, &yaml_o, 0, yaml_last, true);
    assert_eq!(yaml_cp, yaml_sk);
    for needle in [
        "line 1 describing pipeline",
        "line 2 describing stages",
        "line 3 describing cache",
        "line 4 describing triggers",
    ] {
        assert!(yaml_cp.contains(needle), "missing {needle} in:\n{yaml_cp}");
    }
    assert_valid_elided_partition(&yaml_src, 0, yaml_last, &yaml_cp);

    let json = concat!(
        "{\n",
        "  \"note\": \"// not a comment\",\n",
        "  \"hash\": \"# not a comment\"\n",
        "}\n",
    );
    let json_src = make_source("config.json", json);
    let json_o = outline_for(&json_src);
    let json_last = json_src.line_count() - 1;
    let json_sk = skeleton(&json_src, &json_o, 0, json_last, true);
    let json_cp = compact_skeleton(&json_src, &json_o, 0, json_last, true);
    assert_eq!(json_cp, json_sk);
    assert!(json_cp.contains("// not a comment"));
    assert!(json_cp.contains("# not a comment"));
    assert_valid_elided_partition(&json_src, 0, json_last, &json_cp);

    let txt = concat!(
        "# Header line in plain text notes\n",
        "# Second hash line in plain text notes\n",
        "# Third hash line in plain text notes\n",
        "// Slash line one in plain text notes\n",
        "// Slash line two in plain text notes\n",
        "// Slash line three in plain text notes\n",
        "* Star line one in plain text notes\n",
        "* Star line two in plain text notes\n",
        "* Star line three in plain text notes\n",
        "from alpha\n",
        "from beta\n",
        "from gamma\n",
        "from delta\n",
    );
    let txt_src = make_source("notes.txt", txt);
    let txt_o = outline_for(&txt_src);
    let txt_last = txt_src.line_count() - 1;
    let txt_full = full_rendered(&txt_src, 0, txt_last, true);
    let txt_sk = skeleton(&txt_src, &txt_o, 0, txt_last, true);
    let txt_cp = compact_skeleton(&txt_src, &txt_o, 0, txt_last, true);
    assert_eq!(txt_sk, txt_full);
    assert_eq!(txt_cp, txt_full);
}

#[test]
fn preserves_directive_doc_and_inline_comments_across_languages() {
    let go_text = concat!(
        "//go:build linux && amd64\n",
        "// +build linux,amd64\n",
        "\n",
        "// Pure Go prose comment line one explaining background history.\n",
        "// Pure Go prose comment line two explaining background history.\n",
        "package netutil\n",
        "\n",
        "//go:generate stringer -type=State\n",
        "//nolint:errcheck\n",
        "//export HandleEvent\n",
        "func HandleEvent(v int) int { // inline trailing note\n",
        "\treturn v + 1\n",
        "}\n",
    );
    let go_src = make_source("netutil.go", go_text);
    let go_o = outline_for(&go_src);
    let go_last = go_src.line_count() - 1;
    let go_cp = compact_skeleton(&go_src, &go_o, 0, go_last, true);
    for keep in [
        "//go:build linux && amd64",
        "// +build linux,amd64",
        "//go:generate stringer -type=State",
        "//nolint:errcheck",
        "//export HandleEvent",
        "// inline trailing note",
    ] {
        assert!(go_cp.contains(keep), "Go missing {keep} in:\n{go_cp}");
    }
    assert!(!go_cp.contains("Pure Go prose"), "{go_cp}");
    assert_valid_elided_partition(&go_src, 0, go_last, &go_cp);

    let rs_text = concat!(
        "//! Inner module doc comment that must stay.\n",
        "\n",
        "// Pure Rust prose license block line one explaining terms.\n",
        "// Pure Rust prose license block line two explaining terms.\n",
        "/* Standalone Rust block prose comment that can be elided. */\n",
        "\n",
        "/// Outer doc comment for exported API.\n",
        "/** Block doc comment for exported API. */\n",
        "// SAFETY: caller guarantees aligned pointer.\n",
        "// clippy::too_many_arguments is intentional.\n",
        "// allow(dead_code) kept for FFI.\n",
        "// cfg(unix) branch only.\n",
        "pub fn run(ptr: *const u8) -> usize {\n",
        "    let x = ptr as usize; // inline rust trailing note\n",
        "    x\n",
        "}\n",
        "\n",
        "pub const RAW: &str = r#\"\n",
        "// raw string line one must never be elided\n",
        "// raw string line two must never be elided\n",
        "// raw string line three must never be elided\n",
        "use fake::import::one;\n",
        "use fake::import::two;\n",
        "use fake::import::three;\n",
        "use fake::import::four;\n",
        "\"#;\n",
    );
    let rs_src = make_source("engine.rs", rs_text);
    let rs_o = outline_for(&rs_src);
    let rs_last = rs_src.line_count() - 1;
    let rs_cp = compact_skeleton(&rs_src, &rs_o, 0, rs_last, true);
    for keep in [
        "//! Inner module doc comment",
        "/// Outer doc comment",
        "/** Block doc comment",
        "// SAFETY: caller guarantees",
        "// clippy::too_many_arguments",
        "// allow(dead_code)",
        "// cfg(unix)",
        "// inline rust trailing note",
        "// raw string line one must never be elided",
        "use fake::import::four;",
    ] {
        assert!(rs_cp.contains(keep), "Rust missing {keep} in:\n{rs_cp}");
    }
    assert!(!rs_cp.contains("Pure Rust prose"), "{rs_cp}");
    assert!(!rs_cp.contains("Standalone Rust block prose"), "{rs_cp}");
    assert_valid_elided_partition(&rs_src, 0, rs_last, &rs_cp);

    let ts_text = concat!(
        "/// <reference types=\"node\" />\n",
        "/** @jsx h */\n",
        "// @ts-nocheck\n",
        "\n",
        "// Plain TypeScript prose comment line one explaining details.\n",
        "// Plain TypeScript prose comment line two explaining details.\n",
        "\n",
        "// @ts-expect-error legacy overload\n",
        "// @ts-ignore deprecated signature\n",
        "/* eslint-disable no-console */\n",
        "export const PORT = 8080; // inline ts trailing note\n",
    );
    let ts_src = make_source("app.tsx", ts_text);
    let ts_o = outline_for(&ts_src);
    let ts_last = ts_src.line_count() - 1;
    let ts_cp = compact_skeleton(&ts_src, &ts_o, 0, ts_last, true);
    for keep in [
        "/// <reference types=\"node\" />",
        "/** @jsx h */",
        "// @ts-nocheck",
        "// @ts-expect-error legacy overload",
        "// @ts-ignore deprecated signature",
        "/* eslint-disable no-console */",
        "// inline ts trailing note",
    ] {
        assert!(ts_cp.contains(keep), "TS missing {keep} in:\n{ts_cp}");
    }
    assert!(!ts_cp.contains("Plain TypeScript prose"), "{ts_cp}");
    assert_valid_elided_partition(&ts_src, 0, ts_last, &ts_cp);

    let cpp_text = concat!(
        "// Pure C++ prose header explaining legacy module behavior.\n",
        "// Pure C++ prose second line explaining legacy module behavior.\n",
        "// NOLINT(bugprone-easily-swappable-parameters)\n",
        "// nolintnextline\n",
        "// SAFETY: buffer lifetime outlives view\n",
        "int add(int a, int b) { return a + b; } // trailing cpp note\n",
    );
    let cpp_src = make_source("math.cpp", cpp_text);
    let cpp_o = outline_for(&cpp_src);
    let cpp_last = cpp_src.line_count() - 1;
    let cpp_cp = compact_skeleton(&cpp_src, &cpp_o, 0, cpp_last, true);
    for keep in [
        "// NOLINT(bugprone-easily-swappable-parameters)",
        "// nolintnextline",
        "// SAFETY: buffer lifetime outlives view",
        "// trailing cpp note",
    ] {
        assert!(cpp_cp.contains(keep), "C++ missing {keep} in:\n{cpp_cp}");
    }
    assert!(!cpp_cp.contains("Pure C++ prose"), "{cpp_cp}");
    assert_valid_elided_partition(&cpp_src, 0, cpp_last, &cpp_cp);
}

#[test]
fn python_preserves_directives_sole_docstrings_and_f_b_strings_while_eliding_prose() {
    let py_text = concat!(
        "#!/usr/bin/env python3\n",
        "\"\"\"Module docstring that can be elided because code follows.\"\"\"\n",
        "\n",
        "# Regular Python prose comment explaining legacy workflow details.\n",
        "# Second line of regular Python prose comment.\n",
        "\n",
        "# mypy: ignore-errors\n",
        "# type: ignore[misc]\n",
        "# noqa: F401\n",
        "# pragma: no cover\n",
        "# pylint: disable=too-many-locals\n",
        "# pyright: reportGeneralTypeIssues=false\n",
        "# fmt: off\n",
        "# isort: skip\n",
        "\n",
        "import os\n",
        "import sys  # noqa: F401\n",
        "import json\n",
        "import math\n",
        "import pathlib\n",
        "import re\n",
        "\n",
        "TIMEOUT = 30  # inline python trailing note\n",
        "\n",
        "def sole_fn_docstring():\n",
        "    \"\"\"Cannot elide sole statement in function.\"\"\"\n",
        "\n",
        "class SoleClassDocstring:\n",
        "    \"\"\"Cannot elide sole statement in class.\"\"\"\n",
        "\n",
        "def fstring_non_doc(x):\n",
        "    f\"\"\"not a docstring {x}\"\"\"\n",
        "    return x\n",
        "\n",
        "def bstring_non_doc():\n",
        "    b\"\"\"not a docstring bytes\"\"\"\n",
        "    return 1\n",
        "\n",
        "def compute(items):\n",
        "    \"\"\"\n",
        "    Compute aggregated result across all input items.\n",
        "    This docstring merges cleanly with the collapsed body.\n",
        "    \"\"\"\n",
        "    total = 0\n",
        "    for item in items:\n",
        "        total += item\n",
        "    return total\n",
    );
    let src = make_source("worker.py", py_text);
    let o = outline_for(&src);
    let last = src.line_count() - 1;
    let sk = skeleton(&src, &o, 0, last, true);
    let cp = compact_skeleton(&src, &o, 0, last, true);

    assert!(sk.contains("Module docstring that can be elided"), "{sk}");
    assert!(!cp.contains("Module docstring that can be elided"), "{cp}");
    assert!(!cp.contains("Regular Python prose"), "{cp}");
    assert!(!cp.contains("Compute aggregated result"), "{cp}");

    for keep in [
        "#!/usr/bin/env python3",
        "# mypy: ignore-errors",
        "# type: ignore[misc]",
        "# noqa: F401",
        "# pragma: no cover",
        "# pylint: disable=too-many-locals",
        "# pyright: reportGeneralTypeIssues=false",
        "# fmt: off",
        "# isort: skip",
        "import sys  # noqa: F401",
        "TIMEOUT = 30  # inline python trailing note",
        "Cannot elide sole statement in function.",
        "Cannot elide sole statement in class.",
        "f\"\"\"not a docstring {x}\"\"\"",
        "b\"\"\"not a docstring bytes\"\"\"",
    ] {
        assert!(cp.contains(keep), "Python missing {keep} in:\n{cp}");
    }

    assert_valid_elided_partition(&src, 0, last, &sk);
    assert_valid_elided_partition(&src, 0, last, &cp);
    assert!(cp.len() < sk.len());
}

#[test]
fn mode_full_and_symbol_reads_remain_byte_exact() {
    let dir = TempDir::new("exact");
    let rs_body = concat!(
        "// Standalone prose header line one that compact skeletons elide.\n",
        "// Standalone prose header line two that compact skeletons elide.\n",
        "\n",
        "/// Public API doc comment.\n",
        "pub fn target_fn(x: i32) -> i32 {\n",
        "    // Internal prose comment inside function body.\n",
        "    // Second internal prose comment line.\n",
        "    let doubled = x * 2; // inline note\n",
        "    doubled + 1\n",
        "}\n",
        "\n",
        "// Trailing standalone prose comment explaining future plans.\n",
        "pub fn other_fn() -> i32 {\n",
        "    let a = 1;\n",
        "    let b = 2;\n",
        "    let c = 3;\n",
        "    a + b + c\n",
        "}\n",
    );
    std::fs::write(dir.path().join("lib.rs"), rs_body).unwrap();

    let engine = Engine::new(
        Workspace::new(vec![dir.path().to_path_buf()], false, false).unwrap(),
        Config::default(),
    );

    let full_out = read(
        &engine,
        &ReadRequest {
            targets: vec!["lib.rs".into()],
            mode: Mode::Full,
            budget: Some(8000),
            numbers: false,
        },
    );
    let (_, full_content) = full_out.split_once('\n').expect("header line");
    assert_eq!(full_content, rs_body);

    let sym_out = read(
        &engine,
        &ReadRequest {
            targets: vec!["lib.rs#target_fn".into()],
            mode: Mode::Auto,
            budget: Some(8000),
            numbers: false,
        },
    );
    let (_, sym_content) = sym_out.split_once('\n').expect("header line");
    let expected_sym = concat!(
        "/// Public API doc comment.\n",
        "pub fn target_fn(x: i32) -> i32 {\n",
        "    // Internal prose comment inside function body.\n",
        "    // Second internal prose comment line.\n",
        "    let doubled = x * 2; // inline note\n",
        "    doubled + 1\n",
        "}\n",
    );
    assert_eq!(sym_content, expected_sym);

    let mut padded =
        String::from("// Prose license line repeated to push skeleton over tight budget.\n")
            .repeat(40);
    padded.push_str("// SAFETY: invariant preserved across compact degradation.\n");
    padded.push_str("pub const LIMIT: usize = 64; // inline trailing note\n");
    padded.push_str("pub fn work() -> usize {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    a + b + c\n}\n");
    std::fs::write(dir.path().join("heavy.rs"), &padded).unwrap();

    let degraded = read(
        &engine,
        &ReadRequest {
            targets: vec!["heavy.rs".into()],
            mode: Mode::Skeleton,
            budget: Some(300),
            numbers: true,
        },
    );
    assert!(degraded.contains("[skeleton]"), "{degraded}");
    assert!(
        degraded.contains("// SAFETY: invariant preserved across compact degradation."),
        "{degraded}"
    );
    assert!(
        degraded.contains("pub const LIMIT: usize = 64; // inline trailing note"),
        "{degraded}"
    );
    assert!(
        !degraded.contains("Prose license line repeated"),
        "{degraded}"
    );
}

#[test]
fn subrange_clipping_and_measurable_savings_on_realistic_files() {
    let rust_sample = concat!(
        "// Copyright 2026 Example Systems Inc.\n",
        "// Licensed under the Apache License, Version 2.0 (the \"License\");\n",
        "// you may not use this file except in compliance with the License.\n",
        "// You may obtain a copy of the License at\n",
        "//\n",
        "//     http://www.apache.org/licenses/LICENSE-2.0\n",
        "//\n",
        "// Unless required by applicable law or agreed to in writing, software\n",
        "// distributed under the License is distributed on an \"AS IS\" BASIS,\n",
        "// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.\n",
        "\n",
        "// Architecture notes: this service pipelines incoming frames across workers\n",
        "// while preserving per-connection ordering guarantees under backpressure.\n",
        "\n",
        "use std::collections::HashMap;\n",
        "use std::fs::File;\n",
        "use std::io::{self, Read};\n",
        "use std::path::PathBuf;\n",
        "use std::sync::Arc;\n",
        "use std::time::Duration;\n",
        "\n",
        "// Single-line prose note describing the default retry interval constant.\n",
        "pub const DEFAULT_RETRY_MS: u64 = 250; // tuned for LAN\n",
        "\n",
        "// SAFETY: state transitions happen exclusively under the dispatcher lock.\n",
        "/// Dispatcher managing worker queues and health probes.\n",
        "pub struct Dispatcher {\n",
        "    // Prose field explanation about the queue capacity limit.\n",
        "    pub capacity: usize,\n",
        "    // Prose field explanation about the maximum retry budget.\n",
        "    pub max_retries: u32,\n",
        "    // Prose field explanation about shutdown grace timeout.\n",
        "    pub grace_ms: u64,\n",
        "}\n",
        "\n",
        "// Implementation block prose comment explaining lifecycle methods.\n",
        "// All methods below are safe to invoke from async tasks.\n",
        "impl Dispatcher {\n",
        "    // Prose explanation of constructor defaults and validation.\n",
        "    pub fn new(capacity: usize) -> Self {\n",
        "        let max_retries = 3;\n",
        "        let grace_ms = DEFAULT_RETRY_MS * 4;\n",
        "        let cap = capacity.max(1);\n",
        "        Self { capacity: cap, max_retries, grace_ms }\n",
        "    }\n",
        "\n",
        "    // Prose explanation of health check probing strategy.\n",
        "    pub fn is_healthy(&self) -> bool {\n",
        "        let has_cap = self.capacity > 0;\n",
        "        let has_retry = self.max_retries > 0;\n",
        "        let has_grace = self.grace_ms > 0;\n",
        "        has_cap && has_retry && has_grace\n",
        "    }\n",
        "}\n",
    );

    let ts_sample = concat!(
        "/// <reference types=\"node\" />\n",
        "// Copyright 2026 Example Web Corp.\n",
        "// All rights reserved. Redistribution without written consent is prohibited.\n",
        "// This header explains historical migration decisions from the v1 router\n",
        "// to the streaming v2 router introduced during Q3 platform modernization.\n",
        "\n",
        "// Additional prose commentary about middleware ordering constraints.\n",
        "// Keep authentication middleware registered before rate limiting.\n",
        "\n",
        "import { EventEmitter } from \"events\";\n",
        "import { createServer } from \"http\";\n",
        "import { join } from \"path\";\n",
        "import { readFile } from \"fs/promises\";\n",
        "import { URL } from \"url\";\n",
        "\n",
        "// @ts-expect-error legacy global injection\n",
        "// Standalone single-line prose comment explaining timeout constant.\n",
        "export const TIMEOUT_MS = 5000; // milliseconds\n",
        "\n",
        "/**\n",
        " * Router dispatches HTTP requests to registered route handlers.\n",
        " * Supports parameterized paths, middleware chains, and error recovery.\n",
        " */\n",
        "export class Router {\n",
        "  // Prose comment explaining the internal handler lookup map.\n",
        "  private handlers = new Map<string, () => void>();\n",
        "  // Prose comment explaining the fallback handler behavior.\n",
        "  private fallback = () => {};\n",
        "\n",
        "  // Prose comment explaining route registration semantics.\n",
        "  public register(path: string, fn: () => void): void {\n",
        "    const normalized = path.trim();\n",
        "    if (normalized.length === 0) {\n",
        "      return;\n",
        "    }\n",
        "    this.handlers.set(normalized, fn);\n",
        "  }\n",
        "\n",
        "  // Prose comment explaining dispatch resolution order.\n",
        "  public dispatch(path: string): void {\n",
        "    const normalized = path.trim();\n",
        "    const handler = this.handlers.get(normalized);\n",
        "    if (handler) {\n",
        "      handler();\n",
        "    } else {\n",
        "      this.fallback();\n",
        "    }\n",
        "  }\n",
        "}\n",
    );

    let py_sample = concat!(
        "#!/usr/bin/env python3\n",
        "\"\"\"\n",
        "Distributed job scheduler module.\n",
        "Handles priority queues, exponential backoff retries, and worker heartbeats.\n",
        "All public entrypoints are thread-safe and re-entrant across worker pools.\n",
        "\"\"\"\n",
        "\n",
        "# Copyright 2026 Example Data Corp.\n",
        "# Historical note: queue partitioning replaced the single global lock in v3.\n",
        "# See design doc 042 for benchmark measurements and failure mode analysis.\n",
        "\n",
        "# mypy: ignore-errors\n",
        "import heapq\n",
        "import json\n",
        "import logging\n",
        "import threading\n",
        "import time\n",
        "\n",
        "# Standalone prose comment explaining the default polling cadence.\n",
        "POLL_INTERVAL = 0.25  # seconds\n",
        "\n",
        "class Scheduler:\n",
        "    \"\"\"\n",
        "    Coordinates job execution across background threads.\n",
        "    Maintains lease deadlines and automatic retry counters.\n",
        "    \"\"\"\n",
        "\n",
        "    # Prose comment describing initialization state and locking.\n",
        "    def __init__(self, max_workers: int) -> None:\n",
        "        \"\"\"Initialize scheduler state with the given worker concurrency.\"\"\"\n",
        "        self.max_workers = max_workers\n",
        "        self.queue = []\n",
        "        self.lock = threading.Lock()\n",
        "        self.stopped = False\n",
        "\n",
        "    # Prose comment describing job submission and priority ordering.\n",
        "    def submit(self, priority: int, payload: str) -> None:\n",
        "        \"\"\"Push a serialized job onto the heap protected by the lock.\"\"\"\n",
        "        with self.lock:\n",
        "            entry = (priority, time.monotonic(), payload)\n",
        "            heapq.heappush(self.queue, entry)\n",
        "            logging.debug(\"queued %s\", payload)\n",
    );

    for (name, sample) in [
        ("dispatcher.rs", rust_sample),
        ("router.ts", ts_sample),
        ("scheduler.py", py_sample),
    ] {
        let src = make_source(name, sample);
        let o = outline_for(&src);
        let last = src.line_count() - 1;
        let full = full_rendered(&src, 0, last, true);
        let sk = skeleton(&src, &o, 0, last, true);
        let cp = compact_skeleton(&src, &o, 0, last, true);

        assert_valid_elided_partition(&src, 0, last, &sk);
        assert_valid_elided_partition(&src, 0, last, &cp);

        let full_tok = tokens::estimate(full.as_bytes());
        let sk_tok = tokens::estimate(sk.as_bytes());
        let cp_tok = tokens::estimate(cp.as_bytes());

        assert!(
            cp.len() < sk.len() && sk.len() < full.len(),
            "{name}: expected compact < skeleton < full bytes, got {} / {} / {}",
            cp.len(),
            sk.len(),
            full.len()
        );
        assert!(
            cp_tok < sk_tok && sk_tok < full_tok,
            "{name}: expected compact < skeleton < full tokens, got {cp_tok:.1} / {sk_tok:.1} / {full_tok:.1}"
        );
        assert!(
            cp.len() * 100 <= sk.len() * 75,
            "{name}: expected >=25% byte reduction from skeleton to compact, got {} -> {} ({:.1}%)",
            sk.len(),
            cp.len(),
            (1.0 - cp.len() as f64 / sk.len() as f64) * 100.0
        );

        let mid_a = 3;
        let mid_b = last.saturating_sub(3);
        let sub_cp = compact_skeleton(&src, &o, mid_a, mid_b, true);
        assert_valid_elided_partition(&src, mid_a, mid_b, &sub_cp);
        assert!(sub_cp.len() <= full_rendered(&src, mid_a, mid_b, true).len());
    }
}

#[test]
fn all_fixtures_obey_monotonic_size_and_partition_invariants() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext != "outline" && ext != "json")
                || p.file_name().is_some_and(|n| n == "package.json")
        })
        .collect();
    entries.sort();
    assert!(entries.len() >= 20, "fixtures missing");

    for path in entries {
        let src = Source::load(&path).unwrap();
        let o = outline_for(&src);
        let last = src.line_count().saturating_sub(1);
        for numbers in [true, false] {
            let full = full_rendered(&src, 0, last, numbers);
            let sk = skeleton(&src, &o, 0, last, numbers);
            let cp = compact_skeleton(&src, &o, 0, last, numbers);
            assert!(
                sk.len() <= full.len(),
                "{} (numbers={numbers}): skeleton {} > full {}",
                path.display(),
                sk.len(),
                full.len()
            );
            assert!(
                cp.len() <= sk.len(),
                "{} (numbers={numbers}): compact {} > skeleton {}",
                path.display(),
                cp.len(),
                sk.len()
            );
            if src.lang.is_none_or(|l| l.is_structured_data()) {
                assert_eq!(
                    cp,
                    sk,
                    "{} (numbers={numbers}): non-code compact differed from skeleton",
                    path.display()
                );
            }
            if numbers {
                assert_valid_elided_partition(&src, 0, last, &sk);
                assert_valid_elided_partition(&src, 0, last, &cp);
            }
        }
    }
}

#[test]
fn banners_are_elided_and_multiline_docblocks_keep_summary_line() {
    let ts_text = concat!(
        "/// <reference types=\"node\" />\n",
        "///////////////////////////////////////\n",
        "//////////      ZodType      //////////\n",
        "///////////////////////////////////////\n",
        "/**\n",
        " * Validates string values.\n",
        " *\n",
        " * Extra multi-line JSDoc details line one.\n",
        " * Extra multi-line JSDoc details line two.\n",
        " */\n",
        "export class ZodString {\n",
        "  parse(v: unknown): string {\n",
        "    return String(v);\n",
        "  }\n",
        "}\n",
    );
    let ts_src = make_source("types.ts", ts_text);
    let ts_o = outline_for(&ts_src);
    let ts_last = ts_src.line_count() - 1;
    let ts_cp = compact_skeleton(&ts_src, &ts_o, 0, ts_last, true);
    assert!(
        ts_cp.contains("/// <reference types=\"node\" />"),
        "TS triple-slash directive must stay:\n{ts_cp}"
    );
    assert!(
        !ts_cp.contains("ZodType") && !ts_cp.contains("////////"),
        "TS slash banners must be elided:\n{ts_cp}"
    );
    assert!(
        ts_cp.contains("Validates string values."),
        "JSDoc summary line must stay:\n{ts_cp}"
    );
    assert!(
        !ts_cp.contains("Extra multi-line JSDoc details"),
        "JSDoc continuation lines must be elided:\n{ts_cp}"
    );
    assert_valid_elided_partition(&ts_src, 0, ts_last, &ts_cp);

    let rs_text = concat!(
        "//! Module summary line.\n",
        "//!\n",
        "//! Extended module paragraph one.\n",
        "//! Extended module paragraph two.\n",
        "\n",
        "///////////////////////////////////////\n",
        "//// Section banner that is prose  ////\n",
        "///////////////////////////////////////\n",
        "\n",
        "/// Outer function summary line.\n",
        "///\n",
        "/// Long usage explanation line one.\n",
        "/// Long usage explanation line two.\n",
        "// SAFETY: caller guarantees valid pointer.\n",
        "pub fn compute(x: usize) -> usize {\n",
        "    let y = x + 1;\n",
        "    let z = y * 2;\n",
        "    z\n",
        "}\n",
        "\n",
        "/**\n",
        " * Block doc summary line.\n",
        " *\n",
        " * Block doc extra line one.\n",
        " * Block doc extra line two.\n",
        " */\n",
        "pub fn helper() -> usize {\n",
        "    1\n",
        "}\n",
    );
    let rs_src = make_source("lib.rs", rs_text);
    let rs_o = outline_for(&rs_src);
    let rs_last = rs_src.line_count() - 1;
    let rs_cp = compact_skeleton(&rs_src, &rs_o, 0, rs_last, true);
    for keep in [
        "//! Module summary line.",
        "/// Outer function summary line.",
        "// SAFETY: caller guarantees valid pointer.",
        "Block doc summary line.",
    ] {
        assert!(rs_cp.contains(keep), "Rust missing {keep} in:\n{rs_cp}");
    }
    for drop in [
        "Extended module paragraph",
        "Section banner that is prose",
        "Long usage explanation",
        "Block doc extra line",
    ] {
        assert!(
            !rs_cp.contains(drop),
            "Rust should elide {drop} in:\n{rs_cp}"
        );
    }
    assert_valid_elided_partition(&rs_src, 0, rs_last, &rs_cp);

    let edge_rs = concat!(
        "/*!*Inner* block summary.\r\n",
        " * Extra inner detail line one.\r\n",
        " * Extra inner detail line two.\r\n",
        " */\r\n",
        "/*** Star banner prose line one.\r\n",
        " *** Star banner prose line two. ***/\r\n",
        "///\r\n",
        "/// Leading empty slash summary.\r\n",
        "/// Continuation line one.\r\n",
        "/// Continuation line two.\r\n",
        "pub fn crlf_edge() -> usize {\r\n",
        "    1\r\n",
        "}\r\n",
    );
    let edge_src = make_source("edge.rs", edge_rs);
    let edge_o = outline_for(&edge_src);
    let edge_last = edge_src.line_count() - 1;
    let edge_cp = compact_skeleton(&edge_src, &edge_o, 0, edge_last, true);
    assert!(edge_cp.contains("*Inner* block summary."), "{edge_cp}");
    assert!(
        edge_cp.contains("Leading empty slash summary."),
        "{edge_cp}"
    );
    assert!(!edge_cp.contains("Extra inner detail"), "{edge_cp}");
    assert!(!edge_cp.contains("Star banner prose"), "{edge_cp}");
    assert!(!edge_cp.contains("Continuation line"), "{edge_cp}");
    assert_valid_elided_partition(&edge_src, 0, edge_last, &edge_cp);
}

#[test]
fn go_godoc_python_hash_and_ts_slash_symbol_headers_keep_summary_line() {
    let go_text = concat!(
        "// Floating file prose comment line one describing history.\n",
        "// Floating file prose comment line two describing history.\n",
        "\n",
        "package demo\n",
        "\n",
        "// ServeHTTP dispatches incoming requests to matching handlers.\n",
        "// Additional godoc continuation detail line one explaining retries.\n",
        "// Additional godoc continuation detail line two explaining timeouts.\n",
        "func ServeHTTP(code int) int {\n",
        "\t// Internal body comment line one explaining local branch.\n",
        "\t// Internal body comment line two explaining fallback value.\n",
        "\tx := code + 1\n",
        "\treturn x\n",
        "}\n",
    );
    let go_src = make_source("serve.go", go_text);
    let go_o = outline_for(&go_src);
    let go_last = go_src.line_count() - 1;
    let go_cp = compact_skeleton(&go_src, &go_o, 0, go_last, true);
    assert!(
        go_cp.contains("// ServeHTTP dispatches incoming requests to matching handlers."),
        "{go_cp}"
    );
    assert!(!go_cp.contains("Additional godoc continuation"), "{go_cp}");
    assert!(!go_cp.contains("Floating file prose"), "{go_cp}");
    assert!(!go_cp.contains("Internal body comment"), "{go_cp}");
    assert_valid_elided_partition(&go_src, 0, go_last, &go_cp);

    let py_text = concat!(
        "# Floating Python prose line one describing module history.\n",
        "# Floating Python prose line two describing module history.\n",
        "\n",
        "# Compute weighted score for incoming items.\n",
        "# Continuation header detail line one explaining edge cases.\n",
        "# Continuation header detail line two explaining scaling.\n",
        "def score(items):\n",
        "    # Body comment explaining loop invariant.\n",
        "    # Second body comment line explaining accumulation.\n",
        "    total = 0\n",
        "    for item in items:\n",
        "        total += item\n",
        "    return total\n",
        "\n",
        "# Format decorated output string for display.\n",
        "# Extra decorated header continuation detail line one.\n",
        "@staticmethod\n",
        "def render(val):\n",
        "    # Body comment inside decorated function.\n",
        "    return str(val)\n",
    );
    let py_src = make_source("score.py", py_text);
    let py_o = outline_for(&py_src);
    let py_last = py_src.line_count() - 1;
    let py_cp = compact_skeleton(&py_src, &py_o, 0, py_last, true);
    assert!(
        py_cp.contains("# Compute weighted score for incoming items."),
        "{py_cp}"
    );
    assert!(!py_cp.contains("Continuation header detail"), "{py_cp}");
    assert!(
        py_cp.contains("# Format decorated output string for display."),
        "{py_cp}"
    );
    assert!(
        !py_cp.contains("Extra decorated header continuation"),
        "{py_cp}"
    );
    assert!(!py_cp.contains("Floating Python prose"), "{py_cp}");
    assert!(!py_cp.contains("Body comment"), "{py_cp}");
    assert_valid_elided_partition(&py_src, 0, py_last, &py_cp);

    let ts_text = concat!(
        "// Floating TS prose line one explaining old design.\n",
        "// Floating TS prose line two explaining old design.\n",
        "\n",
        "// Parse webhook payload and verify HMAC signature.\n",
        "// Continuation TS header line one explaining clock skew.\n",
        "// Continuation TS header line two explaining replay window.\n",
        "export function parseWebhook(raw: string): string {\n",
        "  // Body comment inside parseWebhook.\n",
        "  const trimmed = raw.trim();\n",
        "  return trimmed;\n",
        "}\n",
    );
    let ts_src = make_source("webhook.ts", ts_text);
    let ts_o = outline_for(&ts_src);
    let ts_last = ts_src.line_count() - 1;
    let ts_cp = compact_skeleton(&ts_src, &ts_o, 0, ts_last, true);
    assert!(
        ts_cp.contains("// Parse webhook payload and verify HMAC signature."),
        "{ts_cp}"
    );
    assert!(!ts_cp.contains("Continuation TS header"), "{ts_cp}");
    assert!(!ts_cp.contains("Floating TS prose"), "{ts_cp}");
    assert!(!ts_cp.contains("Body comment inside"), "{ts_cp}");
    assert_valid_elided_partition(&ts_src, 0, ts_last, &ts_cp);

    let rs_text = concat!(
        "// Compute checksum across frame bytes.\n",
        "// Continuation Rust header detail line one.\n",
        "// Continuation Rust header detail line two.\n",
        "#[inline]\n",
        "pub fn checksum(buf: &[u8]) -> u32 {\n",
        "    let mut acc = 0u32;\n",
        "    for &b in buf {\n",
        "        acc = acc.wrapping_add(b as u32);\n",
        "    }\n",
        "    acc\n",
        "}\n",
    );
    let rs_src = make_source("checksum.rs", rs_text);
    let rs_o = outline_for(&rs_src);
    let rs_last = rs_src.line_count() - 1;
    let rs_cp = compact_skeleton(&rs_src, &rs_o, 0, rs_last, true);
    assert!(
        rs_cp.contains("// Compute checksum across frame bytes."),
        "{rs_cp}"
    );
    assert!(!rs_cp.contains("Continuation Rust header"), "{rs_cp}");
    assert_valid_elided_partition(&rs_src, 0, rs_last, &rs_cp);
}
