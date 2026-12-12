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
    assert!(
        empty.starts_with(
            "0 code matches (2 matches in 1 file hidden by code_only=true) for /needle_x/"
        ),
        "{empty}"
    );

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
    assert!(
        ws_filtered.starts_with("0 code matches (1 match in 1 file hidden by code_only=true)"),
        "{ws_filtered}"
    );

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

#[test]
fn pending_over_256_files_preserves_prod_priority_and_avoids_tier_inversion() {
    let fx = Fx::new("pending-over-256");
    for i in 0..260 {
        fx.write(
            &format!("a_tests/t_{i:03}_test.rs"),
            "pub fn helper() {\n    needle_over256();\n}\n",
        );
    }
    for i in 0..10 {
        fx.write(
            &format!("vendor/pkg_{i:02}/lib.js"),
            "export function needle_over256() { return 1; }\n",
        );
    }
    fx.write("Cargo.lock", "name = \"needle_over256\"\n");
    fx.write("dist/app.min.js", "function needle_over256(){return 1}\n");
    fx.write(
        "types/api.d.ts",
        "export declare function needle_over256(): void;\n",
    );
    fx.write(
        "examples/ex.rs",
        "pub fn needle_over256() -> usize {\n    1\n}\n",
    );
    fx.write("docs/guide.md", "# needle_over256\n\nDetails.\n");
    fx.write(
        "src/a_comment.rs",
        "pub fn note() {\n    // needle_over256 comment\n}\n",
    );
    fx.write("src/z_use.rs", "pub fn run() {\n    needle_over256();\n}\n");
    fx.write(
        "src/z_core.rs",
        "pub fn needle_over256() -> usize {\n    1\n}\n",
    );

    let out = fx.run(&[
        "search",
        "needle_over256",
        "--output",
        "files",
        "--budget",
        "40000",
    ]);
    assert!(
        out.starts_with("278 matches in 278 files for /needle_over256/\n"),
        "all 278 files must be preserved (100% recall):\n{}",
        out.lines().next().unwrap_or("")
    );
    let order = file_order(&out);
    assert_eq!(
        order[0],
        "src/z_core.rs",
        "prod def must rank #1: {:?}",
        &order[..5]
    );
    assert_eq!(
        order[1],
        "src/z_use.rs",
        "prod usage must rank #2: {:?}",
        &order[..5]
    );
    let pos = |p: &str| {
        order
            .iter()
            .position(|x| x == p)
            .unwrap_or_else(|| panic!("missing {p}"))
    };
    assert!(
        pos("src/z_use.rs") < pos("examples/ex.rs"),
        "{:?}",
        &order[..10]
    );
    assert!(pos("examples/ex.rs") < pos("a_tests/t_000_test.rs"));
    assert!(pos("a_tests/t_259_test.rs") < pos("src/a_comment.rs"));
    assert!(pos("src/a_comment.rs") < pos("docs/guide.md"));
    assert!(pos("docs/guide.md") < pos("Cargo.lock"));
    assert!(pos("docs/guide.md") < pos("vendor/pkg_00/lib.js"));
    assert!(pos("docs/guide.md") < pos("dist/app.min.js"));
    assert!(pos("docs/guide.md") < pos("types/api.d.ts"));
}

#[test]
fn path_based_test_non_prod_and_vendor_demotion_with_waivers() {
    let fx = Fx::new("path-demotion");
    fx.write("src/prod_use.rs", "pub fn call() {\n    widget_w1();\n}\n");
    fx.write(
        "tests/helper.rs",
        "pub fn widget_w1() {\n    let _ = 1;\n}\n",
    );
    fx.write(
        "examples/demo.rs",
        "pub fn widget_w1() {\n    let _ = 2;\n}\n",
    );
    fx.write("vendor/lib.rs", "pub fn widget_w1() {\n    let _ = 3;\n}\n");
    fx.write(
        "types/api.d.ts",
        "export declare function widget_w1(): void;\n",
    );
    fx.write("Cargo.lock", "name = \"widget_w1\"\n");
    fx.write("proto/api.pb.go", "package p\n\nfunc widget_w1() {}\n");

    let out = fx.run(&["search", "widget_w1"]);
    let order = file_order(&out);
    assert_eq!(order.len(), 7, "100% recall required: {order:?}");
    let pos = |p: &str| order.iter().position(|x| x == p).unwrap();
    assert_eq!(order[0], "src/prod_use.rs", "{order:?}");
    assert!(
        pos("src/prod_use.rs") < pos("examples/demo.rs"),
        "{order:?}"
    );
    assert!(
        pos("examples/demo.rs") < pos("tests/helper.rs"),
        "{order:?}"
    );
    assert!(pos("tests/helper.rs") < pos("vendor/lib.rs"), "{order:?}");
    assert!(pos("tests/helper.rs") < pos("types/api.d.ts"), "{order:?}");
    assert!(pos("tests/helper.rs") < pos("Cargo.lock"), "{order:?}");
    assert!(pos("tests/helper.rs") < pos("proto/api.pb.go"), "{order:?}");

    let neg_glob = fx.run(&["search", "widget_w1", "--glob", "!vendor/**"]);
    let neg_order = file_order(&neg_glob);
    assert_eq!(neg_order[0], "src/prod_use.rs", "{neg_order:?}");
    assert!(
        !neg_order.contains(&"vendor/lib.rs".to_string()),
        "{neg_order:?}"
    );
    assert!(
        neg_order
            .iter()
            .position(|x| x == "src/prod_use.rs")
            .unwrap()
            < neg_order
                .iter()
                .position(|x| x == "types/api.d.ts")
                .unwrap(),
        "{neg_order:?}"
    );

    let waived_vendor = fx.run(&["search", "widget_w1", "vendor", "src"]);
    assert_eq!(
        file_order(&waived_vendor),
        vec!["vendor/lib.rs", "src/prod_use.rs"],
        "explicit vendor path must waive vendor demotion so vendor def beats prod usage:\n{waived_vendor}"
    );

    fx.write("src/use_mock.rs", "pub fn run() {\n    mock_client();\n}\n");
    fx.write("tests/mock_helper.rs", "pub fn mock_client() {}\n");
    let mock_out = fx.run(&["search", "mock_client"]);
    assert_eq!(
        file_order(&mock_out),
        vec!["tests/mock_helper.rs", "src/use_mock.rs"],
        "{mock_out}"
    );

    for (ident, demoted_file) in [
        ("inspect", "tests/inspect_helper.rs"),
        ("latest", "tests/latest_helper.rs"),
        ("demote", "examples/demote_helper.rs"),
    ] {
        fx.write(
            &format!("src/use_{ident}.rs"),
            &format!("pub fn run_{ident}() {{\n    {ident}();\n}}\n"),
        );
        fx.write(demoted_file, &format!("pub fn {ident}() {{}}\n"));
        let res = fx.run(&["search", ident]);
        assert_eq!(
            file_order(&res),
            vec![format!("src/use_{ident}.rs"), demoted_file.to_string()],
            "prod identifier `{ident}` must not waive test/non-prod demotion:\n{res}"
        );
    }
}

#[test]
fn body_bearing_def_outranks_stubs_and_query_word_path_tiebreak() {
    let fx = Fx::new("body-tiebreak");
    fx.write("a_decl.h", "int compute_crc(int x);\n");
    fx.write(
        "z_impl.c",
        "int compute_crc(int x) {\n    int a = x + 1;\n    int b = a * 2;\n    int c = b ^ 3;\n    return c;\n}\n",
    );
    let c_out = fx.run(&["search", "compute_crc"]);
    assert_eq!(file_order(&c_out), vec!["z_impl.c", "a_decl.h"], "{c_out}");

    fx.write(
        "a_stub.d.ts",
        "export declare function parseToken(s: string): number;\n",
    );
    fx.write(
        "z_real.ts",
        "export function parseToken(s: string): number {\n  const a = s.trim();\n  const b = a.length;\n  const c = b + 1;\n  return c;\n}\n",
    );
    let ts_out = fx.run(&["search", "parseToken", "--glob", "*.ts"]);
    assert_eq!(
        file_order(&ts_out),
        vec!["z_real.ts", "a_stub.d.ts"],
        "{ts_out}"
    );

    fx.write("a_misc.rs", "pub fn x() {\n    http_router();\n}\n");
    fx.write(
        "src/http/handler.rs",
        "pub fn y() {\n    http_router();\n}\n",
    );
    fx.write(
        "src/http/router.rs",
        "pub fn z() {\n    http_router();\n}\n",
    );
    let path_out = fx.run(&["search", "http_router"]);
    assert_eq!(
        file_order(&path_out),
        vec!["src/http/router.rs", "src/http/handler.rs", "a_misc.rs"],
        "{path_out}"
    );
}

#[test]
fn oversized_paths_and_globs_are_capped_at_100() {
    let fx = Fx::new("cap-100");
    fx.write("src/lib.rs", "pub fn ok() {}\n");

    let mut path_args: Vec<String> = vec!["search".into(), "ok".into()];
    for i in 0..101 {
        path_args.push(format!("p_{i}"));
    }
    let path_refs: Vec<&str> = path_args.iter().map(String::as_str).collect();
    let path_out = fx.run(&path_refs);
    assert!(
        path_out.contains("Too many paths (101; max 100)"),
        "{path_out}"
    );

    let mut glob_args: Vec<String> = vec!["search".into(), "ok".into()];
    for i in 0..101 {
        glob_args.push("--glob".into());
        glob_args.push(format!("*.g{i}"));
    }
    let glob_refs: Vec<&str> = glob_args.iter().map(String::as_str).collect();
    let glob_out = fx.run(&glob_refs);
    assert!(
        glob_out.contains("Too many globs (101; max 100)"),
        "{glob_out}"
    );
}

#[test]
fn overflow_emits_dir_distribution_split_test_counts_and_survives_dense_budget() {
    let fx = Fx::new("overflow-dirs");
    fx.write("src/single.rs", "pub fn narrow_only_needle() {}\n");
    let narrow = fx.run(&["search", "narrow_only_needle"]);
    assert!(
        !narrow.contains("dirs:"),
        "narrow query must add 0 bytes:\n{narrow}"
    );
    assert!(!narrow.contains("more files"), "{narrow}");

    let dense = "0123456789abcdefABCDEF0123456789".repeat(6);
    for i in 0..6 {
        let mut body = String::new();
        for j in 0..5 {
            body.push_str(&format!(
                "pub fn p_{i}_{j}() {{ let _ = (\"ovf_needle\", \"{dense}\"); }}\n"
            ));
        }
        fx.write(&format!("src/p_{i:02}.rs"), &body);
    }
    for i in 0..4 {
        fx.write(
            &format!("crates/core/src/m_{i:02}.rs"),
            "pub fn f() { ovf_needle(); ovf_needle(); }\n",
        );
    }
    for i in 0..8 {
        let mut body = String::new();
        for j in 0..10 {
            body.push_str(&format!("#[test] fn t_{i}_{j}() {{ ovf_needle(); }}\n"));
        }
        fx.write(&format!("tests/t_{i:02}_test.rs"), &body);
    }
    fx.write(
        "examples/comment_only.rs",
        "pub fn ex() {\n    // ovf_needle\n}\n",
    );
    fx.write("vendor/dep/a.js", "ovf_needle();\n".repeat(20).as_str());

    let out = fx.run(&["search", "ovf_needle", "--budget", "240"]);
    assert!(
        out.contains("more files (8 test): "),
        "non-prod comment-only example file must not be counted as test:\n{out}"
    );
    assert!(
        out.contains("dirs: "),
        "dirs summary must survive enforce_budget:\n{out}"
    );
    let dirs_line = out.lines().find(|l| l.starts_with("dirs: ")).unwrap();
    let p_src = dirs_line
        .find("src/")
        .or_else(|| dirs_line.find("crates/core/"));
    let p_tests = dirs_line.find("tests/");
    assert!(
        p_src.is_some() && p_tests.is_some() && p_src.unwrap() < p_tests.unwrap(),
        "prod dirs must sort before tests/ despite tests/ having more matches: {dirs_line}"
    );
    if let Some(p_vendor) = dirs_line.find("vendor/dep/") {
        assert!(p_tests.unwrap() < p_vendor, "{dirs_line}");
    }

    let files_ovf = fx.run(&[
        "search",
        "ovf_needle",
        "--output",
        "files",
        "--budget",
        "140",
    ]);
    assert!(
        !file_order(&files_ovf).is_empty(),
        "overflowing --output files must keep top-ranked ==> entries:\n{files_ovf}"
    );
    assert!(files_ovf.contains("more files"), "{files_ovf}");
    assert!(files_ovf.contains("dirs: "), "{files_ovf}");

    let ws = speedread::workspace::Workspace::new(vec![fx.dir.clone()], false, false).unwrap();
    let engine = speedread::engine::Engine::new(ws, speedread::engine::Config::default());
    let stopped = speedread::search::search(
        &engine,
        &speedread::search::SearchRequest {
            pattern: "ovf_needle".into(),
            paths: Vec::new(),
            globs: Vec::new(),
            literal: false,
            word: false,
            case: speedread::search::Case::Smart,
            context: 0,
            output: speedread::search::Output::Files,
            budget: Some(8000),
            max_matches: 10,
            ast: false,
            lang: None,
            code_only: false,
        },
    );
    assert!(stopped.contains("stopped at 10"), "{stopped}");
    assert!(
        stopped.contains("dirs: "),
        "stopped scan must emit dirs summary:\n{stopped}"
    );
}

#[test]
fn zero_schema_cost_search_diagnostics() {
    let fx = Fx::new("diag");
    fx.write(
        "src/a.rs",
        "pub fn a() {\n    // only_in_comment\n    let s = \"only_in_comment\";\n    let _ = s;\n}\n",
    );
    fx.write("src/b.rs", "pub fn b() {\n    // only_in_comment\n}\n");
    std::fs::create_dir_all(fx.dir.join("empty_dir")).unwrap();

    let hidden = fx.run(&["search", "--code-only", "only_in_comment"]);
    assert!(
        hidden.starts_with("0 code matches (3 matches in 2 files hidden by code_only=true)"),
        "{hidden}"
    );
    assert!(!hidden.starts_with("No matches"), "{hidden}");

    let truly_none = fx.run(&["search", "--code-only", "does_not_exist_zz"]);
    assert!(
        truly_none.starts_with("No matches for /does_not_exist_zz/"),
        "{truly_none}"
    );

    let bad_glob = fx.run(&["search", "only_in_comment", "--glob", "*.xyz"]);
    assert!(
        bad_glob.contains("0 files matched globs [*.xyz]"),
        "{bad_glob}"
    );

    let empty_path = fx.run(&["search", "only_in_comment", "empty_dir"]);
    assert!(
        empty_path.contains("0 searchable files matched path filter"),
        "{empty_path}"
    );

    let lit_alt = fx.run(&["search", "--literal", "pub|fn"]);
    assert!(lit_alt.starts_with("No matches for /pub|fn/"), "{lit_alt}");
    assert!(
        lit_alt.contains("literal=true searches exact text"),
        "{lit_alt}"
    );

    let lit_space = fx.run(&["search", "--literal", "pub missing"]);
    assert!(
        lit_space.contains("literal=true searches exact text"),
        "{lit_space}"
    );

    let lit_plain = fx.run(&["search", "--literal", "zzzz_absent"]);
    assert!(
        !lit_plain.contains("literal=true searches exact text"),
        "{lit_plain}"
    );
}

#[test]
fn numbers_budget_emits_named_symbol_elision_markers() {
    let fx = Fx::new("named-elision");
    let mut body = String::new();
    for i in 0..45 {
        body.push_str(&format!(
            "pub fn handler_{i:02}() {{\n    let msg = \"elide_needle_zz padding_{i:02} 0123456789abcdef0123456789abcdef\";\n    let _ = msg;\n}}\n"
        ));
    }
    fx.write("src/handlers.rs", &body);

    let out = fx.run(&["search", "elide_needle_zz", "--budget", "320"]);
    let elision_line = out
        .lines()
        .find(|l| l.contains("more in this file"))
        .unwrap_or_else(|| panic!("expected named elision marker:\n{out}"));
    assert!(
        elision_line.contains("(in handler_"),
        "expected named sym:line list in elision marker: {elision_line}\nfull:\n{out}"
    );
    assert!(
        elision_line.contains("; read src/handlers.rs#handler_"),
        "expected direct read pointer in elision marker: {elision_line}"
    );
    let list_part = elision_line
        .split("(in ")
        .nth(1)
        .and_then(|s| s.split(';').next())
        .unwrap();
    let targets: Vec<&str> = list_part.split(", ").collect();
    assert!(
        !targets.is_empty() && targets.len() <= 5,
        "expected 1..=5 named targets: {targets:?}"
    );
    for t in &targets {
        let (sym, line) = t
            .split_once(':')
            .unwrap_or_else(|| panic!("expected sym:line target, got {t}"));
        assert!(sym.starts_with("handler_"), "{t}");
        assert!(line.parse::<u32>().is_ok(), "{t}");
    }
}

#[test]
fn tier_weighted_budget_prevents_noisy_file_starvation_and_cliffs_weak_tail() {
    let fx = Fx::new("tier-budget");
    let mut noisy = String::from("pub fn tier_needle_zz() {\n    let _ = 1;\n}\n");
    for i in 0..299 {
        noisy.push_str(&format!(
            "pub fn noisy_caller_{i:03}() {{ tier_needle_zz(); }}\n"
        ));
    }
    fx.write("src/a_noisy.rs", &noisy);
    fx.write(
        "src/b_core.rs",
        "pub struct Core;\nimpl Core {\n    pub fn tier_needle_zz(&self) -> usize { 1 }\n}\n",
    );
    fx.write(
        "src/c_router.rs",
        "pub fn route() {\n    tier_needle_zz();\n}\n",
    );
    fx.write(
        "src/d_service.rs",
        "pub fn serve() {\n    tier_needle_zz();\n}\n",
    );
    fx.write(
        "tests/lit_test.rs",
        "#[test]\nfn check_msg() {\n    let _ = \"tier_needle_zz\";\n}\n",
    );
    fx.write("docs/guide.md", "# tier_needle_zz\n\nDocumentation.\n");
    fx.write(
        "vendor/third_party.js",
        "export function tier_needle_zz() { return 1; }\n",
    );

    let out = fx.run(&["search", "tier_needle_zz", "--budget", "600"]);
    let shown = file_order(&out);
    for expected in [
        "src/a_noisy.rs",
        "src/b_core.rs",
        "src/c_router.rs",
        "src/d_service.rs",
    ] {
        assert!(
            shown.iter().any(|p| p == expected),
            "expected {expected} inline without starvation; shown={shown:?}\n{out}"
        );
    }
    assert!(
        out.contains("more in this file (in noisy_caller_"),
        "noisy file should emit named elision marker:\n{out}"
    );
    assert!(
        !shown.iter().any(|p| p == "vendor/third_party.js"),
        "weak vendor tail should cliff to overflow when strong prod fills budget:\n{out}"
    );
    assert!(
        out.contains("more files"),
        "cliffed weak tail should appear in overflow:\n{out}"
    );
    assert!(out.contains("dirs: "), "{out}");

    let slack_fx = Fx::new("tier-slack");
    slack_fx.write("src/a.rs", "pub fn slack_needle_zz() {}\n");
    slack_fx.write("docs/readme.md", "Mentions slack_needle_zz here.\n");
    let slack = slack_fx.run(&["search", "slack_needle_zz", "--budget", "8000"]);
    assert!(
        file_order(&slack).contains(&"docs/readme.md".to_string()),
        "ample slack should keep weak tail inline:\n{slack}"
    );

    let clamp_fx = Fx::new("tier-clamp");
    let mut prod = String::new();
    for i in 0..8 {
        prod.push_str(&format!(
            "pub fn prod_step_{i:02}() {{ clamp_needle_zz(); let _ = \"prod_context_payload_{i:02}\"; }}\n"
        ));
    }
    clamp_fx.write("src/prod.rs", &prod);
    let mut big_test = String::new();
    for i in 0..40 {
        big_test.push_str(&format!(
            "#[test]\nfn test_case_{i:02}() {{ clamp_needle_zz(); }}\n"
        ));
    }
    clamp_fx.write("tests/big_test.rs", &big_test);
    clamp_fx.write(
        "tests/extra_test.rs",
        "#[test]\nfn extra_case() { clamp_needle_zz(); }\n",
    );
    let clamped = clamp_fx.run(&["search", "clamp_needle_zz", "--budget", "760"]);
    let clamp_shown = file_order(&clamped);
    assert!(
        clamp_shown.contains(&"src/prod.rs".to_string()),
        "prod file must render inline:\n{clamped}"
    );
    assert!(
        clamp_shown.contains(&"tests/big_test.rs".to_string()),
        "large test file should be clamped and rendered inline instead of rejected:\n{clamped}"
    );
    assert!(
        clamped.contains("more in this file (in test_case_"),
        "clamped large test file should emit named elision marker:\n{clamped}"
    );
}

#[test]
fn parsed_overflow_includes_symbols_when_budget_permits_and_keeps_footer_when_tight() {
    let fx = Fx::new("overflow-syms");
    for i in 0..8 {
        let mut body = String::new();
        for j in 0..12 {
            body.push_str(&format!(
                "pub fn alpha_{i}_{j}() {{ ovf_sym_needle(); /* padding_0123456789abcdef */ }}\n"
            ));
        }
        fx.write(&format!("src/mod_{i:02}.rs"), &body);
    }
    let out = fx.run(&["search", "ovf_sym_needle", "--budget", "500"]);
    let more_line = out
        .lines()
        .find(|l| l.starts_with("… "))
        .unwrap_or_else(|| panic!("expected overflow line:\n{out}"));
    assert!(
        more_line.contains("alpha_"),
        "parsed overflow entry should include hit symbol names when budget allows: {more_line}\n{out}"
    );
    assert!(out.contains("dirs: "), "{out}");

    let tight = fx.run(&["search", "ovf_sym_needle", "--budget", "200"]);
    let tight_more = tight
        .lines()
        .find(|l| l.starts_with("… "))
        .unwrap_or_else(|| panic!("expected overflow line under tight budget:\n{tight}"));
    assert!(
        tight_more.contains("src/mod_"),
        "first overflow file pointer must never be dropped: {tight_more}\n{tight}"
    );
    assert!(
        tight.contains("dirs: "),
        "dirs summary must survive under tight budget:\n{tight}"
    );
}

#[test]
fn module_qualified_find_definitions_and_wrong_qualifier_hints() {
    let fx = Fx::new("mod-qual-defs");
    fx.write(
        "src/pkg/alpha.rs",
        "pub struct Widget;\nimpl Widget {\n    pub fn render(&self) -> usize {\n        1\n    }\n}\n",
    );
    fx.write(
        "src/pkg/beta.rs",
        "pub struct Widget;\nimpl Widget {\n    pub fn render(&self) -> usize {\n        2\n    }\n}\n",
    );
    fx.write(
        "src/net/mod.rs",
        "pub struct Client;\nimpl Client {\n    pub fn send(&self) -> usize {\n        3\n    }\n}\n",
    );
    fx.write("src/foo.rs", "pub struct Bar {\n    pub x: usize,\n}\n");
    fx.write("src/other.rs", "pub struct Bar {\n    pub y: usize,\n}\n");
    fx.write("src/calc.py", "def compute(a, b):\n    return a + b\n");
    fx.write(
        "src/real_mod.rs",
        "pub struct RealOwner;\nimpl RealOwner {\n    pub fn unique_action(&self) {\n        let _ = 1;\n    }\n}\n",
    );

    let ws = speedread::workspace::Workspace::new(vec![fx.dir.clone()], false, false).unwrap();
    let engine = speedread::engine::Engine::new(ws, speedread::engine::Config::default());

    let (hits, total) =
        speedread::search::find_definitions(&engine, &fx.dir, "pkg.alpha.Widget.render", 10);
    assert_eq!(total, 1);
    assert_eq!(engine.ws.display(&hits[0].0.path), "src/pkg/alpha.rs");
    assert_eq!(hits[0].1.qualified_name(hits[0].2), "Widget.render");

    let (mod_hits, mod_total) =
        speedread::search::find_definitions(&engine, &fx.dir, "net.Client.send", 10);
    assert_eq!(mod_total, 1);
    assert_eq!(engine.ws.display(&mod_hits[0].0.path), "src/net/mod.rs");

    let (crate_hits, crate_total) =
        speedread::search::find_definitions(&engine, &fx.dir, "crate::foo::Bar", 10);
    assert_eq!(crate_total, 1);
    assert_eq!(engine.ws.display(&crate_hits[0].0.path), "src/foo.rs");

    let (arity_hits, arity_total) =
        speedread::search::find_definitions(&engine, &fx.dir, "calc:compute/2", 10);
    assert_eq!(arity_total, 1);
    assert_eq!(engine.ws.display(&arity_hits[0].0.path), "src/calc.py");

    let (miss_hits, miss_total, hint) = speedread::search::find_definitions_with_hints(
        &engine,
        &fx.dir,
        "WrongOwner.unique_action",
        10,
    );
    assert!(miss_hits.is_empty());
    assert_eq!(miss_total, 0);
    let hint = hint.expect("expected wrong-qualifier near-match hint");
    assert!(
        hint.contains("Did you mean: RealOwner.unique_action (src/real_mod.rs:3)"),
        "{hint}"
    );
    assert_eq!(
        speedread::search::suggest_workspace_definitions(
            &engine,
            &fx.dir,
            "WrongOwner.unique_action",
            10
        ),
        Some(hint)
    );
}

#[test]
fn search_skips_expanded_binary_extensions() {
    let fx = Fx::new("skip-ext");
    fx.write(
        "src/live.rs",
        "pub fn live() { let _ = \"bin_ext_needle_zz\"; }\n",
    );
    for ext in [
        "swiftmodule",
        "swiftdoc",
        "swiftsourceinfo",
        "storyboardc",
        "profdata",
        "ipa",
        "apk",
        "aar",
        "avif",
        "tif",
        "eot",
        "avi",
        "webm",
        "ogg",
        "flac",
        "m4a",
        "m4v",
        "mkv",
        "tar",
        "lib",
        "obj",
        "pyo",
        "pdb",
        "sqlite3",
        "realm",
    ] {
        fx.write(&format!("blobs/artifact.{ext}"), "bin_ext_needle_zz\n");
    }

    let out = fx.run(&["search", "bin_ext_needle_zz"]);
    assert_eq!(file_order(&out), vec!["src/live.rs".to_string()], "{out}");
}

#[test]
fn read_workspace_symbol_surfaces_did_you_mean_hint() {
    let fx = Fx::new("read-ws-hint");
    fx.write(
        "src/real_mod.rs",
        "pub struct RealOwner;\nimpl RealOwner {\n    pub fn unique_action(&self) {\n        let _ = 1;\n    }\n}\n",
    );

    let miss_qual = fx.run(&["read", "#WrongOwner.unique_action"]);
    assert!(
        miss_qual.contains("no definition found in")
            && miss_qual.contains("Did you mean: RealOwner.unique_action (src/real_mod.rs:3)"),
        "{miss_qual}"
    );

    let miss_plain = fx.run(&["read", "#completely_absent_symbol_zz"]);
    assert!(
        miss_plain.contains("no definition found in")
            && miss_plain.contains("(try search)")
            && !miss_plain.contains("Did you mean:"),
        "{miss_plain}"
    );
}

#[test]
fn shared_prefix_dual_layout_groups_only_when_tokens_drop() {
    let fx = Fx::new("dual-layout");
    let prefix = "crates/foo/internal/bar";
    for name in ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs"] {
        fx.write(
            &format!("{prefix}/{name}"),
            "pub fn work() {\n    mono_group_needle_zz();\n    mono_group_needle_zz();\n}\n",
        );
    }

    let ws = speedread::workspace::Workspace::new(vec![fx.dir.clone()], false, false).unwrap();
    let engine = speedread::engine::Engine::new(ws, speedread::engine::Config::default());

    let files_out = fx.run(&["search", "mono_group_needle_zz", "--output", "files"]);
    let grouped_line = files_out
        .lines()
        .find(|l| l.starts_with("crates/foo/internal/bar/: "))
        .unwrap_or_else(|| panic!("expected grouped directory line:\n{files_out}"));
    for name in [
        "a.rs (2)", "b.rs (2)", "c.rs (2)", "d.rs (2)", "e.rs (2)", "f.rs (2)",
    ] {
        assert!(grouped_line.contains(name), "{grouped_line}");
    }
    assert!(!files_out.contains("@1+"), "{files_out}");
    let flat_equiv = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs"]
        .iter()
        .map(|n| format!("{prefix}/{n} (2)\n"))
        .collect::<String>();
    assert!(
        engine.estimate(grouped_line.as_bytes()) + 2 < engine.estimate(flat_equiv.as_bytes()),
        "grouped layout must strictly save tokens over flat: {grouped_line}"
    );

    for i in 0..8 {
        let mut body = String::new();
        for j in 0..6 {
            body.push_str(&format!(
                "pub fn f_{i}_{j}() {{ ovf_mono_needle_zz(); /* pad_0123456789abcdef */ }}\n"
            ));
        }
        fx.write(&format!("crates/alpha/deep/service/mod_{i:02}.rs"), &body);
    }
    let ovf_out = fx.run(&["search", "ovf_mono_needle_zz", "--budget", "240"]);
    let more_line = ovf_out
        .lines()
        .find(|l| l.starts_with("… "))
        .unwrap_or_else(|| panic!("expected overflow line:\n{ovf_out}"));
    assert!(
        more_line.contains("crates/alpha/deep/service/: "),
        "shared-prefix overflow should group directory:\n{more_line}"
    );
    assert!(!more_line.contains("@1+"), "{more_line}");

    let scattered = Fx::new("dual-scattered");
    for dir in ["alpha/x", "beta/y", "gamma/z", "delta/w"] {
        scattered.write(
            &format!("{dir}/item.rs"),
            "pub fn f() { scattered_needle_zz(); }\n",
        );
    }
    let scat_files = scattered.run(&["search", "scattered_needle_zz", "--output", "files"]);
    assert_eq!(file_order(&scat_files).len(), 4, "{scat_files}");
    assert!(!scat_files.contains("/: "), "{scat_files}");

    let few = Fx::new("dual-few");
    for name in ["a.rs", "b.rs", "c.rs"] {
        few.write(
            &format!("{prefix}/{name}"),
            "pub fn f() { few_prefix_needle_zz(); }\n",
        );
    }
    let few_files = few.run(&["search", "few_prefix_needle_zz", "--output", "files"]);
    assert_eq!(file_order(&few_files).len(), 3, "{few_files}");
    assert!(!few_files.contains("/: "), "{few_files}");

    let short = Fx::new("dual-short");
    for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
        short.write(
            &format!("src/{name}"),
            "pub fn f() { short_prefix_needle_zz(); }\n",
        );
    }
    let short_files = short.run(&["search", "short_prefix_needle_zz", "--output", "files"]);
    assert_eq!(file_order(&short_files).len(), 4, "{short_files}");
    assert!(!short_files.contains("src/: "), "{short_files}");
}

#[test]
fn search_debug_env_is_zero_cost_when_unset_and_emits_jsonl_when_enabled() {
    let fx = Fx::new("search-debug");
    fx.write(
        "src/core.rs",
        "pub fn dbg_needle_zz() -> usize {\n    1\n}\n",
    );
    fx.write(
        "tests/core_test.rs",
        "#[test]\nfn t() {\n    let _ = dbg_needle_zz();\n}\n",
    );

    let unset = Command::new(env!("CARGO_BIN_EXE_speedread"))
        .arg("--root")
        .arg(&fx.dir)
        .args(["search", "dbg_needle_zz"])
        .env_remove("SPEEDREAD_SEARCH_DEBUG")
        .current_dir("/")
        .output()
        .unwrap();
    assert!(unset.status.success());
    assert!(
        unset.stderr.is_empty(),
        "unset SPEEDREAD_SEARCH_DEBUG must emit nothing to stderr: {}",
        String::from_utf8_lossy(&unset.stderr)
    );

    let enabled = Command::new(env!("CARGO_BIN_EXE_speedread"))
        .arg("--root")
        .arg(&fx.dir)
        .args(["search", "dbg_needle_zz"])
        .env("SPEEDREAD_SEARCH_DEBUG", "1")
        .current_dir("/")
        .output()
        .unwrap();
    assert!(enabled.status.success());
    assert_eq!(
        unset.stdout, enabled.stdout,
        "SPEEDREAD_SEARCH_DEBUG=1 must keep stdout byte-identical"
    );
    let stderr = String::from_utf8(enabled.stderr).unwrap();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "expected single JSONL line:\n{stderr}");
    let v: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(v["pattern"], "dbg_needle_zz");
    assert_eq!(v["parsed_files"], 2);
    assert_eq!(v["pending_files"], 0);
    assert_eq!(v["rendered_files"], 2);
    assert_eq!(v["overflow_files"], 0);
    assert_eq!(v["cutoff_reason"], "none");
    assert!(v["tier_counts"].is_object(), "{v}");
    assert_eq!(v["allocations"].as_array().unwrap().len(), 2, "{v}");
}
