//! Bounded discovery and residency (docs/specs/02-bounded-discovery.md).

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Fx {
    dir: PathBuf,
}

impl Fx {
    /// A repository with two tracked sources and `untracked` loose files.
    fn new(name: &str, untracked: usize) -> Fx {
        let dir =
            std::env::temp_dir().join(format!("speedread-bounds-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo/.git")).unwrap();
        std::fs::create_dir_all(dir.join("repo/src")).unwrap();
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::fs::write(
            dir.join("repo/src/core.rs"),
            "pub fn tracked_fn() -> u32 {\n    41\n}\n\npub fn tracked_caller() -> u32 {\n    tracked_fn() + 1\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("repo/src/more.rs"),
            "pub fn more() -> u32 {\n    crate::core::tracked_fn()\n}\n",
        )
        .unwrap();
        let fx = Fx { dir };
        fx.grow(0, untracked);
        fx
    }

    /// Add loose files `from..to` (100 per directory), as a build or a
    /// generator would leave behind.
    fn grow(&self, from: usize, to: usize) {
        for i in from..to {
            let d = self.dir.join(format!("repo/scratch/d{:04}", i / 100));
            if i % 100 == 0 || i == from {
                std::fs::create_dir_all(&d).unwrap();
            }
            std::fs::write(
                d.join(format!("f{i:06}.txt")),
                format!("scratch line {i}\n"),
            )
            .unwrap();
        }
    }

    fn p(&self, rel: &str) -> String {
        self.dir.join(rel).to_str().unwrap().to_string()
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_speedread"));
        c.current_dir(self.dir.join("elsewhere"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("SPEEDREAD_MAX_WALK")
            .env_remove("SPEEDREAD_DEADLINE_MS")
            .env_remove("SPEEDREAD_CACHE_MB")
            .env("HOME", self.dir.join("home"))
            .env("SPEEDREAD_STATS", "1")
            .args(["--root", &self.p("repo")]);
        c
    }

    /// (stdout, stderr)
    fn run(&self, args: &[&str]) -> (String, String) {
        let out = self.cmd().args(args).output().expect("run speedread");
        assert!(
            out.status.success(),
            "speedread {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stat(stderr: &str, key: &str) -> u64 {
    let line = stderr
        .lines()
        .find(|l| l.starts_with("speedread-stats"))
        .unwrap_or_else(|| panic!("no stats line in {stderr:?}"));
    line.split_whitespace()
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no {key}= in {line:?}"))
}

#[test]
fn explicit_reads_never_walk_however_large_the_untracked_tree() {
    let fx = Fx::new("growth", 0);
    let abs = fx.p("repo/src/core.rs");
    let targets = [
        "src/core.rs",
        "src/core.rs:2",
        "src/core.rs:5-7",
        "src/core.rs#tracked_caller",
        abs.as_str(),
    ];
    let mut reference: Vec<String> = Vec::new();
    let mut grown = 0;
    for size in [0usize, 3_000, 20_000] {
        fx.grow(grown, size);
        grown = size;
        for (i, t) in targets.iter().enumerate() {
            let (out, err) = fx.run(&["read", t]);
            assert_eq!(stat(&err, "walks"), 0, "{t} walked at {size} files");
            assert_eq!(
                stat(&err, "entries"),
                0,
                "{t} listed entries at {size} files"
            );
            assert!(out.contains("tracked_"), "{out}");
            if size == 0 {
                reference.push(out);
            } else {
                assert_eq!(out, reference[i], "{t} changed at {size} files");
            }
        }
    }
}

#[test]
fn a_walk_that_hits_the_entry_limit_says_so() {
    let fx = Fx::new("entries", 3_000);
    // Unlimited enough: the plain negative answer, complete.
    let (out, err) = fx.run(&["search", "zzz_absent"]);
    assert!(out.contains("No matches for"), "{out}");
    assert!(!out.contains("incomplete"), "{out}");
    assert_eq!(stat(&err, "stopped"), 0);
    // Limited: never a plain "No matches", always the reason.
    let (out, err) = fx.run(&["--max-walk", "100", "search", "zzz_absent"]);
    assert!(out.contains("incomplete:"), "{out}");
    assert!(!out.contains("No matches for"), "{out}");
    assert!(out.contains("100"), "{out}");
    assert!(stat(&err, "entries") <= 100, "{err}");
    assert_eq!(stat(&err, "stopped"), 1);
    // A hit found before the limit still carries the warning.
    let (out, _) = fx.run(&["--max-walk", "100", "search", "scratch line"]);
    assert!(out.contains("==> ") && out.contains("incomplete:"), "{out}");
    // The environment variable is equivalent.
    let out = fx
        .cmd()
        .env("SPEEDREAD_MAX_WALK", "100")
        .args(["search", "zzz_absent"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("incomplete:"));
    // An explicit path under the limit is complete even with the limit set.
    let (out, _) = fx.run(&["--max-walk", "100", "search", "zzz_absent", "src"]);
    assert!(
        out.contains("No matches for") && !out.contains("incomplete"),
        "{out}"
    );
}

#[test]
fn every_tool_reports_incomplete_discovery() {
    let fx = Fx::new("tools", 3_000);
    let limited = |args: &[&str]| {
        let mut v = vec!["--max-walk", "50"];
        v.extend(args);
        fx.run(&v).0
    };
    // #Symbol: "not found" is only honest when the walk finished.
    let (out, _) = fx.run(&["read", "#zzz_absent_symbol"]);
    assert!(
        out.contains("no definition found in") && !out.contains("incomplete"),
        "{out}"
    );
    let out = limited(&["read", "#zzz_absent_symbol"]);
    assert!(out.contains("incomplete"), "{out}");
    assert!(!out.contains("no definition found in"), "{out}");
    // trace: a bare name, and callers of an explicit target.
    let out = limited(&["trace", "#zzz_absent_symbol"]);
    assert!(out.contains("incomplete"), "{out}");
    let out = limited(&["trace", "src/core.rs#tracked_fn"]);
    assert!(out.contains("incomplete:"), "{out}");
    let (out, _) = fx.run(&["trace", "src/core.rs#tracked_fn"]);
    assert!(
        out.contains("tracked_caller") && !out.contains("incomplete"),
        "{out}"
    );
    // map
    let out = limited(&["map"]);
    assert!(out.contains("incomplete:"), "{out}");
    let (out, _) = fx.run(&["map"]);
    assert!(!out.contains("incomplete"), "{out}");
    // Glob reads and JSON Lines (the note goes to stderr, records stay clean).
    let out = limited(&["read", "scratch/**/*.txt"]);
    assert!(out.contains("incomplete:"), "{out}");
    let res = fx
        .cmd()
        .args(["--max-walk", "50", "map", "--json"])
        .output()
        .unwrap();
    let (out, err) = (
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr),
    );
    assert!(err.contains("incomplete:"), "{err}");
    assert!(out.lines().all(|l| l.starts_with('{')), "{out}");
}

#[test]
fn the_deadline_bounds_a_request() {
    let fx = Fx::new("deadline", 20_000);
    let (out, err) = fx.run(&["--deadline-ms", "1", "search", "zzz_absent"]);
    assert!(out.contains("incomplete:") && out.contains("ms"), "{out}");
    assert!(!out.contains("No matches for"), "{out}");
    assert!(stat(&err, "entries") < 20_000, "{err}");
    // 0 turns the limit off.
    let (out, _) = fx.run(&[
        "--deadline-ms",
        "0",
        "--max-walk",
        "0",
        "search",
        "zzz_absent",
    ]);
    assert!(
        out.contains("No matches for") && !out.contains("incomplete"),
        "{out}"
    );
}

#[test]
fn the_definition_candidate_cap_is_no_longer_silent() {
    let fx = Fx::new("cands", 0);
    for i in 0..5_200 {
        let d = fx.dir.join(format!("repo/gen/d{:03}", i / 100));
        if i % 100 == 0 {
            std::fs::create_dir_all(&d).unwrap();
        }
        // Mentions the name without defining it.
        std::fs::write(d.join(format!("m{i:05}.rs")), "// popular_name\n").unwrap();
    }
    // Mentions are searched, not parsed: this many is a complete answer.
    let (out, _) = fx.run(&["read", "#popular_name"]);
    assert!(!out.contains("incomplete"), "{out}");
    // More definition-looking files than are parsed is not.
    for i in 0..5_200 {
        let d = fx.dir.join(format!("repo/gen/d{:03}", i / 100));
        std::fs::write(
            d.join(format!("m{i:05}.rs")),
            format!("fn popular_name() -> u32 {{\n    {i}\n}}\n"),
        )
        .unwrap();
    }
    let (out, _) = fx.run(&["read", "#popular_name"]);
    assert!(out.contains("incomplete"), "{out}");
    assert!(out.contains("5,000 parsed"), "{out}");
}

#[test]
fn a_trace_that_ran_out_of_time_does_not_claim_there_are_no_callers() {
    use speedread::engine::{Config, Engine};
    use speedread::trace::{Direction, TraceRequest, trace};
    use speedread::workspace::Workspace;
    use std::time::Duration;

    let fx = Fx::new("trace-deadline", 0);
    let target_path = fx.dir.join("repo/src/target.rs");
    std::fs::write(&target_path, "pub fn big_target() -> u32 {\n    7\n}\n").unwrap();
    std::fs::write(
        fx.dir.join("repo/src/user.rs"),
        "pub fn user() -> u32 {\n    crate::target::big_target()\n}\n",
    )
    .unwrap();

    let ws = Workspace::new(vec![fx.dir.join("repo")], false, false).unwrap();
    let mut engine = Engine::new(ws, Config::default());
    let target_src = engine.load_text(&target_path).unwrap();
    assert!(engine.outline(&target_src).is_some());

    let req = TraceRequest {
        target: "src/target.rs#big_target".into(),
        direction: Direction::Callers,
        depth: 1,
        budget: None,
    };
    engine.cfg.deadline = Some(Duration::from_millis(1));
    let expired = engine.scoped(None).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let out = trace(&expired, &req);
    assert!(out.contains("incomplete: stopped after 1 ms"), "{out}");
    assert!(!out.contains("it may be unused"), "{out}");
    assert!(out.contains("before the trace stopped"), "{out}");

    engine.cfg.deadline = None;
    let complete = engine.scoped(None).unwrap();
    let out = trace(&complete, &req);
    assert!(out.contains("user") && !out.contains("incomplete"), "{out}");
}

#[test]
fn in_parse_deadline_and_cancellation_abort_cleanly() {
    use speedread::engine::{Config, Engine};
    use speedread::source::Source;
    use speedread::walk::Stop;
    use speedread::workspace::Workspace;
    use std::time::Duration;

    let fx = Fx::new("parse-deadline", 0);
    let mut big = String::from("pub fn big_target() -> u32 {\n    7\n}\n");
    for i in 0..20_000 {
        big.push_str(&format!("pub fn filler_{i}() -> u32 {{\n    {i}\n}}\n"));
    }
    let big_path = fx.dir.join("repo/src/big.rs");
    std::fs::write(&big_path, &big).unwrap();

    let (out, _) = fx.run(&["--deadline-ms", "1", "read", "src/big.rs#big_target"]);
    assert!(out.contains("incomplete: stopped after 1 ms"), "{out}");

    let ws = Workspace::new(vec![fx.dir.join("repo")], false, false).unwrap();
    let src = Source::load(&big_path).unwrap();

    let cfg = Config {
        deadline: Some(Duration::from_micros(200)),
        ..Config::default()
    };
    let e_deadline = Engine::new(ws.clone(), cfg);
    assert!(e_deadline.outline(&src).is_none());
    assert_eq!(e_deadline.limits.stopped(), Some(Stop::Deadline));
    let mut note = String::new();
    e_deadline.note_incomplete(&mut note);
    assert!(note.contains("incomplete:"), "{note}");

    let e_cancel = Engine::new(ws, Config::default());
    e_cancel.limits.cancel();
    assert!(e_cancel.outline(&src).is_none());
    assert_eq!(e_cancel.limits.stopped(), Some(Stop::Cancelled));
    let mut note = String::new();
    e_cancel.note_incomplete(&mut note);
    assert!(note.contains("incomplete:"), "{note}");
}

#[test]
fn a_trace_reads_the_tree_once_per_level() {
    let fx = Fx::new("trace-walks", 300);
    std::fs::write(
        fx.dir.join("repo/src/outer.rs"),
        "pub fn outer() -> u32 {\n    crate::core::tracked_caller()\n}\n",
    )
    .unwrap();
    // The definition, its namesakes and its call sites: one walk, not three.
    let (out, err) = fx.run(&["trace", "tracked_fn"]);
    assert!(out.contains("tracked_caller"), "{out}");
    assert_eq!(stat(&err, "walks"), 1, "{err}");
    let (out, err) = fx.run(&["trace", "tracked_fn", "--depth", "2"]);
    assert!(out.contains("outer"), "{out}");
    assert_eq!(stat(&err, "walks"), 2, "{err}");
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Client {
    fn spawn(fx: &Fx, args: &[&str]) -> Client {
        let mut child = fx
            .cmd()
            .args(args)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn speedread");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut c = Client {
            child,
            stdin,
            stdout,
            next: 0,
        };
        c.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}),
        );
        c.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        c
    }

    fn send(&mut self, v: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn wait(&mut self, id: u64) -> Value {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == json!(id) && v.get("method").is_none() {
                return v;
            }
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.wait(id)
    }

    fn call(&mut self, tool: &str, args: Value) -> String {
        let r = self.rpc("tools/call", json!({"name": tool, "arguments": args}));
        assert!(r.get("error").is_none(), "tool error: {r}");
        r["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect()
    }

    /// Close stdin, wait for exit and return stderr.
    fn finish(mut self) -> String {
        drop(self.stdin.take());
        let mut err = String::new();
        let _ = self.child.wait();
        if let Some(mut e) = self.child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        err
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[test]
fn cache_size_changes_residency_not_answers() {
    let fx = Fx::new("cache", 200);
    // Sources well beyond a 1 MiB cache.
    for i in 0..8 {
        let mut s = String::new();
        for j in 0..6_000 {
            s.push_str(&format!("pub fn big_{i}_{j}() -> u32 {{\n    {j}\n}}\n\n"));
        }
        std::fs::write(fx.dir.join(format!("repo/src/big{i}.rs")), s).unwrap();
    }
    let session = |args: &[&str]| -> Vec<String> {
        let mut c = Client::spawn(&fx, args);
        let mut outs = Vec::new();
        for round in 0..2 {
            for i in 0..8 {
                outs.push(c.call(
                    "read",
                    json!({"targets": [format!("src/big{i}.rs#big_{i}_{}", 17 + round)]}),
                ));
            }
            outs.push(c.call("search", json!({"pattern": "fn big_3_59\\d\\d\\("})));
            outs.push(c.call("trace", json!({"target": "src/core.rs#tracked_fn"})));
            outs.push(c.call("read", json!({"targets": ["#big_7_5999"]})));
            outs.push(c.call("map", json!({"path": "src", "symbols": true})));
        }
        outs
    };
    let default = session(&[]);
    let small = session(&["--cache-mb", "1"]);
    assert_eq!(default.len(), small.len());
    for (a, b) in default.iter().zip(&small) {
        assert_eq!(a, b);
    }
    assert!(default.iter().all(|o| !o.contains("incomplete")));
}

#[test]
fn mcp_limits_are_per_request() {
    let fx = Fx::new("perreq", 200);
    let mut c = Client::spawn(&fx, &["--deadline-ms", "400"]);
    let a = c.call("search", json!({"pattern": "tracked_caller"}));
    assert!(
        a.contains("==> src/core.rs") && !a.contains("incomplete"),
        "{a}"
    );
    // The server has now lived longer than one deadline.
    std::thread::sleep(std::time::Duration::from_millis(700));
    let b = c.call("search", json!({"pattern": "tracked_caller"}));
    assert_eq!(a, b);
    // The entry limit applies to each walk, so a trace (several walks) of a
    // tree under the limit stays complete.
    let mut c = Client::spawn(&fx, &["--max-walk", "250"]);
    let t = c.call(
        "trace",
        json!({"target": "src/core.rs#tracked_fn", "depth": 2}),
    );
    assert!(
        t.contains("tracked_caller") && !t.contains("incomplete"),
        "{t}"
    );
}

#[test]
fn mcp_cancellation_stops_the_walk() {
    let fx = Fx::new("cancel", 30_000);
    let mut c = Client::spawn(&fx, &[]);
    let id = c.request(
        "tools/call",
        json!({"name": "search", "arguments": {"pattern": "zzz_absent"}}),
    );
    c.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                  "params": {"requestId": id, "reason": "test"}}),
    );
    // The server stays healthy and answers the next request in full.
    let out = c.call(
        "search",
        json!({"pattern": "tracked_caller", "paths": ["src"]}),
    );
    assert!(
        out.contains("==> src/core.rs") && !out.contains("incomplete"),
        "{out}"
    );
    let err = c.finish();
    assert_eq!(stat(&err, "cancelled"), 1, "{err}");
    assert!(stat(&err, "entries") < 30_000, "{err}");
}

/// Files a text search can hurt itself on: one line of 3 MiB, one of 6 MiB
/// (more than a search buffers), and many matching lines of 256 KiB.
fn long_lines(fx: &Fx) {
    let mut wide = vec![b'a'; 3 << 20];
    wide[2 << 20..(2 << 20) + 10].copy_from_slice(b" needle_w ");
    wide.push(b'\n');
    std::fs::write(fx.dir.join("repo/src/wide.min.js"), wide).unwrap();

    let mut huge = b"var needle_early = 1;\n".to_vec();
    huge.extend(std::iter::repeat_n(b'b', 6 << 20));
    huge.extend_from_slice(b"\nvar needle_late = 2;\n");
    std::fs::write(fx.dir.join("repo/src/huge.min.js"), huge).unwrap();

    let mut many = Vec::new();
    for i in 0..300 {
        many.extend_from_slice(format!("{{\"k\":\"needle_many\",\"i\":{i},\"v\":\"").as_bytes());
        many.extend(std::iter::repeat_n(b'x', 256 << 10));
        many.extend_from_slice(b"\"}\n");
    }
    std::fs::write(fx.dir.join("repo/src/many.jsonl"), many).unwrap();
}

const LONG_NOTE: &str = "not fully searched: 1 file has a line longer than 4 MiB and was read only up to it: src/huge.min.js\n";

#[test]
fn a_line_too_long_to_search_is_reported_not_skipped_silently() {
    let fx = Fx::new("longlines", 0);
    long_lines(&fx);

    // A long line within the limit: found, shown as a window on the match.
    let (out, _) = fx.run(&["search", "needle_w"]);
    assert!(
        out.starts_with("1 match in 1 file for /needle_w/\n"),
        "{out}"
    );
    let hit = out.lines().find(|l| l.starts_with("1\t")).expect("a hit");
    assert_eq!(
        hit,
        format!("1\t…{} needle_w {}…", "a".repeat(99), "a".repeat(191)),
        "{out}"
    );
    // The other file in scope has a line over the limit, and the answer
    // says so; a search that does not reach that file has nothing to add.
    assert!(out.ends_with(LONG_NOTE), "{out}");
    let (out, _) = fx.run(&["search", "needle_w", &fx.p("repo/src/wide.min.js")]);
    assert!(
        out.starts_with("1 match in 1 file for /needle_w/\n"),
        "{out}"
    );
    assert!(!out.contains("not fully searched"), "{out}");

    // What precedes a line over the limit is found; the answer says the
    // file was not read to its end.
    let (out, _) = fx.run(&["search", "needle_early"]);
    assert!(
        out.starts_with("1 match in 1 file for /needle_early/\n"),
        "{out}"
    );
    assert!(out.contains("1\tvar needle_early = 1;\n"), "{out}");
    assert!(out.ends_with(LONG_NOTE), "{out}");

    // What follows it is not reached, and absence is not claimed outright.
    let (out, _) = fx.run(&["search", "needle_late"]);
    assert!(out.starts_with("No matches for /needle_late/"), "{out}");
    assert!(out.ends_with(LONG_NOTE), "{out}");

    // Hits on long lines keep what output needs, in text and JSON.
    let (out, _) = fx.run(&["search", "needle_many", "--output", "files"]);
    assert!(
        out.starts_with("300 matches in 1 file for /needle_many/\n"),
        "{out}"
    );
    let (out, err) = fx.run(&["search", "needle_many", "--json"]);
    // Machine-readable output carries the note on stderr.
    assert!(err.contains(LONG_NOTE), "{err}");
    assert!(!out.contains("not fully searched"), "{out}");
    let first: Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
    assert_eq!(first["clipped"], json!(true), "{first}");
    let text = first["text"].as_str().unwrap();
    assert_eq!(text.len(), 1000);
    assert!(
        text.starts_with("{\"k\":\"needle_many\",\"i\":0,\"v\":\"xxx"),
        "{text}"
    );
}

/// Symbol lookups pick files by a text search first. A source file with a
/// line too long for that search is still parsed, so a definition after
/// the line is found.
#[test]
fn a_definition_after_a_very_long_line_is_still_found() {
    let fx = Fx::new("longdef", 0);
    let mut generated = b"pub fn before_long() -> u32 {\n    1\n}\n// ".to_vec();
    generated.extend(std::iter::repeat_n(b'c', 5 << 20));
    generated.extend_from_slice(b"\npub fn after_long() -> u32 {\n    before_long()\n}\n");
    std::fs::write(fx.dir.join("repo/src/generated.rs"), generated).unwrap();
    std::fs::write(
        fx.dir.join("repo/src/user.rs"),
        "pub fn user() -> u32 {\n    crate::generated::after_long()\n}\n",
    )
    .unwrap();

    let (out, _) = fx.run(&["read", "#after_long"]);
    assert!(out.contains("src/generated.rs:"), "{out}");
    assert!(out.contains("pub fn after_long() -> u32 {"), "{out}");

    let (out, _) = fx.run(&["trace", "after_long"]);
    assert!(
        out.starts_with("==> callers of after_long (src/generated.rs:"),
        "{out}"
    );
    assert!(out.contains("crate::generated::after_long()"), "{out}");
}

fn run_with_walker(fx: &Fx, portable: bool, args: &[&str]) -> String {
    let mut cmd = fx.cmd();
    if portable {
        cmd.env("SPEEDREAD_WALKER", "portable");
    } else {
        cmd.env_remove("SPEEDREAD_WALKER");
    }
    let out = cmd.args(args).output().expect("run speedread");
    assert!(
        out.status.success(),
        "speedread (portable={portable}) {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn parse_map_json(stdout: &str) -> Vec<(String, bool)> {
    let mut rows: Vec<(String, bool)> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: Value = serde_json::from_str(l).expect("valid map json line");
            let path = v["path"].as_str().expect("path string").to_string();
            let is_symlink = v.get("symlink").is_some();
            (path, is_symlink)
        })
        .collect();
    rows.sort();
    rows
}

fn parse_search_files_json(stdout: &str) -> Vec<(String, u64)> {
    let mut rows: Vec<(String, u64)> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: Value = serde_json::from_str(l).expect("valid search json line");
            let path = v["path"].as_str().expect("path string").to_string();
            let matches = v["matches"].as_u64().expect("matches count");
            (path, matches)
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn walker_native_and_portable_match_on_seeded_tree() {
    let fx = Fx::new("walk-diff", 0);
    let repo = fx.dir.join("repo");

    std::fs::write(
        repo.join(".gitignore"),
        "*.log\n!important.log\nbuild/\nignored_dir/\n",
    )
    .unwrap();

    let files = [
        ("important.log", "walker_diff_token negated root log\n"),
        ("drop.log", "walker_diff_token ignored root log\n"),
        ("build/artifact.txt", "walker_diff_token ignored build\n"),
        (
            "ignored_dir/skipped.rs",
            "fn skipped() { /* walker_diff_token */ }\n",
        ),
        (".hidden_root", "walker_diff_token hidden root\n"),
        (
            "crates/core/src/alpha.rs",
            "pub fn alpha() -> &'static str { \"walker_diff_token\" }\n",
        ),
        (
            "crates/core/src/beta.rs",
            "pub fn beta() -> &'static str { \"walker_diff_token\" }\n",
        ),
        (
            "crates/core/deep/nested/gamma.rs",
            "pub fn gamma() -> &'static str { \"walker_diff_token\" }\n",
        ),
        ("crates/net/.gitignore", "*.tmp\n!keep.tmp\n"),
        (
            "crates/net/src/delta.rs",
            "pub fn delta() -> &'static str { \"walker_diff_token\" }\n",
        ),
        (
            "crates/net/keep.tmp",
            "walker_diff_token negated nested tmp\n",
        ),
        (
            "crates/net/discard.tmp",
            "walker_diff_token ignored nested tmp\n",
        ),
        (
            "crates/net/.hidden_nested",
            "walker_diff_token hidden nested\n",
        ),
        (
            "services/api/handler.ts",
            "export const tag = 'walker_diff_token';\n",
        ),
        ("services/worker/job.py", "TAG = 'walker_diff_token'\n"),
        ("docs/guide.md", "# Guide\nwalker_diff_token\n"),
    ];
    for (rel, body) in files {
        let p = repo.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    }

    std::fs::create_dir_all(repo.join("links")).unwrap();
    std::os::unix::fs::symlink(
        "../crates/core/src/alpha.rs",
        repo.join("links/file_link.rs"),
    )
    .unwrap();
    std::os::unix::fs::symlink("../crates/core", repo.join("links/dir_link")).unwrap();

    let native_map = parse_map_json(&run_with_walker(&fx, false, &["map", "--json"]));
    let portable_map = parse_map_json(&run_with_walker(&fx, true, &["map", "--json"]));

    let served = native_map.len();
    assert!(served >= 10, "expected >= 10 walked entries, got {served}");
    assert_eq!(native_map, portable_map);

    for expected in [
        ("important.log", false),
        ("crates/net/keep.tmp", false),
        (".hidden_root", false),
        ("crates/net/.hidden_nested", false),
        ("crates/core/deep/nested/gamma.rs", false),
        ("links/file_link.rs", true),
        ("links/dir_link", true),
    ] {
        assert!(
            native_map.contains(&(expected.0.to_string(), expected.1)),
            "missing expected entry {expected:?} in {native_map:?}"
        );
    }
    for excluded in [
        "drop.log",
        "build/artifact.txt",
        "ignored_dir/skipped.rs",
        "crates/net/discard.tmp",
        "links/dir_link/src/alpha.rs",
    ] {
        assert!(
            !native_map.iter().any(|(p, _)| p == excluded),
            "unexpected excluded entry {excluded} in {native_map:?}"
        );
    }

    let native_search = parse_search_files_json(&run_with_walker(
        &fx,
        false,
        &["search", "walker_diff_token", "--output", "files", "--json"],
    ));
    let portable_search = parse_search_files_json(&run_with_walker(
        &fx,
        true,
        &["search", "walker_diff_token", "--output", "files", "--json"],
    ));

    let search_served = native_search.len();
    assert!(
        search_served >= 10,
        "expected >= 10 searched files, got {search_served}"
    );
    assert_eq!(native_search, portable_search);
    assert!(
        !native_search.iter().any(|(p, _)| p.starts_with("links/")),
        "symlinks must not be followed during search: {native_search:?}"
    );
}

fn extract_etag_hex(header: &str) -> String {
    let at = header
        .find('@')
        .unwrap_or_else(|| panic!("no @etag in header: {header:?}"));
    header[at + 1..at + 17].to_string()
}

#[test]
fn reader_source_and_bigfile_match_on_slices_and_etag_append() {
    use speedread::engine::{Config, Engine};
    use speedread::read::{Mode, ReadRequest, read};
    use speedread::source::{BigFile, MAX_IN_MEMORY, Source};
    use speedread::workspace::Workspace;
    use std::fs::OpenOptions;

    let fx = Fx::new("reader-diff", 0);
    let repo = fx.dir.join("repo");

    let direct_path = repo.join("direct.txt");
    let mut direct_buf = Vec::new();
    for i in 0..2_600usize {
        if i % 97 == 0 {
            direct_buf.push(b'\n');
        } else {
            writeln!(direct_buf, "row={i:05} payload=alpha_{:04}_omega", i * 7).unwrap();
        }
    }
    std::fs::write(&direct_path, &direct_buf).unwrap();

    let src = Source::load(&direct_path).unwrap();
    let big = BigFile::scan(&direct_path).unwrap();
    assert_eq!(src.etag(), big.etag());
    assert_eq!(src.line_count() as u64, big.lines);
    assert_eq!(src.ends_with_newline(), big.ends_nl);
    assert_eq!(src.binary, big.binary);

    let mut direct_served = 0usize;
    for (a, b) in [
        (0u64, 20u64),
        (1020, 1032),
        (2044, 2060),
        (2580, 2599),
        (0, 2599),
    ] {
        let got = big.read_lines(a, b, usize::MAX).unwrap();
        let expected_len = (b - a + 1) as usize;
        assert_eq!(got.len(), expected_len, "slice {a}..={b}");
        for (offset, (line, cut)) in got.iter().enumerate() {
            assert!(!cut);
            assert_eq!(
                line.as_slice(),
                src.line(a as usize + offset),
                "line mismatch at {}",
                a as usize + offset
            );
            direct_served += 1;
        }
    }
    assert!(
        direct_served >= 2_600,
        "expected >= 2600 compared lines, got {direct_served}"
    );

    let mut append_direct = Vec::new();
    for j in 0..15usize {
        writeln!(append_direct, "appended_direct={j:02} checksum={}", j * 31).unwrap();
    }
    {
        let mut f = OpenOptions::new().append(true).open(&direct_path).unwrap();
        f.write_all(&append_direct).unwrap();
    }
    let src_after = Source::load(&direct_path).unwrap();
    let big_after = BigFile::scan(&direct_path).unwrap();
    assert!(src_after.data.starts_with(&src.data));
    assert!(big_after.prefix_hash_matches(big.len, big.etag()).unwrap());
    let appended_rows = big_after
        .read_lines(big.lines, big_after.lines - 1, usize::MAX)
        .unwrap();
    assert_eq!(appended_rows.len(), 15);
    for (offset, (line, cut)) in appended_rows.iter().enumerate() {
        assert!(!cut);
        assert_eq!(line.as_slice(), src_after.line(src.line_count() + offset));
    }

    let mut mutated = src_after.data.clone();
    mutated[0] = b'X';
    std::fs::write(&direct_path, &mutated).unwrap();
    let src_mut = Source::load(&direct_path).unwrap();
    let big_mut = BigFile::scan(&direct_path).unwrap();
    assert!(!src_mut.data.starts_with(&src.data));
    assert!(!big_mut.prefix_hash_matches(big.len, big.etag()).unwrap());

    let mut shared_prefix = Vec::new();
    for i in 0..2_400usize {
        writeln!(
            shared_prefix,
            "entry={i:04} module=core::batch_{:03} status=ok",
            i % 128
        )
        .unwrap();
    }

    let small_path = repo.join("small.txt");
    let big_path = repo.join("big.txt");
    std::fs::write(&small_path, &shared_prefix).unwrap();
    {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&big_path).unwrap());
        f.write_all(&shared_prefix).unwrap();
        let mut pad_line = Vec::with_capacity(61_440);
        pad_line.extend_from_slice(b"pad=");
        pad_line.extend(std::iter::repeat_n(b'p', 60_000));
        pad_line.push(b'\n');
        let needed = (MAX_IN_MEMORY as usize).saturating_sub(shared_prefix.len()) + 262_144;
        let pad_count = needed.div_ceil(pad_line.len());
        for _ in 0..pad_count {
            f.write_all(&pad_line).unwrap();
        }
        f.flush().unwrap();
    }
    assert!(std::fs::metadata(&big_path).unwrap().len() > MAX_IN_MEMORY);

    let ws = Workspace::new(vec![repo.clone()], false, false).unwrap();
    let engine = Engine::new(ws, Config::default());

    let read_target = |target: String| {
        read(
            &engine,
            &ReadRequest {
                targets: vec![target],
                mode: Mode::Full,
                budget: Some(8000),
                numbers: true,
            },
        )
    };

    let mut read_served = 0usize;
    let mut small_etag = String::new();
    let mut big_etag = String::new();
    for range in ["1-25", "1020-1035", "2045-2060", "2380-2400"] {
        let small_out = read_target(format!("small.txt:{range}"));
        let big_out = read_target(format!("big.txt:{range}"));
        let (small_hdr, small_body) = small_out.split_once('\n').expect("small header");
        let (big_hdr, big_body) = big_out.split_once('\n').expect("big header");
        assert!(!small_hdr.contains(", streamed)"), "{small_hdr}");
        assert!(big_hdr.contains(", streamed)"), "{big_hdr}");
        assert!(!small_body.is_empty());
        assert_eq!(small_body, big_body, "slice mismatch for {range}");
        read_served += small_body.lines().count();
        if small_etag.is_empty() {
            small_etag = extract_etag_hex(small_hdr);
            big_etag = extract_etag_hex(big_hdr);
        }
    }
    assert!(
        read_served >= 70,
        "expected >= 70 compared read lines, got {read_served}"
    );

    let mut suffix = Vec::new();
    for k in 0..12usize {
        writeln!(suffix, "tail_event={k:02} token=delta_append_{k:02}").unwrap();
    }
    for path in [&small_path, &big_path] {
        let mut f = OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(&suffix).unwrap();
    }

    let small_diff = read_target(format!("small.txt@{small_etag}"));
    let big_diff = read_target(format!("big.txt@{big_etag}"));
    let (small_dhdr, small_dbody) = small_diff.split_once('\n').expect("small diff header");
    let (big_dhdr, big_dbody) = big_diff.split_once('\n').expect("big diff header");
    assert!(small_dhdr.contains("+12 lines appended"), "{small_dhdr}");
    assert!(big_dhdr.contains("+12 lines appended"), "{big_dhdr}");

    fn payload_lines(body: &str) -> Vec<&str> {
        body.lines()
            .filter_map(|l| l.split_once('\t').map(|(_, rest)| rest))
            .collect()
    }
    let small_appended = payload_lines(small_dbody);
    let big_appended = payload_lines(big_dbody);
    assert_eq!(small_appended.len(), 12, "{small_diff}");
    assert_eq!(small_appended, big_appended);

    let small_etag2 = extract_etag_hex(small_dhdr);
    let big_etag2 = extract_etag_hex(big_dhdr);
    let small_same = read_target(format!("small.txt@{small_etag2}"));
    let big_same = read_target(format!("big.txt@{big_etag2}"));
    assert!(small_same.contains("unchanged"), "{small_same}");
    assert!(big_same.contains("unchanged"), "{big_same}");
}
