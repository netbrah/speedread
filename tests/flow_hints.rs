use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use speedread::engine::{Config, Engine};
use speedread::read::{Mode, ReadRequest, read};
use speedread::render;
use speedread::search::{Case, Output, SearchRequest, search};
use speedread::workspace::Workspace;

struct Fx {
    dir: PathBuf,
}

impl Fx {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("speedread-flow-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let full = self.dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        full
    }

    fn engine(&self) -> Engine {
        Engine::new(
            Workspace::new(vec![self.dir.clone()], false, false).unwrap(),
            Config::default(),
        )
    }

    fn search(&self, pattern: &str, output: Output, budget: Option<usize>) -> String {
        let e = self.engine();
        search(
            &e,
            &SearchRequest {
                pattern: pattern.to_string(),
                literal: false,
                case: Case::Smart,
                word: false,
                paths: Vec::new(),
                globs: Vec::new(),
                context: 0,
                output,
                budget,
                max_matches: 5000,
                ast: false,
                lang: None,
                code_only: false,
            },
        )
    }

    fn read(&self, targets: &[&str], mode: Mode, budget: Option<usize>) -> String {
        let e = self.engine();
        read(
            &e,
            &ReadRequest {
                targets: targets.iter().map(|s| s.to_string()).collect(),
                mode,
                budget,
                numbers: true,
            },
        )
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        fn restore_perms(p: &Path) {
            if let Ok(rd) = std::fs::read_dir(p) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        restore_perms(&path);
                    } else {
                        let _ =
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
                    }
                }
            }
        }
        restore_perms(&self.dir);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn flow_line(out: &str) -> Option<&str> {
    out.lines().find(|l| l.starts_with("flow: "))
}

#[test]
fn f1_silence_on_single_def_unrelated_defs_comments_strings_imports_and_files_mode() {
    let fx = Fx::new("f1-silence");
    fx.write(
        "src/rec.rs",
        "pub fn fib_only(n: u32) -> u32 {\n    if n <= 1 { n } else { fib_only(n - 1) }\n}\n",
    );
    let out_rec = fx.search("fib_only", Output::Matches, None);
    assert!(
        flow_line(&out_rec).is_none(),
        "single recursive def emitted flow:\n{out_rec}"
    );

    fx.write(
        "src/a.rs",
        "\
use crate::b::unrel_beta;

pub fn unrel_alpha() -> &'static str {
    // unrel_beta()
    let _ = \"unrel_beta()\";
    \"ok\"
}
",
    );
    fx.write("src/b.rs", "pub fn unrel_beta() -> usize {\n    42\n}\n");
    let out_unrel = fx.search("unrel_", Output::Matches, None);
    assert!(
        flow_line(&out_unrel).is_none(),
        "comment/string/import mentions must not emit flow:\n{out_unrel}"
    );

    fx.write(
        "src/chain.rs",
        "pub fn chain_top() -> usize { chain_leaf() }\npub fn chain_leaf() -> usize { 1 }\n",
    );
    let out_matches = fx.search("chain_", Output::Matches, None);
    assert_eq!(
        flow_line(&out_matches),
        Some("flow: chain_top -> chain_leaf")
    );
    let out_files = fx.search("chain_", Output::Files, None);
    assert!(
        flow_line(&out_files).is_none(),
        "Output::Files must never emit flow:\n{out_files}"
    );
}

#[test]
fn f2_same_language_family_isolation_and_dialect_interop() {
    let fx = Fx::new("f2-lang-family");
    fx.write(
        "src/caller.rs",
        "pub fn cross_entry() -> usize {\n    cross_leaf()\n}\n",
    );
    fx.write("scripts/leaf.py", "def cross_leaf():\n    return 1\n");
    fx.write("docs/cross.md", "# cross_entry\n\ncross_leaf()\n");
    let cross = fx.search("cross_", Output::Matches, None);
    assert!(
        flow_line(&cross).is_none(),
        "Rust must never connect to Python or Markdown:\n{cross}"
    );

    fx.write(
        "web/entry.ts",
        "import { js_ts_helper } from './helper.js';\nexport function js_ts_entry() {\n    return js_ts_helper();\n}\n",
    );
    fx.write(
        "web/helper.js",
        "export function js_ts_helper() {\n    return 7;\n}\n",
    );
    let jsts = fx.search("js_ts_", Output::Matches, None);
    assert_eq!(
        flow_line(&jsts),
        Some("flow: js_ts_entry -> js_ts_helper"),
        "TS -> JS same-family edge missing:\n{jsts}"
    );

    fx.write(
        "native/entry.cpp",
        "int c_cpp_helper();\nint c_cpp_entry() {\n    return c_cpp_helper();\n}\n",
    );
    fx.write(
        "native/helper.c",
        "int c_cpp_helper(void) {\n    return 9;\n}\n",
    );
    let ccpp = fx.search("c_cpp_", Output::Matches, None);
    assert_eq!(
        flow_line(&ccpp),
        Some("flow: c_cpp_entry -> c_cpp_helper"),
        "C++ -> C same-family edge missing (and forward decl must not confuse):\n{ccpp}"
    );
}

#[test]
fn f3_ast_soundness_qualifiers_interpolation_and_stubs() {
    let fx = Fx::new("f3-ast");
    fx.write(
        "py/classes.py",
        "\
class Alpha:
    def qual_run(self):
        return self.qual_step()

    def qual_step(self):
        return 1

class Beta:
    def qual_step(self):
        return 2
",
    );
    let py_out = fx.search("qual_", Output::Matches, None);
    assert_eq!(
        flow_line(&py_out),
        Some("flow: qual_run -> Alpha.qual_step"),
        "self.qual_step() must bind to Alpha.qual_step only:\n{py_out}"
    );

    fx.write(
        "rs/free.rs",
        "\
pub fn rust_free() -> usize { 1 }
pub fn rust_caller(x: Foo) -> usize {
    x.rust_free()
}
",
    );
    let rs_out = fx.search("rust_", Output::Matches, None);
    assert!(
        flow_line(&rs_out).is_none(),
        "dot-call on variable in Rust must not bind to free fn:\n{rs_out}"
    );

    fx.write(
        "js/interp.js",
        "\
export function interp_leaf() { return 'ok'; }
export function interp_entry() { return `val=${interp_leaf()}`; }
export function interp_plain() { return 'interp_leaf()'; }
",
    );
    let js_out = fx.search("interp_", Output::Matches, None);
    assert_eq!(
        flow_line(&js_out),
        Some("flow: interp_entry -> interp_leaf"),
        "interpolation must connect, plain string must not:\n{js_out}"
    );

    fx.write("ts/types.d.ts", "export function stub_run(): void;\n");
    fx.write("ts/impl.ts", "export function stub_run() { return 1; }\n");
    let stub_out = fx.search("stub_run", Output::Matches, None);
    assert!(
        flow_line(&stub_out).is_none(),
        ".d.ts ambient stub must not produce flow:\n{stub_out}"
    );
}

#[test]
fn f4_zero_extra_disk_reads_with_unreadable_sibling() {
    let fx = Fx::new("f4-zero-io");
    fx.write(
        "src/a.rs",
        "pub fn io_entry() -> usize {\n    io_worker()\n}\n",
    );
    fx.write(
        "src/b.rs",
        "pub fn io_worker() -> usize {\n    unrelated_secret()\n}\n",
    );
    let secret = fx.write(
        "src/z_secret.rs",
        "pub fn unrelated_secret() -> usize {\n    999\n}\n",
    );
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();

    let out = fx.search("io_", Output::Matches, None);
    assert_eq!(
        flow_line(&out),
        Some("flow: io_entry -> io_worker"),
        "flow must work purely from matched parsed files without touching unrelated files:\n{out}"
    );
    assert!(!out.contains("unrelated_secret"));
}

#[test]
fn f5_overflow_survival_budget_compliance_and_auto_equivalence() {
    let fx = Fx::new("f5-overflow");
    fx.write(
        "src/f00_entry.rs",
        "pub fn pipe_entry() -> usize {\n    pipe_mid()\n}\n",
    );
    for i in 1..=12 {
        let mut body = format!("// padding file {i} with pipe_ mentions\n");
        for j in 0..25 {
            body.push_str(&format!(
                "pub fn filler_{i}_{j}() {{ let _ = \"pipe_noise_{i}_{j}\"; }}\n"
            ));
        }
        fx.write(&format!("src/f{i:02}_pad.rs"), &body);
    }
    fx.write(
        "src/f13_mid.rs",
        "pub fn pipe_mid() -> usize {\n    pipe_sink()\n}\n",
    );
    fx.write(
        "src/f14_sink.rs",
        "pub fn pipe_sink() -> usize {\n    42\n}\n",
    );

    let e = fx.engine();
    for budget in [200usize, 300, 500] {
        let out = fx.search("pipe_", Output::Matches, Some(budget));
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.len() >= 2, "budget={budget}:\n{out}");
        assert_eq!(
            lines[1], "flow: pipe_entry -> pipe_mid -> pipe_sink",
            "flow must survive budget={budget} overflow on line 2:\n{out}"
        );
        let est = e.estimate(out.as_bytes());
        assert!(
            est <= budget + budget / 20 + 60,
            "budget={budget} exceeded: est={est}\n{out}"
        );
    }

    let small_fx = Fx::new("f5-auto");
    small_fx.write(
        "src/lib.rs",
        "pub fn auto_top() -> usize {\n    auto_bot()\n}\npub fn auto_bot() -> usize {\n    1\n}\n",
    );
    let auto_out = small_fx.search("auto_", Output::Auto, Some(4000));
    let sym_out = small_fx.search("auto_", Output::Symbols, Some(4000));
    assert_eq!(
        flow_line(&auto_out),
        Some("flow: auto_top -> auto_bot"),
        "{auto_out}"
    );
    assert_eq!(
        auto_out, sym_out,
        "Output::Auto with 2 defs must match Output::Symbols byte-for-byte"
    );
}

#[test]
fn f6_cycles_determinism_and_name_disambiguation() {
    let fx = Fx::new("f6-cycles");
    fx.write(
        "src/cycle.rs",
        "\
pub fn cyc_a() -> usize { cyc_b() }
pub fn cyc_b() -> usize { cyc_c() }
pub fn cyc_c() -> usize { cyc_a() }
",
    );
    let first = fx.search("cyc_", Output::Matches, None);
    let second = fx.search("cyc_", Output::Matches, None);
    assert_eq!(first, second, "flow must be 100% deterministic");
    assert_eq!(
        flow_line(&first),
        Some("flow: cyc_a -> cyc_b -> cyc_c -> cyc_a"),
        "3-cycle must close cleanly and terminate:\n{first}"
    );

    let dup = Fx::new("f6-disambig");
    dup.write(
        "pkg/helpers.py",
        "def dispatch(app):\n    return app.dispatch()\n",
    );
    dup.write(
        "pkg/app.py",
        "class App:\n    def dispatch(self):\n        return 1\n",
    );
    let dup_out = dup.search("dispatch", Output::Matches, None);
    assert_eq!(
        flow_line(&dup_out),
        Some("flow: helpers.py#dispatch -> App.dispatch"),
        "duplicate names must disambiguate cleanly:\n{dup_out}"
    );
}

#[test]
fn r1_mode_full_and_non_code_are_byte_identical() {
    let fx = Fx::new("r1-full");
    fx.write(
        "src/lib.rs",
        "\
pub fn entry(x: i32) -> i32 {
    let a = step_one(x);
    let b = step_two(a);
    let c = step_three(b);
    a + b + c
}

fn step_one(x: i32) -> i32 {
    let t = x + 1;
    let u = t * 2;
    u + 3
}

fn step_two(x: i32) -> i32 {
    let t = x + 4;
    let u = t * 5;
    u + 6
}

fn step_three(x: i32) -> i32 {
    x + 7
}
",
    );
    fx.write(
        "docs/guide.md",
        "# Guide\n\n## Section\n\nRead [Other](other.md) for details.\nExtra line 1.\nExtra line 2.\nExtra line 3.\n",
    );
    fx.write("docs/other.md", "# Other\n\nDetails.\n");

    let full = fx.read(&["src/lib.rs"], Mode::Full, None);
    assert!(
        !full.contains('⋯') && !full.contains("-> step_one"),
        "Mode::Full must never emit collapsed markers or call hints:\n{full}"
    );
    assert!(full.contains("2\t    let a = step_one(x);\n"), "{full}");

    let md_sk = fx.read(&["docs/guide.md"], Mode::Skeleton, None);
    assert!(md_sk.contains("→ docs/other.md"), "{md_sk}");
    assert!(!md_sk.contains(" -> "), "{md_sk}");
}

#[test]
fn r2_r5_same_file_call_hints_soundness_silence_non_collision_and_caps() {
    let fx = Fx::new("r2-r5-hints");
    fx.write(
        "src/pipeline.rs",
        "\
pub fn orchestrate(x: i32) -> i32 {
    // comment mentioning h_ignored()
    let _ = \"h_ignored()\";
    let a = h_one(x);
    let b = h_two(a);
    let c = h_three(b);
    let d = h_four(c);
    let e = h_five(d);
    // repeated call should dedupe
    h_one(e)
}

pub fn pure_leaf(x: i32) -> i32 {
    // Only external/comment mentions, no same-file calls.
    // h_one()
    let s = format!(\"{x}\");
    s.len() as i32
}

pub fn recursive_only(n: i32) -> i32 {
    if n <= 0 {
        return 0;
    }
    let next = n - 1;
    recursive_only(next)
}

fn h_one(x: i32) -> i32 { x + 1 }
fn h_two(x: i32) -> i32 { x + 2 }
fn h_three(x: i32) -> i32 { x + 3 }
fn h_four(x: i32) -> i32 { x + 4 }
fn h_five(x: i32) -> i32 { x + 5 }
fn h_ignored(x: i32) -> i32 { x }
",
    );

    let sk = fx.read(&["src/pipeline.rs"], Mode::Skeleton, None);
    assert!(
        sk.contains("⋯ -> h_one, h_two, h_three, h_four, +1\n"),
        "skeleton must cap at 4 hints with +1 overflow in appearance order:\n{sk}"
    );
    assert!(
        !sk.contains("h_ignored\n") || !sk.contains("-> h_ignored"),
        "{sk}"
    );
    let pure_marker = sk
        .lines()
        .find(|l| l.starts_with("14-17\t"))
        .expect("pure_leaf collapsed marker");
    assert!(
        pure_marker.ends_with('⋯'),
        "pure_leaf must emit bare ⋯ without hints: {pure_marker}"
    );
    let rec_marker = sk
        .lines()
        .find(|l| l.starts_with("21-25\t"))
        .expect("recursive_only collapsed marker");
    assert!(
        rec_marker.ends_with('⋯'),
        "recursive_only must not emit self-call hint: {rec_marker}"
    );

    let ol = fx.read(&["src/pipeline.rs"], Mode::Outline, None);
    assert!(
        ol.contains("pub fn orchestrate(x: i32) -> i32 ⋯ -> h_one, h_two, h_three, +2\n"),
        "outline must cap at 3 hints with ` ⋯ -> ` separator:\n{ol}"
    );
    let pure_ol = ol
        .lines()
        .find(|l| l.contains("pub fn pure_leaf"))
        .expect("pure_leaf outline line");
    assert!(
        !pure_ol.contains("⋯ ->"),
        "pure_leaf outline line must not emit call hints: {pure_ol}"
    );
}

#[test]
fn r3_monotonicity_and_tiny_wrapper_non_bloat() {
    let fx = Fx::new("r3-mono");
    fx.write(
        "src/tiny.rs",
        "\
pub fn w(x: i32) -> i32 {
    extremely_long_helper_function_name_that_exceeds_raw_savings(x)
}

pub fn big_fn(x: i32) -> i32 {
    let a = x + 1;
    let b = a + 2;
    let c = b + 3;
    extremely_long_helper_function_name_that_exceeds_raw_savings(c)
}

fn extremely_long_helper_function_name_that_exceeds_raw_savings(x: i32) -> i32 {
    let y = x * 2;
    let z = y + 1;
    z
}
",
    );
    let e = fx.engine();
    let src = e.load_text(&fx.dir.join("src/tiny.rs")).unwrap();
    let outline = e.outline(&src).unwrap();
    let last = src.line_count() - 1;

    let mut full = String::new();
    render::push_lines(&mut full, &src, 0, last, true, render::MAX_LINE, usize::MAX);

    let sk_out = fx.read(&["src/tiny.rs"], Mode::Skeleton, None);
    assert!(
        sk_out.contains("⋯ -> extremely_long_helper_function_name_that_exceeds_raw_savings\n"),
        "multi-line big_fn must still get the call hint:\n{sk_out}"
    );
    let sk_body_len: usize = sk_out
        .lines()
        .skip(1)
        .take_while(|l| !l.starts_with("[skeleton]:"))
        .map(|l| l.len() + 1)
        .sum();
    assert!(
        sk_body_len <= full.len(),
        "R3 violated: skeleton ({sk_body_len}) > full ({})",
        full.len()
    );

    let calls = vec![
        (
            1u32,
            "extremely_long_helper_function_name_that_exceeds_raw_savings".to_string(),
        ),
        (
            8u32,
            "extremely_long_helper_function_name_that_exceeds_raw_savings".to_string(),
        ),
    ];
    let sk = render::skeleton_with_annotations(
        &src,
        &outline,
        0,
        last,
        true,
        &calls,
        render::AnnotationStyle::Calls,
    );
    let cp = render::compact_skeleton_with_annotations(
        &src,
        &outline,
        0,
        last,
        true,
        &calls,
        render::AnnotationStyle::Calls,
    );
    assert!(
        sk.len() <= full.len(),
        "sk {} > full {}",
        sk.len(),
        full.len()
    );
    assert!(cp.len() <= sk.len(), "cp {} > sk {}", cp.len(), sk.len());
}

#[test]
fn r4_budgeted_inside_fit_and_non_displacement() {
    let fx = Fx::new("r4-fit");
    let mut code = String::new();
    for i in 0..35 {
        let next = (i + 1) % 35;
        let next2 = (i + 2) % 35;
        code.push_str(&format!(
            "\
pub fn stage_{i:02}(v: usize) -> usize {{
    let a = v + {i};
    let b = stage_{next:02}(a);
    let c = stage_{next2:02}(b);
    let d = a + b + c;
    let e = d * 2;
    e + 1
}}

"
        ));
    }
    fx.write("src/many.rs", &code);
    let e = fx.engine();

    for budget in [200usize, 400, 800, 1500, 3000] {
        let out = fx.read(&["src/many.rs"], Mode::Auto, Some(budget));
        let est = e.estimate(out.as_bytes());
        assert!(
            est <= budget + budget / 20 + 60,
            "budget={budget} violated: est={est}\n{out}"
        );
    }

    let src = e.load_text(&fx.dir.join("src/many.rs")).unwrap();
    let outline = e.outline(&src).unwrap();
    let last = src.line_count() - 1;
    let plain_ol = render::outline_text(&outline, 0, last, None);
    let ann_calls: Vec<(u32, String)> = (0..35)
        .map(|i| {
            let line = outline.symbols[i].def + 2;
            (line, format!("stage_{:02}", (i + 1) % 35))
        })
        .collect();
    let ann_ol = render::outline_text_with_annotations(
        &outline,
        0,
        last,
        None,
        &ann_calls,
        render::AnnotationStyle::Calls,
    );
    assert!(ann_ol.len() > plain_ol.len());
    let tight_max = plain_ol.len() + 2;
    let fitted = render::outline_fit_with_annotations(
        &outline,
        0,
        last,
        tight_max,
        &ann_calls,
        render::AnnotationStyle::Calls,
    );
    assert_eq!(
        fitted.lines().count(),
        35,
        "outline_fit must keep all 35 top-level symbols by dropping call hints"
    );
    assert!(
        fitted.len() <= tight_max,
        "fitted {} > tight_max {tight_max}",
        fitted.len()
    );
}

#[test]
fn r5_outline_child_ownership_and_hidden_child_bubbling() {
    let fx = Fx::new("r5-bubble");
    fx.write(
        "src/svc.py",
        "\
class Service:
    def alpha(self):
        return self.beta()

    def beta(self):
        return helper_fn()

def helper_fn():
    return 1
",
    );
    let ol = fx.read(&["src/svc.py"], Mode::Outline, None);
    let class_line = ol
        .lines()
        .find(|l| l.contains("class Service"))
        .expect("class line");
    assert!(
        !class_line.contains("⋯ ->"),
        "parent class must not duplicate shown child method calls: {class_line}"
    );
    assert!(
        ol.contains("def alpha(self) ⋯ -> beta\n"),
        "alpha must own its call to beta:\n{ol}"
    );
    assert!(
        ol.contains("def beta(self) ⋯ -> helper_fn\n"),
        "beta must own its call to helper_fn:\n{ol}"
    );

    let e = fx.engine();
    let src = e.load_text(&fx.dir.join("src/svc.py")).unwrap();
    let outline = e.outline(&src).unwrap();
    let last = src.line_count() - 1;
    let calls = vec![(2u32, "beta".to_string()), (5u32, "helper_fn".to_string())];
    let top_only = render::outline_text_with_annotations(
        &outline,
        0,
        last,
        Some(0),
        &calls,
        render::AnnotationStyle::Calls,
    );
    assert!(
        top_only.contains("class Service (+2 members) ⋯ -> beta, helper_fn\n"),
        "hidden child calls must bubble up to Service:\n{top_only}"
    );
}

#[test]
fn f3_r2_multilanguage_call_extraction_across_grammars() {
    let cases: &[(&str, &str, &str, &str, &str)] = &[
        (
            "rs/flow.rs",
            "pub fn flow_start() -> usize {\n    flow_step()\n}\npub fn flow_step() -> usize {\n    1\n}\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "py/flow.py",
            "def flow_start():\n    return flow_step()\n\ndef flow_step():\n    return 1\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "js/flow.js",
            "export function flowStart() {\n  return flowStep();\n}\nexport function flowStep() {\n  return 1;\n}\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "ts/flow.ts",
            "export function flowStart(): number {\n  return flowStep();\n}\nexport function flowStep(): number {\n  return 1;\n}\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "tsx/Flow.tsx",
            "export function flowStart() {\n  return <div>{flowStep()}</div>;\n}\nexport function flowStep(): number {\n  return 1;\n}\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "c/flow.c",
            "int flow_step(void) {\n  return 1;\n}\nint flow_start(void) {\n  return flow_step();\n}\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "cpp/flow.cpp",
            "int flow_step() {\n  return 1;\n}\nint flow_start() {\n  return flow_step();\n}\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "objc/Flow.m",
            "@implementation Flow\n- (int)flowStep {\n  return 1;\n}\n- (int)flowStart {\n  return [self flowStep];\n}\n@end\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "go/flow.go",
            "package demo\ntype Svc struct{}\nfunc (s *Svc) FlowStart() {\n\ts.FlowStep()\n}\nfunc (s *Svc) FlowStep() {\n\tprintln(1)\n}\n",
            "Flow",
            "flow: FlowStart -> FlowStep",
            "FlowStep",
        ),
        (
            "java/Flow.java",
            "public class Flow {\n  public int flowStart() {\n    return flowStep();\n  }\n  private int flowStep() {\n    return 1;\n  }\n}\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "swift/Flow.swift",
            "final class Flow {\n    func flowStart() -> Int {\n        return flowStep()\n    }\n    func flowStep() -> Int {\n        return 1\n    }\n}\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "rb/flow.rb",
            "class Flow\n  def flow_start\n    flow_step()\n  end\n  def flow_step\n    1\n  end\nend\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "php/flow.php",
            "<?php\nfunction flow_start() {\n    return flow_step();\n}\nfunction flow_step() {\n    return 1;\n}\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "lua/flow.lua",
            "local function flow_step()\n  return 1\nend\nlocal function flow_start()\n  return flow_step()\nend\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "cs/Flow.cs",
            "public class Flow {\n  public int FlowStart() {\n    return FlowStep();\n  }\n  private int FlowStep() {\n    return 1;\n  }\n}\n",
            "Flow",
            "flow: FlowStart -> FlowStep",
            "FlowStep",
        ),
        (
            "kt/Flow.kt",
            "class Flow {\n    fun flowStart(): Int {\n        return flowStep()\n    }\n    fun flowStep(): Int {\n        return 1\n    }\n}\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "sh/flow.sh",
            "flow_step() {\n  echo 1\n}\nflow_start() {\n  flow_step\n}\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "scala/Flow.scala",
            "class Flow {\n  def flowStart(): Int = {\n    flowStep()\n  }\n  def flowStep(): Int = {\n    1\n  }\n}\n",
            "flow",
            "flow: flowStart -> flowStep",
            "flowStep",
        ),
        (
            "luau/flow.luau",
            "local function flow_step(): number\n  return 1\nend\nlocal function flow_start(): number\n  return flow_step()\nend\n",
            "flow_",
            "flow: flow_start -> flow_step",
            "flow_step",
        ),
        (
            "php/static_flow.php",
            "<?php\nclass Flow {\n    public static function flow_step() { return 1; }\n    public static function flow_start() { return self::flow_step(); }\n    public static function flow_alt() { return static::flow_step(); }\n}\n",
            "flow_",
            "flow: {flow_start, flow_alt} -> flow_step",
            "flow_step",
        ),
    ];

    for (idx, &(path, src, pat, want_flow, want_hint)) in cases.iter().enumerate() {
        let fx = Fx::new(&format!("lang-{idx}"));
        fx.write(path, src);
        let search_out = fx.search(pat, Output::Matches, None);
        assert_eq!(
            flow_line(&search_out),
            Some(want_flow),
            "{path}: missing flow:\n{search_out}"
        );
        let outline_out = fx.read(&[path], Mode::Outline, None);
        assert!(
            outline_out.contains(&format!("⋯ -> {want_hint}")),
            "{path}: missing outline call hint:\n{outline_out}"
        );
    }
}

#[test]
fn s1_mcp_tools_list_has_zero_schema_delta() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let fx = Fx::new("s1-schema");
    let mut child = Command::new(env!("CARGO_BIN_EXE_speedread"))
        .args(["--root", fx.dir.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn speedread mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    fn rpc(
        stdin: &mut impl Write,
        reader: &mut impl BufRead,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        let msg =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    let _ = rpc(
        &mut stdin,
        &mut reader,
        1,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "flow-test", "version": "0"}
        }),
    );
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    stdin.flush().unwrap();

    let listed = rpc(
        &mut stdin,
        &mut reader,
        2,
        "tools/list",
        serde_json::json!({}),
    );
    let _ = child.kill();
    let _ = child.wait();

    let tools = listed["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["map", "read", "search", "trace"]);

    let props_of = |name: &str| -> Vec<&str> {
        let mut keys: Vec<&str> = tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]
            ["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    };
    assert_eq!(
        props_of("map"),
        vec!["base_dir", "budget", "depth", "globs", "path", "symbols"]
    );
    assert_eq!(
        props_of("read"),
        vec!["base_dir", "budget", "line_numbers", "mode", "targets"]
    );
    assert_eq!(
        props_of("search"),
        vec![
            "ast",
            "base_dir",
            "budget",
            "case",
            "code_only",
            "context",
            "globs",
            "lang",
            "literal",
            "output",
            "paths",
            "pattern",
            "word",
        ]
    );
    assert_eq!(
        props_of("trace"),
        vec!["base_dir", "budget", "depth", "direction", "target"]
    );
}

#[test]
fn f3_r2_receiver_precision_blocks_stdlib_non_self_properties_and_swift_enum_cases() {
    let fx = Fx::new("receiver-precision");

    fx.write(
        "ctx.go",
        "package app\n\
         import (\n\
           \"io\"\n\
           \"net/http\"\n\
         )\n\
         type Context struct { Request *http.Request; Writer http.ResponseWriter }\n\
         func (c *Context) Query(k string) string { return k }\n\
         func (c *Context) initQueryCache() { _ = c.Request.URL.Query() }\n\
         func (c *Context) SetCookie(k string) { _ = k }\n\
         func (c *Context) SetCookieData(ck *http.Cookie) { http.SetCookie(c.Writer, ck) }\n\
         func (c *Context) Copy() *Context { return c }\n\
         func (c *Context) SaveFile(dst io.Writer, src io.Reader) { _, _ = io.Copy(dst, src) }\n\
         func (c *Context) Bind(obj any) error { return nil }\n\
         func (c *Context) ShouldBindWith(obj any, b Binder) error { return b.Bind(c.Request, obj) }\n\
         func (c *Context) Get(k string) any { return nil }\n\
         func (c *Context) requestHeader(k string) string { return c.Request.Header.Get(k) }\n\
         func (c *Context) Set(k string, v any) {}\n\
         func (c *Context) Header(k, v string) { c.Writer.Header().Set(k, v) }\n",
    );
    for pat in ["Query", "SetCookie", "Copy", "Bind", "Get", "Header"] {
        let out = fx.search(pat, Output::Matches, None);
        assert_eq!(
            flow_line(&out),
            None,
            "Go stdlib/non-self call produced false flow for /{pat}/:\n{out}"
        );
    }
    let go_ol = fx.read(&["ctx.go"], Mode::Outline, None);
    assert!(
        !go_ol.contains("⋯ -> "),
        "Go ctx.go outline must have zero false hints:\n{go_ol}"
    );

    fx.write(
        "types.ts",
        "class Box {\n\
           parse(x: string) { return x; }\n\
           isFinite() { return true; }\n\
           catch(fn: any) { return fn; }\n\
           get shape() { return {}; }\n\
           checkNum(n: number) { return Number.isFinite(n); }\n\
           runAsync(p: Promise<any>) { return Promise.resolve(p).catch(() => null); }\n\
           readShape(def: any) { return def.shape(); }\n\
         }\n\
         function loadJson(raw: string) { return JSON.parse(raw); }\n",
    );
    let ts_search = fx.search("parse|loadJson|isFinite|catch|shape", Output::Matches, None);
    assert_eq!(
        flow_line(&ts_search),
        None,
        "TS stdlib/Promise/property produced false flow:\n{ts_search}"
    );
    let ts_ol = fx.read(&["types.ts"], Mode::Outline, None);
    assert!(
        !ts_ol.contains("⋯ -> "),
        "TS types.ts outline must have zero false hints:\n{ts_ol}"
    );

    fx.write(
        "Session.swift",
        "final class Session {\n\
           public var request: Int { 1 }\n\
           func request(id: Int) -> Int { return id }\n\
           func download(x: Int) -> Int {\n\
             let d = makeDownload(kind: .request(x))\n\
             return d\n\
           }\n\
           func notify(monitor: AnyObject) {\n\
             monitor.request(id: 1)\n\
           }\n\
         }\n",
    );
    let sw_ol = fx.read(&["Session.swift"], Mode::Outline, None);
    assert!(
        !sw_ol.contains("download(x: Int) -> Int ⋯ -> request"),
        "Swift leading-dot .request(x) must not match Session.request:\n{sw_ol}"
    );
    assert!(
        !sw_ol.contains("notify(monitor: AnyObject) ⋯ -> request"),
        "Swift non-self receiver must not fall back to same-owner method or var property:\n{sw_ol}"
    );
}

#[test]
fn f3_r2_objc_multi_arg_selectors_and_rust_same_file_modules() {
    let fx = Fx::new("objc-and-rust-mods");

    fx.write(
        "App.m",
        "@implementation App\n\
         - (void)helperStep:(int)x withY:(int)y {\n\
           int a = x + y;\n\
           int b = a * 2;\n\
         }\n\
         - (void)onlyNoArg {\n\
           int a = 1;\n\
           int b = 2;\n\
         }\n\
         - (void)mainStep:(id)other {\n\
           [self helperStep:1 withY:2];\n\
           [other onlyNoArg];\n\
         }\n\
         @end\n",
    );
    let objc_ol = fx.read(&["App.m"], Mode::Outline, None);
    assert!(
        objc_ol.contains("mainStep:(id)other ⋯ -> helperStep:withY:"),
        "ObjC multi-arg self call must resolve full selector:\n{objc_ol}"
    );
    assert!(
        !objc_ol.contains("onlyNoArg\n") || !objc_ol.contains("⋯ -> onlyNoArg"),
        "ObjC non-self receiver [other onlyNoArg] must not falsely match App.onlyNoArg:\n{objc_ol}"
    );
    assert!(
        !objc_ol.contains("⋯ -> helperStep:withY:, onlyNoArg"),
        "ObjC non-self receiver leaked into hint list:\n{objc_ol}"
    );

    fx.write(
        "mods.rs",
        "mod alpha {\n\
             pub fn run_task() { let x = 1; let _ = x; }\n\
         }\n\
         mod beta {\n\
             pub fn run_task() { super::alpha::run_task(); }\n\
         }\n",
    );
    let mod_search = fx.search("run_task", Output::Matches, None);
    assert_eq!(
        flow_line(&mod_search),
        Some("flow: beta.run_task -> alpha.run_task"),
        "same-file distinct Rust mods must connect and disambiguate:\n{mod_search}"
    );
}

#[test]
fn r4_hints_never_displace_nested_outline_symbols_or_force_skeleton_degradation() {
    let fx = Fx::new("r4-non-displacement");

    let mut r4_src = String::new();
    for i in 0..6 {
        r4_src.push_str(&format!("def helper_target_{i}():\n    return {i}\n\n"));
    }
    r4_src.push_str("class Alpha:\n");
    for j in 0..4 {
        r4_src.push_str(&format!(
            "    def method_{j}(self):\n        return helper_target_0() + helper_target_1() + helper_target_2() + helper_target_3()\n\n"
        ));
    }
    fx.write("r4.py", &r4_src);

    let full_ol = fx.read(&["r4.py"], Mode::Outline, Some(1000));
    assert!(full_ol.contains("def method_0(self) ⋯ -> helper_target_0"));

    let tight_ol = fx.read(&["r4.py"], Mode::Outline, Some(250));
    for j in 0..4 {
        assert!(
            tight_ol.contains(&format!("def method_{j}(self)")),
            "call hints displaced nested method_{j} at budget=250:\n{tight_ol}"
        );
    }
    assert!(
        !tight_ol.contains("⋯ truncated"),
        "tight outline should not truncate when plain outline fits:\n{tight_ol}"
    );

    let mut deg_src = String::new();
    for i in 0..6 {
        deg_src.push_str(&format!(
            "def helper_fn_{i}(x):\n    a = x + 1\n    b = a + 2\n    c = b + 3\n    return c\n\n"
        ));
    }
    for j in 0..8 {
        deg_src.push_str(&format!(
            "def caller_fn_{j}(x):\n    r0 = helper_fn_0(x)\n    r1 = helper_fn_1(r0)\n    r2 = helper_fn_2(r1)\n    r3 = helper_fn_3(r2)\n    return r3\n\n"
        ));
    }
    fx.write("degrade.py", &deg_src);

    let sk_500 = fx.read(&["degrade.py"], Mode::Skeleton, Some(500));
    assert!(
        sk_500.contains("[skeleton]"),
        "call hints forced degradation from [skeleton] to [outline] at budget=500:\n{sk_500}"
    );
    assert!(
        !sk_500.contains("⋯ truncated"),
        "plain skeleton at budget=500 should fit without truncation:\n{sk_500}"
    );

    let sk_1000 = fx.read(&["degrade.py"], Mode::Skeleton, Some(1000));
    assert!(
        sk_1000.contains("[skeleton]") && sk_1000.contains("⋯ -> helper_fn_0"),
        "skeleton at budget=1000 should retain call hints:\n{sk_1000}"
    );
}

#[test]
fn f6_flat_1_level_dag_fanin_diamond_multilang_tags_and_no_type_nodes() {
    let fx = Fx::new("dag-multiflow");

    fx.write("src/a_cli.rs", "pub fn run_cli() { search_request(); }\n");
    fx.write(
        "src/b_mcp.rs",
        "pub fn handle_mcp() { search_request(); }\n",
    );
    fx.write(
        "src/c_search.rs",
        "pub fn search_request() { enforce_budget(); }\npub fn enforce_budget() {}\n",
    );
    let fanin_out = fx.search(
        "run_cli|handle_mcp|search_request|enforce_budget",
        Output::Matches,
        None,
    );
    assert_eq!(
        flow_line(&fanin_out),
        Some("flow: {run_cli, handle_mcp} -> search_request -> enforce_budget"),
        "fan-in hub must share downstream chain without duplicating it:\n{fanin_out}"
    );

    let dfx = Fx::new("dag-diamond");
    dfx.write(
        "src/dag.rs",
        "pub fn d_root() { d_left(); d_right(); }\n\
         pub fn d_left() { d_join(); }\n\
         pub fn d_right() { d_join(); }\n\
         pub fn d_join() {}\n\
         pub fn f_root() { f_branch(); f_leaf(); }\n\
         pub fn f_branch() { f_deep(); }\n\
         pub fn f_deep() {}\n\
         pub fn f_leaf() {}\n",
    );
    let d_out = dfx.search("d_", Output::Matches, None);
    assert_eq!(
        flow_line(&d_out),
        Some("flow: d_root -> {d_left, d_right} -> d_join")
    );
    let f_out = dfx.search("f_", Output::Matches, None);
    assert_eq!(
        flow_line(&f_out),
        Some("flow: f_root -> f_branch -> f_deep; f_root -> f_leaf")
    );

    let mfx = Fx::new("dag-multilang");
    mfx.write(
        "web/users.ts",
        "export function fetchUsers() { return apiFetch(); }\n\
         export function apiFetch() { return []; }\n",
    );
    mfx.write(
        "srv/users.go",
        "package srv\n\
         func handleListUsers() { queryUsers() }\n\
         func queryUsers() {}\n",
    );
    let single_ts = mfx.search("fetchUsers|apiFetch", Output::Matches, None);
    assert_eq!(
        flow_line(&single_ts),
        Some("flow: fetchUsers -> apiFetch"),
        "single-language query must emit zero family tags:\n{single_ts}"
    );
    let multi = mfx.search(
        "fetchUsers|apiFetch|handleListUsers|queryUsers",
        Output::Matches,
        None,
    );
    assert_eq!(
        flow_line(&multi),
        Some("flow: handleListUsers -> queryUsers (go); fetchUsers -> apiFetch (ts)"),
        "multi-family query must tag each family:\n{multi}"
    );

    let tfx = Fx::new("dag-no-types");
    tfx.write(
        "app.py",
        "class Widget:\n    pass\n\
         WIDGET_LIMIT = 10\n\
         def make_widget():\n    return Widget()\n",
    );
    let type_out = tfx.search("Widget|make_widget|WIDGET_LIMIT", Output::Matches, None);
    assert_eq!(
        flow_line(&type_out),
        None,
        "types/constants must never appear as flow nodes:\n{type_out}"
    );
}

#[test]
fn f6_priority_ranking_prefers_longer_and_overflow_chains_over_short_pairs() {
    let fx = Fx::new("priority-ranking");
    fx.write(
        "src/00_short.rs",
        "pub fn flow_short_a() { flow_short_b(); }\npub fn flow_short_b() {}\n",
    );
    for i in 1..=10 {
        let mut pad = String::new();
        for j in 0..16 {
            pad.push_str(&format!(
                "pub fn flow_pad_{i}_{j}() {{ let _ = \"flow_padding_{i}_{j}\"; }}\n"
            ));
        }
        fx.write(&format!("src/{i:02}_pad.rs"), &pad);
    }
    fx.write("src/90_a.rs", "pub fn flow_deep_1() { flow_deep_2(); }\n");
    fx.write("src/91_b.rs", "pub fn flow_deep_2() { flow_deep_3(); }\n");
    fx.write("src/92_c.rs", "pub fn flow_deep_3() { flow_deep_4(); }\n");
    fx.write("src/93_d.rs", "pub fn flow_deep_4() {}\n");

    let out = fx.search("flow_", Output::Matches, Some(250));
    let fl = flow_line(&out).expect("overflow search must emit flow:");
    assert!(
        fl.starts_with("flow: flow_deep_1 -> flow_deep_2 -> flow_deep_3 -> flow_deep_4"),
        "deep cross-file overflow chain must rank ahead of short single-file pair:\n{fl}"
    );
}

#[test]
fn f3_r2_bash_hyphens_substitutions_cross_file_and_path_rejection() {
    let fx = Fx::new("bash-flows");
    fx.write(
        "scripts/lib.sh",
        "#!/usr/bin/env bash\n\
         say-msg() {\n  printf '%s\\n' \"$*\" >&2\n}\n\
         die-err() {\n  say-msg \"$*\"\n  exit 1\n}\n\
         sha256_of() {\n  echo deadbeef\n}\n",
    );
    fx.write(
        "scripts/deploy.sh",
        "#!/usr/bin/env bash\n\
         source scripts/lib.sh\n\
         deploy-app() {\n  got=\"$(sha256_of pkg.tar.gz)\"\n  [ -n \"$got\" ] || die-err \"missing\"\n}\n\
         path_only() {\n  ./say-msg\n  /usr/bin/sha256_of\n  echo die-err\n}\n\
         db:connect() {\n  echo ok\n}\n\
         db:migrate() {\n  db:connect\n}\n\
         pkg.init() {\n  echo init\n}\n\
         pkg.run() {\n  pkg.init\n}\n",
    );

    let out = fx.search(
        "say-msg|die-err|sha256_of|deploy-app|path_only",
        Output::Matches,
        None,
    );
    let fl = flow_line(&out).expect("bash cross-file flow");
    assert_eq!(
        fl, "flow: deploy-app -> die-err -> say-msg; deploy-app -> sha256_of",
        "unexpected bash flow:\n{out}"
    );
    assert!(
        !fl.contains("path_only"),
        "path/echo mentions must never emit false bash flow:\n{fl}"
    );

    let colon_out = fx.search("db:", Output::Matches, None);
    assert_eq!(
        flow_line(&colon_out),
        Some("flow: db:migrate -> db:connect"),
        "bash colon-namespaced functions must tag [def] and emit flow:\n{colon_out}"
    );
    let dot_out = fx.search(r"pkg\.", Output::Matches, None);
    assert_eq!(
        flow_line(&dot_out),
        Some("flow: pkg.run -> pkg.init"),
        "bash dot-namespaced functions must emit flow:\n{dot_out}"
    );

    let ol = fx.read(&["scripts/lib.sh"], Mode::Outline, None);
    assert!(
        ol.contains("die-err() ⋯ -> say-msg"),
        "bash outline call hint missing:\n{ol}"
    );
    let ol_deploy = fx.read(&["scripts/deploy.sh"], Mode::Outline, None);
    assert!(
        ol_deploy.contains("db:migrate() ⋯ -> db:connect"),
        "bash colon outline call hint missing:\n{ol_deploy}"
    );
}

#[test]
fn f3_f6_ruby_php_delimiters_and_tight_budget_multilang_invariants() {
    let rb = Fx::new("ruby-pred-bang");
    rb.write(
        "val.rb",
        "class Validator\n\
           def run(x)\n\
             return unless valid?\n\
             save!(x)\n\
           end\n\
           def check(x)\n\
             self.valid?(x)\n\
           end\n\
           def valid?(x = 1)\n\
             x > 0\n\
           end\n\
           def save!(x)\n\
             x\n\
           end\n\
         end\n",
    );
    let rb_out = rb.search("run|check|valid\\?|save!", Output::Matches, None);
    let rb_fl = flow_line(&rb_out).expect("ruby ?/! flow");
    assert!(
        rb_fl.contains("valid?") && rb_fl.contains("save!"),
        "ruby ?/! methods missing from flow:\n{rb_out}"
    );
    let rb_ol = rb.read(&["val.rb"], Mode::Outline, None);
    assert!(
        rb_ol.contains("def run(x) ⋯ -> valid?, save!")
            && rb_ol.contains("def check(x) ⋯ -> valid?"),
        "ruby ?/! outline call hints missing:\n{rb_ol}"
    );

    let php = Fx::new("php-nullsafe");
    php.write(
        "svc.php",
        "<?php\nclass Svc {\n  public function get() { return 1; }\n  public function fetch() { return $this?->get(); }\n}\n",
    );
    let php_out = php.search("get|fetch", Output::Matches, None);
    assert_eq!(flow_line(&php_out), Some("flow: fetch -> get"));
    let php_ol = php.read(&["svc.php"], Mode::Outline, None);
    assert!(
        php_ol.contains("public function fetch() ⋯ -> get"),
        "php nullsafe outline hint missing:\n{php_ol}"
    );

    let delim = Fx::new("delim-paths");
    delim.write(
        "routes/{id}/handler.ts",
        "export function handle() { return 1; }\n",
    );
    delim.write(
        "routes/list/handler.ts",
        "export function handle() { return 2; }\n",
    );
    delim.write(
        "routes/{id}/entry.ts",
        "export function dispatch_id() { return handle(); }\n",
    );
    let id_out = delim.search("dispatch_id|handle", Output::Matches, None);
    let id_fl = flow_line(&id_out).expect("Next.js {id} route flow");
    assert!(
        !id_fl.contains('{') && !id_fl.contains('}'),
        "route braces must be sanitized to avoid corrupting flat grammar:\n{id_fl}"
    );

    let comma = Fx::new("comma-path");
    comma.write("a, b/mod.rs", "pub fn step() {}\n");
    comma.write("c/mod.rs", "pub fn step() {}\n");
    comma.write("a, b/entry.rs", "pub fn run_step() { step(); }\n");
    let comma_out = comma.search("run_step|step", Output::Matches, None);
    let comma_fl = flow_line(&comma_out).expect("comma path flow");
    assert!(
        !comma_fl.contains(','),
        "comma in file path must be sanitized to prevent fabricated fan-out:\n{comma_fl}"
    );

    let cpp = Fx::new("cpp-op-arrow");
    cpp.write(
        "ptr.cpp",
        "struct Ptr {\n  int* operator->() { return raw_ptr(); }\n  int* helper_fn() { return raw_ptr(); }\n  int* raw_ptr() { return nullptr; }\n};\n",
    );
    let cpp_out = cpp.search("operator|helper_fn|raw_ptr", Output::Matches, None);
    let cpp_fl = flow_line(&cpp_out).expect("C++ operator-> fanin flow");
    assert_eq!(cpp_fl, "flow: {operator~>, helper_fn} -> raw_ptr");

    let ts_ns = Fx::new("ts-class-ns");
    ts_ns.write(
        "app.ts",
        "class Helper {\n  run() { return 1; }\n}\n\
         namespace Helper {\n  export function run() { return new Helper().run(); }\n}\n\
         export function run() { return Helper.run(); }\n",
    );
    let ts_out = ts_ns.search("run", Output::Matches, None);
    let ts_fl = flow_line(&ts_out).expect("TS class+namespace flow");
    assert_eq!(
        ts_fl, "flow: {app.ts#mod:Helper.run, app.run} -> app.ts#Helper.run",
        "same-file class/namespace collision must disambiguate cleanly without dropping edge:\n{ts_fl}"
    );

    let ml = Fx::new("tight-multilang");
    ml.write(
        "a.rs",
        "pub fn rust_entry_handler_fn() { rust_step_fn(); }\npub fn rust_step_fn() {}\n",
    );
    ml.write(
        "b.py",
        "def python_entry_handler_fn():\n    return python_step_fn()\ndef python_step_fn():\n    return 1\n",
    );
    for budget in [150usize, 180, 200, 205, 210, 220, 250, 300] {
        let out = ml.search("entry_handler_fn|step_fn", Output::Matches, Some(budget));
        let Some(fl) = flow_line(&out) else { continue };
        let has_rs = fl.contains("rust_entry_handler_fn");
        let has_py = fl.contains("python_entry_handler_fn");
        if has_rs && has_py {
            assert!(
                fl.contains(" (rs)") && fl.contains(" (py)"),
                "mixed-family flow at budget={budget} must tag every family:\n{fl}"
            );
        } else {
            assert!(
                !fl.contains(" (rs)") && !fl.contains(" (py)"),
                "single-family flow at budget={budget} must not emit tags:\n{fl}"
            );
        }
    }

    let fb = Fx::new("oversized-primary-fallback");
    fb.write(
        "a.rs",
        "pub fn very_long_primary_entrypoint_handler_service_alpha() { very_long_primary_downstream_repository_service_beta(); }\n\
         pub fn very_long_primary_downstream_repository_service_beta() {}\n",
    );
    fb.write(
        "b.rs",
        "pub fn very_short_a() { very_short_b(); }\npub fn very_short_b() {}\n",
    );
    let fb_out = fb.search("very_", Output::Matches, Some(150));
    assert_eq!(
        flow_line(&fb_out),
        Some("flow: very_short_a -> very_short_b; +1"),
        "must skip unshrinkable oversized primary to shorter fitting segment:\n{fb_out}"
    );
}

#[test]
fn wave_2_4_asciidoc_scopes_dedup_debug_and_doc_comments_integration() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let fx = Fx::new("wave-2-4-interop");

    fx.write(
        "guide.adoc",
        "= Architecture Guide\n\n== Dispatch\nSee dispatch_alpha() calling dispatch_beta().\n\n== Sink\nCalls dispatch_beta().\n",
    );
    let adoc_search = fx.search("dispatch_", Output::Matches, None);
    assert_eq!(flow_line(&adoc_search), None, "{adoc_search}");
    let adoc_ol = fx.read(&["guide.adoc"], Mode::Outline, None);
    assert!(!adoc_ol.contains("-> "), "{adoc_ol}");
    let adoc_sk = fx.read(&["guide.adoc"], Mode::Skeleton, None);
    assert!(!adoc_sk.contains("-> "), "{adoc_sk}");

    fx.write(
        "doc_compact.rs",
        "/// Validates input before delegating to helper_step.\n\
         /// Extra detail line that compact_skeleton elides.\n\
         /// Another prose line that compact_skeleton elides.\n\
         pub fn run_validated(x: i32) -> i32 {\n\
             let a = x + 1;\n\
             let b = helper_step(a);\n\
             let c = b * 2;\n\
             c\n\
         }\n\
         pub fn helper_step(v: i32) -> i32 {\n\
             let k = v + 1;\n\
             let m = k * 3;\n\
             m\n\
         }\n",
    );
    let e = fx.engine();
    let doc_src = e.load_text(&fx.dir.join("doc_compact.rs")).unwrap();
    let doc_ol = e.outline(&doc_src).unwrap();
    let doc_calls = speedread::flow::same_file_call_hints(&doc_src, &doc_ol, None);
    let last = doc_src.line_count() - 1;
    let compact = render::compact_skeleton_with_annotations(
        &doc_src,
        &doc_ol,
        0,
        last,
        true,
        &doc_calls,
        render::AnnotationStyle::Calls,
    );
    assert!(
        compact.contains("/// Validates input before delegating to helper_step."),
        "Wave 2C first-line doc summary must survive alongside call hints:\n{compact}"
    );
    assert!(
        compact.contains("⋯ -> helper_step"),
        "call hint must still render in compact_skeleton:\n{compact}"
    );

    fx.write(
        "gen.go",
        "// Code generated by protoc. DO NOT EDIT.\n\
         package proto\n\n\
         func BuildPacket(x int) int {\n\
             a := x + 1\n\
             return encodeInner(a)\n\
         }\n\n\
         func encodeInner(v int) int {\n\
             return v * 2\n\
         }\n",
    );
    let gen_ol = fx.read(&["gen.go"], Mode::Outline, None);
    assert!(gen_ol.contains(", generated)"), "{gen_ol}");
    assert!(gen_ol.contains("⋯ -> encodeInner"), "{gen_ol}");
    let gen_full = fx.read(&["gen.go"], Mode::Full, None);
    assert!(gen_full.contains(", generated)"), "{gen_full}");
    assert!(!gen_full.contains("⋯ ->"), "{gen_full}");

    fx.write(
        "scoped.rs",
        "pub fn scope_top(flag: bool) -> i32 {\n\
             let base = 1;\n\
             let extra = base + 2;\n\
             if flag {\n\
                 let next = extra + 3;\n\
                 scope_leaf() + next\n\
             } else {\n\
                 extra\n\
             }\n\
         }\n\
         pub fn scope_leaf() -> i32 {\n\
             42\n\
         }\n",
    );
    let scope_out = fx.search("scope_", Output::Scopes, None);
    assert_eq!(
        flow_line(&scope_out),
        Some("flow: scope_top -> scope_leaf"),
        "{scope_out}"
    );
    assert!(scope_out.contains("if flag"), "{scope_out}");

    let debug_res = Command::new(env!("CARGO_BIN_EXE_speedread"))
        .args([
            "--root",
            fx.dir.to_str().unwrap(),
            "search",
            "scope_",
            "--output",
            "scopes",
        ])
        .env("SPEEDREAD_SEARCH_DEBUG", "1")
        .output()
        .expect("run speedread search debug");
    assert!(debug_res.status.success());
    let debug_stdout = String::from_utf8(debug_res.stdout).unwrap();
    let debug_stderr = String::from_utf8(debug_res.stderr).unwrap();
    assert_eq!(
        flow_line(&debug_stdout),
        Some("flow: scope_top -> scope_leaf")
    );
    let diag_json: serde_json::Value =
        serde_json::from_str(debug_stderr.trim()).expect("valid SearchDiag JSONL");
    assert_eq!(diag_json["output"], "scopes");

    let mut child = Command::new(env!("CARGO_BIN_EXE_speedread"))
        .args(["--root", fx.dir.to_str().unwrap(), "mcp"])
        .env("SPEEDREAD_DEDUP", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn speedread mcp with dedup");
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    fn rpc(
        stdin: &mut impl Write,
        reader: &mut impl BufRead,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        let msg =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    let _ = rpc(
        &mut stdin,
        &mut reader,
        1,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "dedup-test", "version": "0.1"}
        }),
    );
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    stdin.flush().unwrap();

    let search_resp = rpc(
        &mut stdin,
        &mut reader,
        2,
        "tools/call",
        serde_json::json!({
            "name": "search",
            "arguments": {"pattern": "scope_", "output": "symbols"}
        }),
    );
    let search_txt = search_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert_eq!(
        flow_line(search_txt),
        Some("flow: scope_top -> scope_leaf"),
        "{search_txt}"
    );
    assert!(
        search_txt.contains("[full]: complete symbol bodies shown"),
        "{search_txt}"
    );

    let second_search = rpc(
        &mut stdin,
        &mut reader,
        3,
        "tools/call",
        serde_json::json!({
            "name": "search",
            "arguments": {"pattern": "scope_", "output": "symbols"}
        }),
    );
    let second_txt = second_search["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        second_txt.contains("Already sent in this session"),
        "SPEEDREAD_DEDUP=1 must recognize symbol range sent after flow: line:\n{second_txt}"
    );

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn r3_compact_monotonicity_with_touching_comments_and_call_hints() {
    let fx = Fx::new("r3-compact-touch");
    fx.write(
        "touch.py",
        concat!(
            "def caller_short():\n",
            "    a = 1\n",
            "    b = 2\n",
            "    return a + b\n",
            "# end\n\n",
            "def caller_with_long_comment():\n",
            "    a = 1\n",
            "    b = 2\n",
            "    return a + b\n",
            "# A deliberately longer standalone comment right below the body that saves plenty of bytes\n",
        ),
    );
    let e = fx.engine();
    let src = e.load_text(&fx.dir.join("touch.py")).unwrap();
    let ol = e.outline(&src).unwrap();
    let long_target = "ExtremelyLongDisambiguatedOwner.helper_fn";
    let calls = vec![
        (2u32, long_target.to_string()),
        (8u32, long_target.to_string()),
    ];
    let last = src.line_count() - 1;

    for numbers in [true, false] {
        let mut full = String::new();
        render::push_lines(
            &mut full,
            &src,
            0,
            last,
            numbers,
            render::MAX_LINE,
            usize::MAX,
        );
        let sk = render::skeleton_with_annotations(
            &src,
            &ol,
            0,
            last,
            numbers,
            &calls,
            render::AnnotationStyle::Calls,
        );
        let compact = render::compact_skeleton_with_annotations(
            &src,
            &ol,
            0,
            last,
            numbers,
            &calls,
            render::AnnotationStyle::Calls,
        );
        assert!(
            sk.len() <= full.len(),
            "numbers={numbers}: skeleton ({}) > full ({})\n{sk}",
            sk.len(),
            full.len()
        );
        assert!(
            compact.len() <= sk.len(),
            "numbers={numbers}: compact ({}) > skeleton ({})\n=== skeleton ===\n{sk}\n=== compact ===\n{compact}",
            compact.len(),
            sk.len()
        );
        assert!(
            compact.contains(&format!("⋯ -> {long_target}")),
            "numbers={numbers}: range with long comment savings must retain call hint:\n{compact}"
        );
    }
}

#[test]
fn r4_degrade_non_skip_and_multi_item_batch_hint_dropping() {
    let fx = Fx::new("r4-batch-hints");
    let make_py = |tag: &str| {
        let mut s = String::new();
        for i in 0..5 {
            s.push_str(&format!(
                "def {tag}_helper_target_{i}(x):\n    a = x + 1\n    b = a + 2\n    c = b + 3\n    return c\n\n"
            ));
        }
        for j in 0..6 {
            s.push_str(&format!(
                "def {tag}_caller_{j}(x):\n    r0 = {tag}_helper_target_0(x)\n    r1 = {tag}_helper_target_1(r0)\n    r2 = {tag}_helper_target_2(r1)\n    r3 = {tag}_helper_target_3(r2)\n    return r3\n\n"
            ));
        }
        s
    };
    fx.write("a.py", &make_py("alpha"));
    fx.write("b.py", &make_py("beta"));

    let e = fx.engine();
    let src_a = e.load_text(&fx.dir.join("a.py")).unwrap();
    let src_b = e.load_text(&fx.dir.join("b.py")).unwrap();
    let ol_a = e.outline(&src_a).unwrap();
    let ol_b = e.outline(&src_b).unwrap();
    let calls_a = speedread::flow::same_file_call_hints(&src_a, &ol_a, None);
    let calls_b = speedread::flow::same_file_call_hints(&src_b, &ol_b, None);
    let plain_a = render::skeleton(&src_a, &ol_a, 0, src_a.line_count() - 1, true);
    let plain_b = render::skeleton(&src_b, &ol_b, 0, src_b.line_count() - 1, true);
    let hint_a = render::skeleton_with_annotations(
        &src_a,
        &ol_a,
        0,
        src_a.line_count() - 1,
        true,
        &calls_a,
        render::AnnotationStyle::Calls,
    );
    let hint_b = render::skeleton_with_annotations(
        &src_b,
        &ol_b,
        0,
        src_b.line_count() - 1,
        true,
        &calls_b,
        render::AnnotationStyle::Calls,
    );
    let bpt_a = e.bpt_for(&src_a, true);
    let bpt_b = e.bpt_for(&src_b, true);
    let plain_tok_a = ((100 + plain_a.len()) as f32 / bpt_a).ceil() as usize;
    let plain_tok_b = ((100 + plain_b.len()) as f32 / bpt_b).ceil() as usize;
    let hint_tok_a = ((100 + hint_a.len()) as f32 / bpt_a).ceil() as usize;
    let hint_tok_b = ((100 + hint_b.len()) as f32 / bpt_b).ceil() as usize;
    assert!(hint_tok_a > plain_tok_a && hint_tok_b > plain_tok_b);

    let single_drop_min = (plain_tok_a + hint_tok_b).min(hint_tok_a + plain_tok_b);
    let tight_batch_budget = plain_tok_a + plain_tok_b + 2;
    assert!(
        tight_batch_budget < single_drop_min,
        "test setup requires multi-item drop: tight={tight_batch_budget}, single_drop_min={single_drop_min}"
    );
    let batch_out = fx.read(&["a.py", "b.py"], Mode::Skeleton, Some(tight_batch_budget));
    assert_eq!(
        batch_out.matches("[skeleton]").count(),
        3,
        "both files (plus legend) must stay [skeleton] by dropping hints across both:\n{batch_out}"
    );
    assert!(
        !batch_out.contains("[outline]"),
        "multi-item hint drop must prevent degrading either file to [outline]:\n{batch_out}"
    );

    let fx2 = Fx::new("r4-degrade-skip");
    let mut skip_src = String::from(concat!(
        "def h_one(x):\n",
        "    return x\n",
        "def h_two(x):\n",
        "    return x\n",
        "def h_three(x):\n",
        "    return x\n",
        "def h_four(x):\n",
        "    return x\n",
    ));
    for c in 0..170 {
        skip_src.push_str(&format!(
            "TABLE_ENTRY_{c:03} = \"constant_config_value_{c:03}_padding\"\n"
        ));
    }
    for j in 0..16 {
        skip_src.push_str(&format!(
            concat!(
                "def fn_long_signature_wrapper_case_{j:02}(first_param_name, second_param_name, third_param_name):\n",
                "    u = h_one(first_param_name)\n",
                "    v = h_two(u) + h_three(second_param_name)\n",
                "    return h_four(v)\n",
            ),
            j = j
        ));
    }
    fx2.write("skip.py", &skip_src);
    let e2 = fx2.engine();
    let s2 = e2.load_text(&fx2.dir.join("skip.py")).unwrap();
    let o2 = e2.outline(&s2).unwrap();
    let c2 = speedread::flow::same_file_call_hints(&s2, &o2, None);
    let mut full2 = String::new();
    render::push_lines(
        &mut full2,
        &s2,
        0,
        s2.line_count() - 1,
        true,
        render::MAX_LINE,
        usize::MAX,
    );
    let plain_sk2 = render::skeleton(&s2, &o2, 0, s2.line_count() - 1, true);
    let hint_sk2 = render::skeleton_with_annotations(
        &s2,
        &o2,
        0,
        s2.line_count() - 1,
        true,
        &c2,
        render::AnnotationStyle::Calls,
    );
    let full_cost = 100 + full2.len();
    let plain_cost = 100 + plain_sk2.len();
    let hint_cost = 100 + hint_sk2.len();
    assert!(
        plain_cost * 10 < full_cost * 9 && hint_cost * 10 >= full_cost * 9,
        "fixture must straddle the 90% degrade threshold: plain={plain_cost} hint={hint_cost} full={full_cost}"
    );
    let bpt2 = e2.bpt_for(&s2, true);
    let plain_sk_toks = (plain_cost as f32 / bpt2).ceil() as usize;
    let full_toks = (full_cost as f32 / bpt2).ceil() as usize;
    let mid_budget = plain_sk_toks.midpoint(full_toks);
    let auto_out = fx2.read(&["skip.py"], Mode::Auto, Some(mid_budget));
    assert!(
        auto_out.contains("[skeleton]"),
        "hints must drop at degrade 90% gate rather than skipping [skeleton] to [outline]:\n{auto_out}"
    );
    assert!(!auto_out.contains("[outline]"), "{auto_out}");
}

#[test]
fn search_flow_never_displaces_final_file_symbols_or_all_hits() {
    let fx = Fx::new("flow-no-displace-2file");
    let mut alpha_src = String::from(
        "pub fn alpha_dispatch_entry_step(input_value: usize) -> usize {\n\
             let first = input_value + 1;\n\
             beta_downstream_sink_step(first)\n\
         }\n",
    );
    for i in 0..5 {
        alpha_src.push_str(&format!(
            "pub fn alpha_pad_{i}(x: usize) -> usize {{ let _ = alpha_dispatch_entry_step(x); x + {i} }}\n"
        ));
    }
    let mut beta_src = String::from(
        "pub fn beta_downstream_sink_step(value: usize) -> usize {\n\
             value * 2\n\
         }\n",
    );
    for i in 0..5 {
        beta_src.push_str(&format!(
            "pub fn beta_pad_{i}(x: usize) -> usize {{ let _ = beta_downstream_sink_step(x); x + {i} }}\n"
        ));
    }
    fx.write("src/alpha_dispatcher_module.rs", &alpha_src);
    fx.write("src/beta_downstream_module.rs", &beta_src);
    let wide = fx.search(
        "alpha_dispatch_entry_step|beta_downstream_sink_step",
        Output::Matches,
        Some(4000),
    );
    let fl = flow_line(&wide).expect("expected flow line").to_string();
    assert_eq!(
        fl,
        "flow: alpha_dispatch_entry_step -> beta_downstream_sink_step"
    );
    let e = fx.engine();
    let no_flow_wide = wide.replace(&format!("{fl}\n"), "");
    let need_no_flow = e
        .estimate(no_flow_wide.as_bytes())
        .max(e.tokens(no_flow_wide.len()));
    let need_with_flow = e.estimate(wide.as_bytes()).max(e.tokens(wide.len()));
    assert!(
        need_no_flow >= 200 && need_with_flow > need_no_flow + 4,
        "setup: need_no_flow={need_no_flow}, need_with_flow={need_with_flow}"
    );
    let boundary_budget = need_no_flow + 3;
    assert!(boundary_budget < need_with_flow);
    let tight = fx.search(
        "alpha_dispatch_entry_step|beta_downstream_sink_step",
        Output::Matches,
        Some(boundary_budget),
    );
    assert!(
        tight.contains("==> src/alpha_dispatcher_module.rs")
            && tight.contains("==> src/beta_downstream_module.rs"),
        "flow: must drop rather than pushing final file into overflow (budget={boundary_budget}):\n{tight}"
    );
    assert!(
        !tight.contains("more file"),
        "expected zero overflow when both files fit without flow::\n{tight}"
    );

    let fx_sym = Fx::new("flow-no-window-sym");
    let mut single_src =
        String::from("pub fn sym_entry_long_pipeline_runner(x: usize) -> usize {\n");
    for i in 0..10 {
        single_src.push_str(&format!(
            "    let step_{i} = x.wrapping_add({i} * 17) ^ 0x55aa;\n"
        ));
    }
    single_src.push_str("    sym_helper_long_pipeline_sink(step_9)\n}\n");
    single_src.push_str("pub fn sym_helper_long_pipeline_sink(v: usize) -> usize {\n");
    for i in 0..8 {
        single_src.push_str(&format!(
            "    let acc_{i} = v.wrapping_mul({i} + 3) + 11;\n"
        ));
    }
    single_src.push_str("    let final_marker = acc_7 + 99;\n    final_marker\n}\n");
    fx_sym.write("src/single.rs", &single_src);
    let wide_sym = fx_sym.search("sym_.*long_pipeline", Output::Symbols, Some(4000));
    let sym_fl = flow_line(&wide_sym)
        .expect("expected symbol flow")
        .to_string();
    assert_eq!(
        sym_fl,
        "flow: sym_entry_long_pipeline_runner -> sym_helper_long_pipeline_sink"
    );
    let e_sym = fx_sym.engine();
    let body_only = wide_sym
        .lines()
        .filter(|l| !l.starts_with("[full]:"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let without_flow = body_only.replace(&format!("{sym_fl}\n"), "");
    let sym_need_no_flow = e_sym
        .estimate(without_flow.as_bytes())
        .max(e_sym.tokens(without_flow.len()));
    let sym_need_with_flow = e_sym
        .estimate(body_only.as_bytes())
        .max(e_sym.tokens(body_only.len()));
    assert!(
        sym_need_no_flow >= 200 && sym_need_with_flow > sym_need_no_flow + 4,
        "setup: sym_need_no_flow={sym_need_no_flow}, sym_need_with_flow={sym_need_with_flow}"
    );
    let sym_boundary = sym_need_no_flow + 3;
    assert!(sym_boundary < sym_need_with_flow);
    let tight_sym = fx_sym.search("sym_.*long_pipeline", Output::Symbols, Some(sym_boundary));
    assert!(
        tight_sym.contains("let final_marker = acc_7 + 99;"),
        "complete symbol body must not be windowed because of flow: (budget={sym_boundary}):\n{tight_sym}"
    );
    assert!(
        !tight_sym.contains("⋯ truncated"),
        "single-file symbols must not truncate when fitting without flow::\n{tight_sym}"
    );

    let fx_starve = Fx::new("flow-no-starve");
    fx_starve.write(
        "very/deeply/nested/workspace/directory/alpha_entry_handler_service.rs",
        "pub fn starve_entry_alpha_long_name() { starve_sink_beta_long_name(); }\n",
    );
    for i in 1..=10 {
        fx_starve.write(
            &format!("very/deeply/nested/workspace/directory/pad_{i:02}_module_file.rs"),
            &format!("pub fn pad_{i:02}() {{ let _ = \"starve_noise_{i}\"; }}\n"),
        );
    }
    fx_starve.write(
        "very/deeply/nested/workspace/directory/beta_sink_handler_service.rs",
        "pub fn starve_sink_beta_long_name() {}\n",
    );
    for budget in [200usize, 220, 250] {
        let out = fx_starve.search("starve_", Output::Matches, Some(budget));
        if flow_line(&out).is_some() {
            assert!(
                out.contains("\n==> "),
                "budget={budget}: flow: must never survive while starving all search hits:\n{out}"
            );
        }
    }
}

#[test]
fn search_flow_never_triggers_single_file_hit_elision_or_fit_text_truncation() {
    let fx = Fx::new("flow-no-intra-elision");
    let mut src = String::from(
        "pub fn elide_alpha_entry_handler() -> usize {\n\
             elide_beta_downstream_sink()\n\
         }\n\
         pub fn elide_beta_downstream_sink() -> usize {\n\
             let x = 1;\n\
             x\n\
         }\n",
    );
    for i in 0..8 {
        src.push_str(&format!(
            "pub fn elide_caller_{i}(v: usize) -> usize {{ let _ = elide_alpha_entry_handler(); v + {i} }}\n"
        ));
    }
    fx.write("src/elide.rs", &src);
    let wide = fx.search(
        "elide_alpha_entry_handler|elide_beta_downstream_sink",
        Output::Matches,
        Some(4000),
    );
    let fl = flow_line(&wide).expect("expected flow line").to_string();
    assert_eq!(
        fl,
        "flow: elide_alpha_entry_handler -> elide_beta_downstream_sink"
    );
    let e = fx.engine();
    let no_flow = wide.replace(&format!("{fl}\n"), "");
    let need_no_flow = e.estimate(no_flow.as_bytes());
    let need_with_flow = e.estimate(wide.as_bytes());
    assert!(
        need_with_flow > need_no_flow,
        "setup: need_no_flow={need_no_flow}, need_with_flow={need_with_flow}"
    );
    for budget in 200..=320 {
        let out = fx.search(
            "elide_alpha_entry_handler|elide_beta_downstream_sink",
            Output::Matches,
            Some(budget),
        );
        let limit = budget + budget / 20;
        if need_no_flow <= limit && need_with_flow > limit {
            assert!(
                !out.contains("⋯ truncated"),
                "budget={budget}: flow: must drop rather than triggering fit_text_kept truncation:\n{out}"
            );
            assert!(
                !out.contains("more in this file"),
                "budget={budget}: flow: must drop rather than eliding hits in the final file:\n{out}"
            );
        }
        if flow_line(&out).is_some() {
            assert!(
                out.contains("\n==> "),
                "budget={budget}: flow: must never survive while fit_text_kept drops all hits:\n{out}"
            );
        }
    }

    let fx_elide = Fx::new("flow-final-file-hit-budget");
    let mut big = String::from(
        "pub fn hitcap_entry_long_dispatcher_fn() -> usize {\n\
             hitcap_sink_long_downstream_fn()\n\
         }\n\
         pub fn hitcap_sink_long_downstream_fn() -> usize { 1 }\n",
    );
    for i in 0..14 {
        big.push_str(&format!(
            "pub fn hitcap_use_{i:02}(arg_val: usize) -> usize {{ let out = hitcap_entry_long_dispatcher_fn() + arg_val + {i}; out }}\n"
        ));
    }
    fx_elide.write("src/hitcap.rs", &big);
    let wide_h = fx_elide.search(
        "hitcap_entry_long_dispatcher_fn|hitcap_sink_long_downstream_fn",
        Output::Matches,
        Some(4000),
    );
    assert!(flow_line(&wide_h).is_some());
    let e_h = fx_elide.engine();
    let fl_h = flow_line(&wide_h).unwrap().to_string();
    let no_flow_h = wide_h.replace(&format!("{fl_h}\n"), "");
    let preamble_h = wide_h.lines().next().unwrap();
    let body_no_flow = wide_h.lines().skip(2).collect::<Vec<_>>().join("\n") + "\n";
    let tok_no_flow = e_h.estimate(no_flow_h.as_bytes());
    let tok_with_flow = e_h.estimate(wide_h.as_bytes());
    let mut tested_trunc_boundary = false;
    let mut tested_elide_boundary = false;
    let scan_end = (tok_with_flow + 120).max(e_h.tokens(wide_h.len()) + 120);
    for budget in 200..=scan_end {
        let max_bytes = e_h.bytes_for(budget);
        let pre_bytes = preamble_h.len() + 1;
        let pre_toks = e_h.estimate(format!("{preamble_h}\n").as_bytes());
        let with_bytes = pre_bytes + fl_h.len() + 1;
        let with_toks = e_h.estimate(format!("{preamble_h}\n{fl_h}\n").as_bytes());
        let no_flow_fits_file = body_no_flow.len()
            <= max_bytes
                .saturating_sub(pre_bytes)
                .saturating_sub(96)
                .max(240)
            && e_h.estimate(body_no_flow.as_bytes())
                <= budget.saturating_sub(pre_toks).saturating_sub(64).max(60)
            && no_flow_h.len() <= max_bytes
            && tok_no_flow <= budget;
        let with_flow_elides_file = body_no_flow.len()
            > max_bytes
                .saturating_sub(with_bytes)
                .saturating_sub(96)
                .max(240)
            || e_h.estimate(body_no_flow.as_bytes())
                > budget.saturating_sub(with_toks).saturating_sub(64).max(60);
        let at_elide_boundary = no_flow_fits_file && with_flow_elides_file;
        let at_trunc_boundary =
            budget + budget / 20 >= tok_no_flow && budget + budget / 20 < tok_with_flow;
        if !at_elide_boundary && !at_trunc_boundary {
            continue;
        }
        let out = fx_elide.search(
            "hitcap_entry_long_dispatcher_fn|hitcap_sink_long_downstream_fn",
            Output::Matches,
            Some(budget),
        );
        if at_elide_boundary {
            tested_elide_boundary = true;
            assert!(
                !out.contains("more in this file"),
                "budget={budget}: flow: caused intra-file hit elision when all hits fit without flow::\n{out}"
            );
            assert!(
                out.contains("hitcap_use_13"),
                "budget={budget}: final hit must not be elided when fitting without flow::\n{out}"
            );
        }
        if at_trunc_boundary {
            tested_trunc_boundary = true;
            assert!(
                !out.contains("⋯ truncated"),
                "budget={budget}: flow: caused fit_text_kept truncation on fitting non-overflow file:\n{out}"
            );
        }
    }
    assert!(
        tested_elide_boundary,
        "expected boundary budget where flow: would elide final-file hits"
    );
    assert!(
        tested_trunc_boundary,
        "expected boundary budget where no_flow <= limit < with_flow (tok_no_flow={tok_no_flow}, tok_with_flow={tok_with_flow})"
    );
}

#[test]
fn read_post_fit_drops_code_call_hints_before_enforce_budget_truncates() {
    let fx = Fx::new("r4-post-fit-enforce-budget");
    let prose = "    // documentation prose describing straightforward sequential execution in plain english words\n";
    let mut src = String::new();
    for i in 0..8 {
        src.push_str(&format!(
            "pub fn h_{i}(x: i32) -> i32 {{\n{prose}{prose}{prose}    x + {i}\n}}\n"
        ));
    }
    for j in 0..16 {
        let a = j % 8;
        let b = (j + 1) % 8;
        let c = (j + 2) % 8;
        src.push_str(&format!(
            "pub fn fn_{j:02}(x: i32) -> i32 {{\n{prose}{prose}{prose}    h_{a}(x) + h_{b}(x) + h_{c}(x)\n}}\n"
        ));
    }
    fx.write("src/postfit.rs", &src);
    let e = fx.engine();
    let s = e.load_text(&fx.dir.join("src/postfit.rs")).unwrap();
    let o = e.outline(&s).unwrap();
    let plain_ol = speedread::render::outline_text(&o, 0, s.line_count() - 1, None);
    let wide = fx.read(&["src/postfit.rs"], Mode::Outline, Some(8000));
    let wide_plain = {
        let mut lines = wide.lines();
        let hdr = lines.next().unwrap();
        let footer = lines.last().unwrap();
        format!("{hdr}\n{plain_ol}{footer}\n")
    };
    let est_hint = e.estimate(wide.as_bytes());
    let est_plain = e.estimate(wide_plain.as_bytes());
    assert!(
        est_hint > est_plain + 25,
        "setup: est_plain={est_plain}, est_hint={est_hint}"
    );
    let mut hit_postfit_window = false;
    for budget in 200..=est_hint {
        let limit = speedread::engine::budget_limit(budget);
        if est_plain <= limit && est_hint > limit {
            hit_postfit_window = true;
            let out = fx.read(&["src/postfit.rs"], Mode::Outline, Some(budget));
            assert!(
                !out.contains("⋯ truncated: dense content"),
                "budget={budget}: call hints must drop before finish_read_dedup truncates lines:\n{out}"
            );
            assert!(
                out.contains("pub fn fn_15"),
                "budget={budget}: last symbol must not be truncated by call hints:\n{out}"
            );
        }
    }
    assert!(
        hit_postfit_window,
        "expected window where plain outline fits limit but hinted exceeds limit (est_plain={est_plain}, est_hint={est_hint})"
    );
}

#[test]
fn render_r3_compact_monotonicity_under_over_max_line_leading_whitespace() {
    let fx = Fx::new("r3-over-max-line-ws");
    let big_ws = " ".repeat(speedread::render::MAX_LINE + 150);
    let src_text = format!(
        "def helper():\n    return 1\n\ndef work():\n{big_ws}# c\n    a = helper()\n    b = helper()\n    c = helper()\n    d = a + b + c\n    return d\n"
    );
    fx.write("ws.py", &src_text);
    let e = fx.engine();
    let s = e.load_text(&fx.dir.join("ws.py")).unwrap();
    let o = e.outline(&s).unwrap();
    let calls = speedread::flow::same_file_call_hints(&s, &o, None);
    for numbers in [false, true] {
        let sk = speedread::render::skeleton_with_annotations(
            &s,
            &o,
            0,
            s.line_count() - 1,
            numbers,
            &calls,
            speedread::render::AnnotationStyle::Calls,
        );
        let cp = speedread::render::compact_skeleton_with_annotations(
            &s,
            &o,
            0,
            s.line_count() - 1,
            numbers,
            &calls,
            speedread::render::AnnotationStyle::Calls,
        );
        assert!(
            cp.len() <= sk.len(),
            "numbers={numbers}: compact ({}) exceeded skeleton ({})",
            cp.len(),
            sk.len()
        );
    }
}

#[test]
fn test_mock_does_not_shadow_cross_directory_production_flow_edge() {
    let fx = Fx::new("test-mock-no-shadow");
    fx.write(
        "src/alpha/caller.rs",
        "pub fn run_flow() -> usize {\n    shared_helper()\n}\n",
    );
    fx.write(
        "src/beta/helper.rs",
        "pub fn shared_helper() -> usize {\n    42\n}\n",
    );
    fx.write(
        "tests/mock_helper.rs",
        "pub fn shared_helper() -> usize {\n    0\n}\n",
    );
    fx.write(
        "src/gamma/inline_test.rs",
        "#[cfg(test)]\nmod tests {\n    pub fn shared_helper() -> usize {\n        1\n    }\n}\n",
    );

    let out = fx.search("run_flow|shared_helper", Output::Matches, Some(4000));
    assert_eq!(
        flow_line(&out),
        Some("flow: run_flow -> shared_helper"),
        "test mocks must not shadow cross-directory production edges:\n{out}"
    );
}

#[test]
fn test_mock_filtering_is_per_family_and_ignores_same_dir_mocks() {
    let fx = Fx::new("test-mock-per-family");
    fx.write(
        "src/alpha/caller.rs",
        "pub fn run_flow() -> usize {\n    shared_helper()\n}\n",
    );
    fx.write(
        "src/alpha/caller_test.rs",
        "pub fn shared_helper() -> usize {\n    0\n}\n",
    );
    fx.write(
        "src/beta/helper.rs",
        "pub fn shared_helper() -> usize {\n    42\n}\n",
    );
    fx.write(
        "tests/test_py_flow.py",
        "def py_entry():\n    return py_helper()\n\ndef py_helper():\n    return 1\n",
    );

    let out = fx.search(
        "run_flow|shared_helper|py_entry|py_helper",
        Output::Matches,
        Some(4000),
    );
    let fl = flow_line(&out).expect("expected multi-family flow line");
    assert!(
        fl.contains("run_flow -> shared_helper (rs)"),
        "same-directory Rust test mock must not shadow cross-directory prod helper:\n{out}"
    );
    assert!(
        fl.contains("py_entry -> py_helper (py)"),
        "Python test-only family must preserve its flow when Rust has prod files:\n{out}"
    );
}

#[test]
fn r4_degrade_past_skeleton_preserves_outline_call_hints() {
    let build_py = |table_entries: usize| {
        let mut s = String::from(concat!(
            "def h_one(x):\n",
            "    return x\n",
            "def h_two(x):\n",
            "    return x\n",
            "def h_three(x):\n",
            "    return x\n",
            "def h_four(x):\n",
            "    return x\n",
        ));
        for c in 0..table_entries {
            s.push_str(&format!(
                "TABLE_ENTRY_{c:03} = \"constant_config_value_{c:03}_padding\"\n"
            ));
        }
        for j in 0..16 {
            s.push_str(&format!(
                concat!(
                    "def fn_long_signature_wrapper_case_{j:02}(first_param_name, second_param_name, third_param_name):\n",
                    "    u = h_one(first_param_name)\n",
                    "    v = h_two(u) + h_three(second_param_name)\n",
                    "    return h_four(v)\n",
                ),
                j = j
            ));
        }
        s
    };

    let fx1 = Fx::new("r4-degrade-skip-past-skel");
    fx1.write("skip_all.py", &build_py(240));
    let e1 = fx1.engine();
    let s1 = e1.load_text(&fx1.dir.join("skip_all.py")).unwrap();
    let o1 = e1.outline(&s1).unwrap();
    let c1 = speedread::flow::same_file_call_hints(&s1, &o1, None);
    let mut full1 = String::new();
    render::push_lines(
        &mut full1,
        &s1,
        0,
        s1.line_count() - 1,
        true,
        render::MAX_LINE,
        usize::MAX,
    );
    let plain_sk1 = render::skeleton(&s1, &o1, 0, s1.line_count() - 1, true);
    let hint_ol1 = render::outline_text_with_annotations(
        &o1,
        0,
        s1.line_count() - 1,
        None,
        &c1,
        render::AnnotationStyle::Calls,
    );
    let full_cost1 = 100 + full1.len();
    let plain_cost1 = 100 + plain_sk1.len();
    assert!(
        plain_cost1 * 10 >= full_cost1 * 9,
        "setup: plain skeleton must also fail 90% gate: plain={plain_cost1} full={full_cost1}"
    );
    let bpt1 = e1.bpt_for(&s1, true);
    let ol_toks1 = ((100 + hint_ol1.len()) as f32 / bpt1).ceil() as usize;
    let full_toks1 = (full_cost1 as f32 / bpt1).ceil() as usize;
    assert!(ol_toks1 + 100 < full_toks1);
    let out1 = fx1.read(&["skip_all.py"], Mode::Auto, Some(ol_toks1 + 80));
    assert!(
        out1.contains("[outline]"),
        "expected [outline] after skipping skeleton/compact:\n{out1}"
    );
    assert!(
        out1.contains("⋯ -> h_one, h_two, h_three"),
        "skipping skeleton/compact in Item::degrade must not strip outline call hints:\n{out1}"
    );

    let fx2 = Fx::new("r4-degrade-plain-skel-then-outline");
    fx2.write("step_to_ol.py", &build_py(170));
    let e2 = fx2.engine();
    let s2 = e2.load_text(&fx2.dir.join("step_to_ol.py")).unwrap();
    let o2 = e2.outline(&s2).unwrap();
    let c2 = speedread::flow::same_file_call_hints(&s2, &o2, None);
    let mut full2 = String::new();
    render::push_lines(
        &mut full2,
        &s2,
        0,
        s2.line_count() - 1,
        true,
        render::MAX_LINE,
        usize::MAX,
    );
    let plain_sk2 = render::skeleton(&s2, &o2, 0, s2.line_count() - 1, true);
    let hint_sk2 = render::skeleton_with_annotations(
        &s2,
        &o2,
        0,
        s2.line_count() - 1,
        true,
        &c2,
        render::AnnotationStyle::Calls,
    );
    let hint_ol2 = render::outline_text_with_annotations(
        &o2,
        0,
        s2.line_count() - 1,
        None,
        &c2,
        render::AnnotationStyle::Calls,
    );
    let full_cost2 = 100 + full2.len();
    let plain_cost2 = 100 + plain_sk2.len();
    let hint_cost2 = 100 + hint_sk2.len();
    assert!(
        plain_cost2 * 10 < full_cost2 * 9 && hint_cost2 * 10 >= full_cost2 * 9,
        "setup: fixture must straddle 90% gate: plain={plain_cost2} hint={hint_cost2} full={full_cost2}"
    );
    let bpt2 = e2.bpt_for(&s2, true);
    let ol_toks2 = ((100 + hint_ol2.len()) as f32 / bpt2).ceil() as usize;
    let plain_sk_toks2 = (plain_cost2 as f32 / bpt2).ceil() as usize;
    assert!(ol_toks2 + 100 < plain_sk_toks2);
    let out2 = fx2.read(&["step_to_ol.py"], Mode::Auto, Some(ol_toks2 + 80));
    assert!(
        out2.contains("[outline]"),
        "expected [outline] on second degrade step:\n{out2}"
    );
    assert!(
        out2.contains("⋯ -> h_one, h_two, h_three"),
        "accepting plain skeleton at step 1 must not strip outline call hints at step 2:\n{out2}"
    );
}
