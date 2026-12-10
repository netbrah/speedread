use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

struct Fx {
    dir: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = std::env::temp_dir().join(format!(
            "speedread-meta-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Fx {
            dir: dir.canonicalize().unwrap(),
        }
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, text).unwrap();
    }

    fn run(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_speedread"))
            .arg("--root")
            .arg(&self.dir)
            .args(args)
            .current_dir("/")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "status {:?}\nstdout {}\nstderr {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn file_order(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| l.strip_prefix("==> "))
        .filter_map(|l| l.split(" @").next())
        .map(str::to_string)
        .collect()
}

fn hit_lines(out: &str) -> Vec<&str> {
    out.lines()
        .filter(|l| {
            l.split_once('\t')
                .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect()
}

#[test]
fn rust_def_ranks_above_usages_imports_tests_comments_strings_and_docs() {
    let fx = Fx::new("rust-rank");
    fx.write(
        "a_doc.md",
        "# widget_op\n\nUse `widget_op` for transformations.\n",
    );
    fx.write(
        "b_comment.rs",
        "pub fn note() {\n    // widget_op is commented\n    let s = \"widget_op\";\n    let _ = s;\n}\n",
    );
    fx.write(
        "c_test.rs",
        "#[test]\nfn checks_widget() {\n    widget_op();\n}\n",
    );
    fx.write("d_import.rs", "use crate::z_def::widget_op;\n");
    fx.write("e_reexport.rs", "pub use crate::z_def::widget_op;\n");
    fx.write("f_usage.rs", "pub fn run() {\n    widget_op();\n}\n");
    fx.write("z_def.rs", "pub fn widget_op() -> usize {\n    1\n}\n");

    let out = fx.run(&["search", "widget_op"]);
    assert_eq!(
        file_order(&out),
        vec![
            "z_def.rs",
            "f_usage.rs",
            "e_reexport.rs",
            "d_import.rs",
            "c_test.rs",
            "b_comment.rs",
            "a_doc.md",
        ],
        "{out}"
    );
    assert!(
        out.contains("[1-3] [def] pub fn widget_op() -> usize\n"),
        "{out}"
    );
    assert!(
        out.contains("1\tpub use crate::z_def::widget_op;\t[re-export]\n"),
        "{out}"
    );
    assert!(
        out.contains("1\tuse crate::z_def::widget_op;\t[import]\n"),
        "{out}"
    );
    assert!(out.contains("[1-4] [test] fn checks_widget()\n"), "{out}");
    assert!(
        out.contains("3\t    let s = \"widget_op\";\t[string]\n"),
        "{out}"
    );
    assert!(
        out.contains("2\t    // widget_op is commented\t[comment]\n"),
        "{out}"
    );
    assert!(
        out.contains("a_doc.md @") && out.contains(" [doc]\n"),
        "{out}"
    );
    assert!(
        !out.contains("[def] # widget_op"),
        "markdown headings are not code defs:\n{out}"
    );

    let single = Fx::new("rust-single");
    single.write(
        "src/lib.rs",
        "\
use crate::other::alpha_op;

// alpha_op comment

#[test]
fn verifies_alpha() {
    alpha_op();
}

pub fn caller() {
    alpha_op();
}

pub fn alpha_op() -> i32 {
    1
}
",
    );
    let out = single.run(&["search", "alpha_op"]);
    let hits = hit_lines(&out);
    assert_eq!(
        hits.iter()
            .map(|l| l.split('\t').next().unwrap())
            .collect::<Vec<_>>(),
        vec!["14", "11", "1", "7", "3"],
        "{out}"
    );
    assert!(
        out.contains("[top-level]\n1\tuse crate::other::alpha_op;\t[import]\n"),
        "{out}"
    );
}

#[test]
fn typescript_def_ranking_reexport_and_class_heritage_header() {
    let fx = Fx::new("ts-rank");
    fx.write(
        "a_comment.ts",
        "export function logIt() {\n  // renderCard is old\n  const t = `plain renderCard text`;\n  const live = `val=${renderCard()}`;\n  return t + live;\n}\n",
    );
    fx.write(
        "b_test.ts",
        "describe(\"cards\", () => {\n  it(\"renders\", () => {\n    renderCard();\n  });\n});\n",
    );
    fx.write("c_reexport.ts", "export { renderCard } from \"./z_def\";\n");
    fx.write("d_import.ts", "import { renderCard } from \"./z_def\";\n");
    fx.write(
        "e_usage.ts",
        "class Widget extends Base implements Clickable {\n  draw() {\n    return renderCard();\n  }\n}\n",
    );
    fx.write(
        "z_def.ts",
        "export function renderCard(): number {\n  return 1;\n}\n",
    );

    let out = fx.run(&["search", "renderCard"]);
    assert_eq!(
        file_order(&out),
        vec![
            "z_def.ts",
            "a_comment.ts",
            "e_usage.ts",
            "c_reexport.ts",
            "d_import.ts",
            "b_test.ts",
        ],
        "{out}"
    );
    assert!(
        out.contains("[1-3] [def] export function renderCard(): number\n"),
        "{out}"
    );
    assert!(
        out.contains("[2-4] draw() (in class Widget extends Base implements Clickable)\n"),
        "{out}"
    );
    assert!(
        out.contains("1\texport { renderCard } from \"./z_def\";\t[re-export]\n"),
        "{out}"
    );
    assert!(
        out.contains("1\timport { renderCard } from \"./z_def\";\t[import]\n"),
        "{out}"
    );
    assert!(out.contains("[test]"), "{out}");
    assert!(
        out.contains("2\t  // renderCard is old\t[comment]\n"),
        "{out}"
    );
    assert!(
        out.contains("3\t  const t = `plain renderCard text`;\t[string]\n"),
        "{out}"
    );
    assert!(
        out.contains("4\t  const live = `val=${renderCard()}`;\n"),
        "{out}"
    );

    let filtered = fx.run(&["search", "--code-only", "renderCard", "a_comment.ts"]);
    assert!(
        filtered.contains("4\t  const live = `val=${renderCard()}`;\n"),
        "{filtered}"
    );
    assert!(!filtered.contains("[comment]"), "{filtered}");
    assert!(!filtered.contains("[string]"), "{filtered}");
}

#[test]
fn python_def_ranking_test_and_class_inheritance_header() {
    let fx = Fx::new("py-rank");
    fx.write(
        "a_comment.py",
        "def notes():\n    # compute_score note\n    label = \"compute_score\"\n    return label\n",
    );
    fx.write(
        "b_test.py",
        "class TestScoring:\n    def test_basic(self):\n        compute_score()\n",
    );
    fx.write("c_import.py", "from z_def import compute_score\n");
    fx.write(
        "d_usage.py",
        "class Derived(Base):\n    @deprecated\n    def run(self):\n        return compute_score()\n",
    );
    fx.write("z_def.py", "def compute_score():\n    return 42\n");

    let out = fx.run(&["search", "compute_score"]);
    assert_eq!(
        file_order(&out),
        vec![
            "z_def.py",
            "d_usage.py",
            "c_import.py",
            "b_test.py",
            "a_comment.py",
        ],
        "{out}"
    );
    assert!(out.contains("[1-2] [def] def compute_score()\n"), "{out}");
    assert!(
        out.contains("[2-4] [deprecated] def run(self) (in class Derived(Base))\n"),
        "{out}"
    );
    assert!(
        out.contains("1\tfrom z_def import compute_score\t[import]\n"),
        "{out}"
    );
    assert!(
        out.contains("[2-3] [test] def test_basic(self) (in TestScoring)\n"),
        "{out}"
    );
    assert!(
        out.contains("2\t    # compute_score note\t[comment]\n"),
        "{out}"
    );
    assert!(
        out.contains("3\t    label = \"compute_score\"\t[string]\n"),
        "{out}"
    );
}

#[test]
fn go_def_ranking_build_tag_and_test_header() {
    let fx = Fx::new("go-rank");
    fx.write(
        "a_comment.go",
        "//go:build !windows\n// +build !windows\n\npackage netx\n\n// DialUnix handles unix sockets\n",
    );
    fx.write(
        "b_test.go",
        "package netx\n\nimport \"testing\"\n\nfunc TestDial(t *testing.T) {\n\t_ = DialUnix()\n}\n",
    );
    fx.write(
        "c_import.go",
        "package netx\n\nimport \"example.com/DialUnix\"\n",
    );
    fx.write(
        "d_usage.go",
        "//go:build !windows\n\npackage netx\n\nfunc Run() int {\n\treturn DialUnix()\n}\n",
    );
    fx.write(
        "z_def.go",
        "//go:build !windows\n\npackage netx\n\nfunc DialUnix() int {\n\treturn 1\n}\n",
    );

    let out = fx.run(&["search", "DialUnix"]);
    assert_eq!(
        file_order(&out),
        vec![
            "z_def.go",
            "d_usage.go",
            "c_import.go",
            "b_test.go",
            "a_comment.go",
        ],
        "{out}"
    );
    assert!(
        out.contains("z_def.go @") && out.contains(" [go:build !windows]\n"),
        "{out}"
    );
    assert!(
        !out.contains("[+build"),
        "legacy +build should not duplicate go:build:\n{out}"
    );
    assert!(out.contains("[5-7] [def] func DialUnix() int\n"), "{out}");
    assert!(
        out.contains("[5-7] [test] func TestDial(t *testing.T)\n"),
        "{out}"
    );
    assert!(
        out.contains("3\timport \"example.com/DialUnix\"\t[import]\n"),
        "{out}"
    );
    assert!(
        out.contains("6\t// DialUnix handles unix sockets\t[comment]\n"),
        "{out}"
    );
}

#[test]
fn rust_headers_surface_cfg_deprecated_file_attrs_and_trait_impl() {
    let fx = Fx::new("rust-headers");
    fx.write(
        "src/lib.rs",
        "\
#![cfg(unix)]

use std::fmt;

pub struct MyStruct;

#[cfg(feature = \"pcre2\")]
pub fn pcre_target() -> usize {
    1
}

impl fmt::Display for MyStruct {
    #[deprecated(note = \"use write\")]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let _ = pcre_target();
        write!(f, \"ok\")
    }
}

#[cfg(target_os = \"macos\")]
mod imp {
    pub fn mac_call() -> usize {
        super::pcre_target()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn verifies_pcre() {
        let _ = super::pcre_target();
    }
}
",
    );

    let out = fx.run(&["search", "pcre_target"]);
    assert!(
        out.contains("src/lib.rs @") && out.contains(" [cfg(unix)]\n"),
        "{out}"
    );
    assert!(
        out.contains("[7-10] [def] [cfg(feature = \"pcre2\")] pub fn pcre_target() -> usize\n"),
        "{out}"
    );
    assert!(
        out.contains("[13-17] [deprecated(note = \"use write\")] fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result (in impl fmt::Display for MyStruct)\n"),
        "{out}"
    );
    assert!(
        out.contains("[22-24] [cfg(target_os = \"macos\")] pub fn mac_call() -> usize (in imp)\n"),
        "{out}"
    );
    assert!(
        out.contains("[29-32] [test] fn verifies_pcre() (in tests)\n"),
        "{out}"
    );
    assert!(!out.contains("[cfg(test)]"), "{out}");
}

#[test]
fn code_only_filters_comments_and_strings_but_keeps_code_imports_and_non_code() {
    let fx = Fx::new("code-only");
    fx.write(
        "src/only_noise.rs",
        "pub fn quiet() {\n    // needle_x\n    let s = \"needle_x\";\n    let _ = s;\n}\n",
    );
    fx.write(
        "src/mixed.rs",
        "\
use crate::other::needle_x;
pub use crate::other::needle_x as exported;

pub fn needle_x() {}

pub fn use_it() {
    // needle_x comment
    let s = \"needle_x\";
    /* needle_x */ needle_x();
    let _ = s;
}
",
    );
    fx.write(
        "docs/guide.md",
        "# needle_x\n\n# needle_x heading\n// needle_x\n\"needle_x\"\n",
    );
    fx.write("config.toml", "# needle_x\nname = \"needle_x\"\n");

    let all = fx.run(&["search", "needle_x"]);
    assert!(all.contains("==> src/only_noise.rs @"), "{all}");
    assert!(all.contains("[comment]"), "{all}");
    assert!(all.contains("[string]"), "{all}");
    assert!(
        all.contains("docs/guide.md @") && all.contains(" [doc]\n"),
        "{all}"
    );

    let filtered = fx.run(&["search", "--code-only", "needle_x"]);
    assert!(!filtered.contains("src/only_noise.rs"), "{filtered}");
    assert!(!filtered.contains("[comment]"), "{filtered}");
    assert!(!filtered.contains("[string]"), "{filtered}");
    assert!(filtered.contains("4\tpub fn needle_x() {}\n"), "{filtered}");
    assert!(
        filtered.contains("9\t    /* needle_x */ needle_x();\n"),
        "{filtered}"
    );
    assert!(
        filtered.contains("1\tuse crate::other::needle_x;\t[import]\n"),
        "{filtered}"
    );
    assert!(
        filtered.contains("2\tpub use crate::other::needle_x as exported;\t[re-export]\n"),
        "{filtered}"
    );
    assert!(
        filtered.contains("==> docs/guide.md @") && filtered.contains(" [doc]\n"),
        "{filtered}"
    );
    assert!(filtered.contains("1\t# needle_x\n"), "{filtered}");
    assert!(filtered.contains("==> config.toml @"), "{filtered}");
    assert!(filtered.contains("1\t# needle_x\n"), "{filtered}");

    let empty = fx.run(&["search", "--code-only", "needle_x", "src/only_noise.rs"]);
    assert!(empty.starts_with("No matches for /needle_x/"), "{empty}");

    let with_ctx = fx.run(&[
        "search",
        "--code-only",
        "-C",
        "1",
        "needle_x",
        "src/mixed.rs",
    ]);
    assert!(
        with_ctx.contains("9\t    /* needle_x */ needle_x();\n"),
        "{with_ctx}"
    );
    assert!(
        !with_ctx.contains("7\t    // needle_x comment\n"),
        "{with_ctx}"
    );
}

#[test]
fn output_modes_auto_symbols_matches_files_and_scopes_compatibility() {
    let fx = Fx::new("modes");
    fx.write("a_doc.md", "# target_fn\n\nMentions target_fn.\n");
    fx.write(
        "b_noise.rs",
        "pub fn c1() { // target_fn\n}\npub fn c2() { // target_fn\n}\npub fn c3() { // target_fn\n}\n",
    );
    fx.write(
        "z_code.rs",
        "\
#![cfg(unix)]

#[cfg(feature = \"fast\")]
pub fn target_fn(x: usize) -> usize {
    if x > 0 {
        return target_fn(x - 1);
    }
    0
}
",
    );

    let matches = fx.run(&["search", "target_fn", "--output", "matches"]);
    assert_eq!(
        file_order(&matches),
        vec!["z_code.rs", "b_noise.rs", "a_doc.md"],
        "{matches}"
    );

    let symbols = fx.run(&[
        "search",
        "target_fn",
        "--output",
        "symbols",
        "--code-only",
        "z_code.rs",
    ]);
    assert!(
        symbols.contains(
            "[3-9] [def] [cfg(feature = \"fast\")] pub fn target_fn(x: usize) -> usize\n"
        ),
        "{symbols}"
    );
    assert!(symbols.contains("8\t    0\n"), "{symbols}");

    let auto_all = fx.run(&[
        "search",
        "target_fn",
        "--output",
        "auto",
        "b_noise.rs",
        "z_code.rs",
    ]);
    assert_eq!(
        auto_all,
        fx.run(&[
            "search",
            "target_fn",
            "--output",
            "matches",
            "b_noise.rs",
            "z_code.rs"
        ]),
        "4 symbols exceeds AUTO_MAX_SYMBOLS so auto stays matches:\n{auto_all}"
    );

    let auto_code = fx.run(&[
        "search",
        "target_fn",
        "--output",
        "auto",
        "--code-only",
        "b_noise.rs",
        "z_code.rs",
    ]);
    assert_eq!(
        auto_code, symbols,
        "code_only drops 3 comment symbols so auto inlines:\n{auto_code}"
    );

    let files = fx.run(&["search", "target_fn", "--output", "files"]);
    assert_eq!(
        file_order(&files),
        vec!["z_code.rs", "b_noise.rs", "a_doc.md"],
        "{files}"
    );
    assert!(
        files.contains("z_code.rs @") && files.contains(" (2) [cfg(unix)]\n"),
        "{files}"
    );
    assert!(
        files.contains("a_doc.md @") && files.contains(" (2) [doc]\n"),
        "{files}"
    );

    let files_code = fx.run(&["search", "target_fn", "--output", "files", "--code-only"]);
    assert_eq!(
        file_order(&files_code),
        vec!["z_code.rs", "a_doc.md"],
        "{files_code}"
    );

    let scopes = fx.run(&["search", "target_fn", "--output", "scopes", "z_code.rs"]);
    assert!(scopes.contains("5\t    if x > 0 {\n"), "{scopes}");
    assert!(
        scopes.contains(
            "[3-9] [def] [cfg(feature = \"fast\")] pub fn target_fn(x: usize) -> usize\n"
        ),
        "{scopes}"
    );
}

struct Mcp {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(root: &std::path::Path) -> Mcp {
        let mut child = Command::new(env!("CARGO_BIN_EXE_speedread"))
            .args(["--root", root.to_str().unwrap(), "mcp"])
            .env_remove("CLAUDE_PROJECT_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = Mcp {
            child,
            stdin,
            stdout,
            next: 0,
        };
        s.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "meta-test", "version": "0"}}),
        );
        writeln!(
            s.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        s.stdin.flush().unwrap();
        s
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0);
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["method"] == "roots/list" {
                writeln!(
                    self.stdin,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": v["id"], "result": {"roots": []}})
                )
                .unwrap();
                self.stdin.flush().unwrap();
                continue;
            }
            if v["id"] == json!(id) && v.get("method").is_none() {
                return v;
            }
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> String {
        let r = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        r["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_search_exposes_code_only_and_filters_comments_strings() {
    let fx = Fx::new("mcp-code-only");
    fx.write(
        "a_noise.rs",
        "pub fn f() {\n    // mcp_needle\n    let s = \"mcp_needle\";\n    let _ = s;\n}\n",
    );
    fx.write("z_def.rs", "pub fn mcp_needle() -> i32 {\n    7\n}\n");
    fx.write("README.md", "# mcp_needle\n\nDetails.\n");

    let mut mcp = Mcp::start(&fx.dir);
    let listed = mcp.rpc("tools/list", json!({}));
    let search_tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "search")
        .unwrap();
    assert_eq!(
        search_tool["inputSchema"]["properties"]["code_only"]["type"], "boolean",
        "{search_tool}"
    );

    let full = mcp.call("search", json!({"pattern": "mcp_needle"}));
    assert_eq!(
        file_order(&full),
        vec!["z_def.rs", "a_noise.rs", "README.md"],
        "{full}"
    );
    assert!(full.contains("[def]"), "{full}");
    assert!(full.contains("[comment]"), "{full}");
    assert!(full.contains("[string]"), "{full}");
    assert!(full.contains(" [doc]\n"), "{full}");

    let filtered = mcp.call(
        "search",
        json!({"pattern": "mcp_needle", "code_only": true}),
    );
    assert_eq!(
        file_order(&filtered),
        vec!["z_def.rs", "README.md"],
        "{filtered}"
    );
    assert!(!filtered.contains("a_noise.rs"), "{filtered}");

    let lenient = mcp.call(
        "search",
        json!({"pattern": "mcp_needle", "code_only": "true"}),
    );
    assert_eq!(lenient, filtered);
}

#[test]
fn def_line_comment_is_not_tagged_def_and_type_def_outranks_impl_and_param() {
    let fx = Fx::new("def-edge");
    fx.write(
        "a_comment_on_def.rs",
        "pub fn unrelated() { // CustomToken\n}\n",
    );
    fx.write(
        "b_param.rs",
        "pub fn consume(x: CustomToken) {\n    let _ = x;\n}\n",
    );
    fx.write(
        "c_impl.rs",
        "impl Default for CustomToken {\n    fn default() -> Self {\n        Self\n    }\n}\n",
    );
    fx.write("z_type.rs", "pub struct CustomToken;\n");

    let out = fx.run(&["search", "CustomToken"]);
    assert_eq!(
        file_order(&out),
        vec![
            "z_type.rs",
            "b_param.rs",
            "c_impl.rs",
            "a_comment_on_def.rs"
        ],
        "{out}"
    );
    assert!(
        out.contains("[1-1] [def] pub struct CustomToken;\n"),
        "{out}"
    );
    assert!(
        !out.contains("[def] pub fn consume"),
        "param type must not be tagged [def]:\n{out}"
    );
    assert!(
        !out.contains("[def] impl Default for CustomToken"),
        "impl block must not be tagged [def]:\n{out}"
    );
    assert!(
        out.contains("1\tpub fn unrelated() { // CustomToken\t[comment]\n"),
        "{out}"
    );
    assert!(
        !out.contains("[def] pub fn unrelated"),
        "comment on def line must not be tagged [def]:\n{out}"
    );

    let filtered = fx.run(&["search", "--code-only", "CustomToken"]);
    assert!(!filtered.contains("a_comment_on_def.rs"), "{filtered}");
    assert!(
        filtered.starts_with("3 matches in 3 files for /CustomToken/\n"),
        "{filtered}"
    );
}

#[test]
fn one_liner_caller_and_ast_one_liner_do_not_get_def() {
    let fx = Fx::new("one-liner");
    fx.write("a_caller.rs", "pub fn caller() { widget_op(); }\n");
    fx.write("z_def.rs", "pub fn widget_op() -> i32 { 1 }\n");

    let out = fx.run(&["search", "widget_op"]);
    assert_eq!(file_order(&out), vec!["z_def.rs", "a_caller.rs"], "{out}");
    assert!(
        out.contains("[1-1] [def] pub fn widget_op() -> i32\n"),
        "{out}"
    );
    assert!(!out.contains("[def] pub fn caller"), "{out}");

    let ast_fx = Fx::new("ast-one-liner");
    ast_fx.write("src/main.rs", "fn main() { x.unwrap() }\n");
    let ast_out = ast_fx.run(&["search", "--ast", "$X.unwrap()"]);
    assert!(ast_out.contains("[1-1] fn main()\n"), "{ast_out}");
    assert!(!ast_out.contains("[def]"), "{ast_out}");
}

#[test]
fn decorated_python_and_ts_declarations_tag_name_not_decorator() {
    let fx = Fx::new("decorated-def");
    fx.write("a_call.py", "def caller(obj):\n    return obj.run_task()\n");
    fx.write(
        "z_decl.py",
        "class Worker:\n    @deprecated\n    def run_task(self):\n        return 1\n",
    );
    fx.write(
        "a_use.ts",
        "export function make() {\n  return new DecoratedBox();\n}\n",
    );
    fx.write(
        "z_decl.ts",
        "@CustomDec\nexport class DecoratedBox {\n  value = 1;\n}\n",
    );

    let py_name = fx.run(&["search", "run_task"]);
    assert_eq!(
        file_order(&py_name),
        vec!["z_decl.py", "a_call.py"],
        "{py_name}"
    );
    assert!(
        py_name.contains("[2-4] [def] [deprecated] def run_task(self) (in Worker)\n"),
        "{py_name}"
    );

    let py_dec = fx.run(&["search", "deprecated", "z_decl.py"]);
    assert!(!py_dec.contains("[def]"), "{py_dec}");

    let ts_name = fx.run(&["search", "DecoratedBox"]);
    assert_eq!(
        file_order(&ts_name),
        vec!["z_decl.ts", "a_use.ts"],
        "{ts_name}"
    );
    assert!(
        ts_name.contains("[1-4] [def] @CustomDec export class DecoratedBox\n"),
        "{ts_name}"
    );

    let ts_dec = fx.run(&["search", "CustomDec", "z_decl.ts"]);
    assert!(!ts_dec.contains("[def]"), "{ts_dec}");
}

#[test]
fn code_only_with_context_demotes_adjacent_comment_preserving_contiguity() {
    let fx = Fx::new("ctx-contiguity");
    fx.write(
        "src/lib.rs",
        "\
pub fn flow() {
    let a = 1;
    let b = 2;
    let c = 3;
    // target_call comment
    target_call();
    let d = 4;
    let e = 5;
    let f = 6;
    // target_call far comment
    let g = 7;
}
",
    );

    let out = fx.run(&["search", "--code-only", "-C", "2", "target_call"]);
    assert!(
        out.starts_with("1 match in 1 file for /target_call/\n"),
        "{out}"
    );
    let nums: Vec<&str> = hit_lines(&out)
        .iter()
        .map(|l| l.split('\t').next().unwrap())
        .collect();
    assert_eq!(nums, vec!["4", "5", "6", "7", "8"], "{out}");
    assert!(out.contains("5\t    // target_call comment\n"), "{out}");
    assert!(!out.contains("[comment]"), "{out}");
    assert!(!out.contains("far comment"), "{out}");
}

#[test]
fn scopes_with_context_preserves_line_order_for_mixed_tiers() {
    let fx = Fx::new("scopes-ctx");
    fx.write(
        "src/lib.rs",
        "\
pub fn process(flag: bool) {
    if flag {
        let before_comment = 1;
        // work_step comment
        let after_comment = 2;
        let middle = 3;
        let before_call = 4;
        work_step();
        let after_call = 5;
        let _ = (before_comment, after_comment, middle, before_call, after_call);
    }
}
",
    );

    let out = fx.run(&["search", "work_step", "--output", "scopes", "-C", "1"]);
    let nums: Vec<u32> = hit_lines(&out)
        .iter()
        .map(|l| l.split('\t').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(nums, vec![2, 3, 4, 5, 7, 8, 9], "{out}");
}

#[test]
fn json_code_only_filters_comments_and_strings_and_updates_auto() {
    let fx = Fx::new("json-code-only");
    fx.write(
        "src/noise.rs",
        "pub fn n1() {\n    // json_needle\n}\npub fn n2() {\n    let s = \"json_needle\";\n    let _ = s;\n}\npub fn n3() {\n    // json_needle\n}\n",
    );
    fx.write(
        "src/real.rs",
        "pub fn json_needle() -> i32 {\n    // json_needle doc\n    1\n}\n",
    );
    fx.write("docs/note.md", "# json_needle\n");

    let raw = fx.run(&["search", "json_needle", "--json"]);
    assert!(raw.contains("src/noise.rs"), "{raw}");
    assert!(raw.contains("// json_needle doc"), "{raw}");

    let filtered = fx.run(&["search", "json_needle", "--json", "--code-only"]);
    let records: Vec<Value> = filtered
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records.len(), 2, "{filtered}");
    assert!(!filtered.contains("src/noise.rs"), "{filtered}");
    assert!(!filtered.contains("// json_needle doc"), "{filtered}");
    assert!(
        records
            .iter()
            .any(|r| r["path"] == "src/real.rs" && r["line"] == 1),
        "{filtered}"
    );
    assert!(
        records
            .iter()
            .any(|r| r["path"] == "docs/note.md" && r["line"] == 1),
        "{filtered}"
    );

    let files_json = fx.run(&[
        "search",
        "json_needle",
        "--json",
        "--code-only",
        "--output",
        "files",
    ]);
    assert!(!files_json.contains("src/noise.rs"), "{files_json}");
    assert!(files_json.contains("\"matches\":1"), "{files_json}");

    let auto_json = fx.run(&[
        "search",
        "json_needle",
        "--json",
        "--code-only",
        "--output",
        "auto",
        "src/noise.rs",
        "src/real.rs",
    ]);
    assert!(auto_json.contains("\"symbol\""), "{auto_json}");
    assert!(!auto_json.contains("src/noise.rs"), "{auto_json}");
}

#[test]
fn deprecated_equals_whitespace_match_go_receiver_and_400_hit_cap() {
    let fx = Fx::new("precision");
    fx.write(
        "src/dep.rs",
        "#![deprecated = \"crate old\"]\n\n#[deprecated = \"use new_op\"]\npub fn old_op() {\n    //   ws_needle\n    let s = \"ws_needle\";\n    let _ = s;\n}\n",
    );
    fx.write(
        "src/srv.go",
        "package srv\n\ntype Server struct{}\n\nfunc (s *Server) Handle() {}\n",
    );
    let mut big = String::from("pub fn huge() {\n");
    for _ in 0..410 {
        big.push_str("    // cap_needle\n");
    }
    big.push_str("    cap_needle();\n}\n");
    fx.write("src/big.rs", &big);

    let dep = fx.run(&["search", "old_op", "src/dep.rs"]);
    assert!(dep.contains("[deprecated = \"crate old\"]"), "{dep}");
    assert!(dep.contains("[def] [deprecated = \"use new_op\"]"), "{dep}");

    let ws_comment = fx.run(&["search", ".*ws_needle", "src/dep.rs"]);
    assert!(
        ws_comment.contains("5\t    //   ws_needle\t[comment]\n"),
        "{ws_comment}"
    );
    let ws_string = fx.run(&["search", " \"ws_needle\"", "src/dep.rs"]);
    assert!(
        ws_string.contains("6\t    let s = \"ws_needle\";\t[string]\n"),
        "{ws_string}"
    );
    let ws_filtered = fx.run(&["search", "--code-only", " \"ws_needle\"", "src/dep.rs"]);
    assert!(ws_filtered.starts_with("No matches for"), "{ws_filtered}");

    let go_handle = fx.run(&["search", "Handle", "src/srv.go"]);
    assert!(
        go_handle.contains("[5-5] [def] func (s *Server) Handle()\n"),
        "{go_handle}"
    );
    let go_server = fx.run(&["search", "Server", "src/srv.go"]);
    assert!(
        go_server.contains("[3-3] [def] type Server\n"),
        "{go_server}"
    );
    assert!(
        !go_server.contains("[def] func (s *Server) Handle()"),
        "{go_server}"
    );

    let capped = fx.run(&["search", "--code-only", "cap_needle", "src/big.rs"]);
    assert!(capped.contains("==> src/big.rs @"), "{capped}");
    assert!(capped.contains("more matches in this file"), "{capped}");
}

#[test]
fn go_legacy_plus_build_and_rust_file_cfg_test() {
    let fx = Fx::new("file-attrs");
    fx.write(
        "a_legacy.go",
        "// +build linux\n\npackage legacy\n\nfunc LegacyOp() {}\n",
    );
    fx.write(
        "a_test_file.rs",
        "#![cfg(test)]\n\nuse crate::LegacyOp;\n\nfn helper() {\n    LegacyOp();\n}\n",
    );

    let out = fx.run(&["search", "LegacyOp"]);
    assert_eq!(
        file_order(&out),
        vec!["a_legacy.go", "a_test_file.rs"],
        "{out}"
    );
    assert!(
        out.contains("a_legacy.go @") && out.contains(" [+build linux]\n"),
        "{out}"
    );
    assert!(
        out.contains("a_test_file.rs @") && out.contains(" [cfg(test)]\n"),
        "{out}"
    );
    assert!(out.contains("[5-7] [test] fn helper()\n"), "{out}");
}
