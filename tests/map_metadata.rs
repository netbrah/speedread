use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use speedread::engine::{Config, Engine};
use speedread::map::{MapRequest, map};
use speedread::workspace::Workspace;

struct Fx {
    dir: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "speedread-map-meta-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            dir: dir.canonicalize().unwrap(),
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, content).unwrap();
    }

    fn mkdir(&self, rel: &str) {
        std::fs::create_dir_all(self.dir.join(rel)).unwrap();
    }

    fn map_with(&self, symbols: bool, depth: Option<usize>, budget: Option<usize>) -> String {
        let ws = Workspace::new(vec![self.dir.clone()], false, false).unwrap();
        let engine = Engine::new(ws, Config::default());
        map(
            &engine,
            &MapRequest {
                path: None,
                depth,
                symbols,
                globs: Vec::new(),
                budget,
            },
        )
    }

    fn map_globs(&self, globs: Vec<&str>, symbols: bool) -> String {
        let ws = Workspace::new(vec![self.dir.clone()], false, false).unwrap();
        let engine = Engine::new(ws, Config::default());
        map(
            &engine,
            &MapRequest {
                path: None,
                depth: None,
                symbols,
                globs: globs.into_iter().map(String::from).collect(),
                budget: Some(3000),
            },
        )
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn line_for<'a>(out: &'a str, needle: &str) -> &'a str {
    out.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("missing line containing {needle:?} in:\n{out}"))
}

#[test]
fn public_first_ordering_across_rust_ts_python_and_go() {
    let fx = Fx::new("public-first");

    let mut rust_src =
        String::from("#[cfg(test)]\nmod tests {\n    #[test]\n    fn inside() {}\n}\n\n");
    for i in 0..20 {
        rust_src.push_str(&format!(
            "fn private_helper_long_name_{i:02}() -> usize {{ {i} }}\n"
        ));
    }
    rust_src.push_str(
        "pub struct PublicApi;\n\
         impl PublicApi {\n    pub fn run(&self) {}\n}\n\
         pub fn entry_point() {}\n\
         #[test]\nfn top_level_test() {}\n",
    );
    fx.write("src/api.rs", &rust_src);

    fx.write(
        "src/client.ts",
        "function localHelper() { return 1; }\n\
         test('client test', () => {});\n\
         const internalCache = () => {};\n\
         export class HttpClient {\n  get() {}\n}\n\
         export function createClient() { return new HttpClient(); }\n",
    );

    fx.write(
        "src/pipeline.py",
        "def _private_step():\n    return 1\n\n\
         def test_pipeline_runs():\n    assert True\n\n\
         class Pipeline:\n    def execute(self):\n        pass\n\n\
         def run_pipeline():\n    return Pipeline()\n",
    );

    fx.write(
        "src/auth.go",
        "package auth\n\n\
         func helperToken() string { return \"\" }\n\n\
         func TestVerifyToken(t *testing.T) {}\n\n\
         type Verifier struct{}\n\n\
         func Verify() bool { return true }\n",
    );

    let out = fx.map_with(true, None, Some(3000));

    let rs_line = line_for(&out, "api.rs ");
    let rs_syms = rs_line.split_once(": ").unwrap().1;
    assert!(
        rs_syms.starts_with("PublicApi, entry_point, PublicApi, private_helper_long_name_00"),
        "expected Rust pub -> unknown(impl) -> private ordering with overflow, got:\n{rs_line}"
    );
    assert!(
        rs_syms.contains(", +"),
        "expected overflow counter: {rs_line}"
    );
    assert!(
        !rs_syms.contains("top_level_test") && !rs_syms.contains("tests"),
        "expected test symbols pushed past cap: {rs_line}"
    );

    let ts_line = line_for(&out, "client.ts ");
    let ts_syms = ts_line.split_once(": ").unwrap().1;
    let p_class = ts_syms.find("HttpClient").unwrap();
    let p_fn = ts_syms.find("createClient").unwrap();
    let p_local = ts_syms.find("localHelper").unwrap();
    let p_test = ts_syms.find("client test").unwrap();
    assert!(
        p_class < p_fn && p_fn < p_local && p_local < p_test,
        "expected TS exported -> local -> test ordering: {ts_line}"
    );

    let py_line = line_for(&out, "pipeline.py ");
    let py_syms = py_line.split_once(": ").unwrap().1;
    let p_cls = py_syms.find("Pipeline").unwrap();
    let p_run = py_syms.find("run_pipeline").unwrap();
    let p_priv = py_syms.find("_private_step").unwrap();
    let p_test = py_syms.find("test_pipeline_runs").unwrap();
    assert!(
        p_cls < p_run && p_run < p_priv && p_priv < p_test,
        "expected Python public -> private -> test ordering: {py_line}"
    );

    let go_line = line_for(&out, "auth.go ");
    let go_syms = go_line.split_once(": ").unwrap().1;
    let p_type = go_syms.find("Verifier").unwrap();
    let p_verify = go_syms.find("Verify").unwrap();
    let p_helper = go_syms.find("helperToken").unwrap();
    let p_test = go_syms.find("TestVerifyToken").unwrap();
    assert!(
        p_type < p_verify && p_verify < p_helper && p_helper < p_test,
        "expected Go exported -> unexported -> Test* ordering: {go_line}"
    );
}

#[test]
fn module_doc_rendered_when_symbols_enabled_and_clipped_cleanly() {
    let fx = Fx::new("module-doc");
    fx.write(
        "src/engine.rs",
        "//! Fast query planner for distributed indexes.\n//! Second sentence ignored.\n\npub fn plan() {}\n",
    );
    fx.write(
        "src/longdoc.rs",
        "//! This module provides an intentionally verbose summary sentence that definitely exceeds seventy two characters in total length.\n\npub fn alpha() {}\n",
    );
    fx.write(
        "src/only_doc.rs",
        "//! Re-export facade with no definitions.\n",
    );
    fx.write(
        "src/store.go",
        "// Package store manages durable key-value snapshots.\npackage store\n\nfunc Open() {}\n",
    );
    fx.write(
        "src/worker.py",
        "\"\"\"Background job dispatcher for async queues.\"\"\"\n\ndef dispatch():\n    pass\n",
    );

    let with_syms = fx.map_with(true, None, Some(3000));
    let rs_line = line_for(&with_syms, "engine.rs ");
    assert!(
        rs_line.contains("\"Fast query planner for distributed indexes.\": plan"),
        "{rs_line}"
    );

    let long_line = line_for(&with_syms, "longdoc.rs ");
    let quoted_start = long_line.find('"').unwrap() + 1;
    let quoted_end = long_line[quoted_start..].find('"').unwrap() + quoted_start;
    let snippet = &long_line[quoted_start..quoted_end];
    assert!(
        snippet.chars().count() <= 72 && snippet.ends_with('…'),
        "expected <= 72 char clipped snippet, got ({} chars): {snippet:?}",
        snippet.chars().count()
    );

    let only_doc_line = line_for(&with_syms, "only_doc.rs ");
    assert!(
        only_doc_line.ends_with("\"Re-export facade with no definitions.\""),
        "{only_doc_line}"
    );

    let go_line = line_for(&with_syms, "store.go ");
    assert!(
        go_line.contains("\"Package store manages durable key-value snapshots.\": Open"),
        "{go_line}"
    );

    let py_line = line_for(&with_syms, "worker.py ");
    assert!(
        py_line.contains("\"Background job dispatcher for async queues.\": dispatch"),
        "{py_line}"
    );

    let without_syms = fx.map_with(false, None, Some(3000));
    assert!(
        !without_syms.contains("Fast query planner"),
        "module_doc should not appear when symbols=false:\n{without_syms}"
    );
}

#[test]
fn worktree_markers_for_branch_and_detached_sha_without_git() {
    let fx = Fx::new("worktree");
    let git_meta = Fx::new("git-meta");

    git_meta.write(
        "worktrees/root-wt/HEAD",
        "ref: refs/heads/feat/phase3-map\n",
    );
    git_meta.write("worktrees/root-wt/commondir", "../..\n");
    git_meta.write(
        "worktrees/root-wt/gitdir",
        &format!("{}\n", fx.dir.join(".git").display()),
    );

    git_meta.write(
        "worktrees/sub-branch/HEAD",
        "ref: refs/heads/fix/login-flow\n",
    );
    git_meta.write("worktrees/sub-branch/commondir", "../..\n");
    git_meta.write(
        "worktrees/sub-branch/gitdir",
        &format!("{}\n", fx.dir.join("wt-branch/.git").display()),
    );

    git_meta.write(
        "worktrees/sub-detached/HEAD",
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b\n",
    );
    git_meta.write("worktrees/sub-detached/commondir", "../..\n");
    git_meta.write(
        "worktrees/sub-detached/gitdir",
        &format!("{}\n", fx.dir.join("wt-detached/.git").display()),
    );

    git_meta.write("other-repo/.git/HEAD", "ref: refs/heads/secret-branch\n");

    fx.write(
        ".git",
        &format!(
            "gitdir: {}\n",
            git_meta.dir.join("worktrees/root-wt").display()
        ),
    );
    fx.write("src/lib.rs", "pub fn root_fn() {}\n");

    fx.write(
        "wt-branch/.git",
        &format!(
            "gitdir: {}\n",
            git_meta.dir.join("worktrees/sub-branch").display()
        ),
    );
    fx.write("wt-branch/src/lib.rs", "pub fn b() {}\n");

    fx.write(
        "wt-detached/.git",
        &format!(
            "gitdir: {}\n",
            git_meta.dir.join("worktrees/sub-detached").display()
        ),
    );
    fx.write("wt-detached/README.md", "# detached\n");

    fx.write(
        "crafted-wt/.git",
        &format!(
            "gitdir: {}\n",
            git_meta.dir.join("other-repo/.git").display()
        ),
    );
    fx.write("crafted-wt/note.txt", "no back-pointer\n");

    fx.write(
        "submodules/vendor-lib/.git",
        "gitdir: ../../.git/modules/vendor-lib\n",
    );
    fx.write("submodules/vendor-lib/lib.rs", "pub fn sub() {}\n");
    git_meta.write("modules/vendor-lib/HEAD", "ref: refs/heads/sub-main\n");
    fx.write(
        "submod-abs/.git",
        &format!(
            "gitdir: {}\n",
            git_meta.dir.join("modules/vendor-lib").display()
        ),
    );
    fx.write("submod-abs/lib.rs", "pub fn sub_abs() {}\n");

    fx.mkdir("normal-repo/.git");
    fx.write("normal-repo/main.rs", "fn main() {}\n");

    fx.write("broken-wt/.git", "gitdir: /path/does/not/exist\n");
    fx.write("broken-wt/info.txt", "ok\n");

    let out = fx.map_with(false, None, Some(3000));
    let header = out.lines().next().unwrap();
    assert!(
        header.contains("[worktree: feat/phase3-map]"),
        "expected root worktree marker in header:\n{header}"
    );

    let wt_branch_line = line_for(&out, "wt-branch/");
    assert!(
        wt_branch_line.contains("wt-branch/ [worktree: fix/login-flow]"),
        "{wt_branch_line}"
    );

    let wt_det_line = line_for(&out, "wt-detached/");
    assert!(
        wt_det_line.contains("wt-detached/ [worktree: 9f86d08]"),
        "{wt_det_line}"
    );

    let crafted_line = line_for(&out, "crafted-wt/");
    assert!(
        !crafted_line.contains("[worktree:") && !out.contains("secret-branch"),
        "{out}"
    );

    let submod_line = line_for(&out, "vendor-lib/");
    assert!(!submod_line.contains("[worktree:"), "{submod_line}");

    let submod_abs_line = line_for(&out, "submod-abs/");
    assert!(
        !submod_abs_line.contains("[worktree:") && !out.contains("sub-main"),
        "{out}"
    );

    let normal_line = line_for(&out, "normal-repo/");
    assert!(!normal_line.contains("[worktree:"), "{normal_line}");

    let broken_line = line_for(&out, "broken-wt/");
    assert!(!broken_line.contains("[worktree:"), "{broken_line}");
}

#[test]
fn manifest_markers_for_cargo_node_go_and_python_expanded_and_collapsed() {
    let fx = Fx::new("manifests");

    fx.write(
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\n  \"crates/core\",\n  \"crates/cli\",\n]\n",
    );

    fx.write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\n",
    );
    fx.write("crates/core/src/lib.rs", "pub fn core() {}\n");

    fx.write(
        "crates/cli/Cargo.toml",
        "[package]\nname = \"ripgrep\"\nversion = \"0.1.0\"\n",
    );
    fx.write("crates/cli/src/main.rs", "fn main() {}\n");

    fx.write(
        "crates/hybrid/Cargo.toml",
        "[package]\nname = \"hybrid\"\nversion = \"0.1.0\"\n",
    );
    fx.write("crates/hybrid/src/lib.rs", "pub fn h() {}\n");
    fx.write("crates/hybrid/src/main.rs", "fn main() {}\n");

    fx.write(
        "web/package.json",
        "{\n  \"name\": \"web-monorepo\",\n  \"workspaces\": [\"apps/*\"]\n}\n",
    );
    fx.write(
        "web/apps/portal/package.json",
        "{\n  \"author\": {\"name\": \"ignored\"},\n  \"name\": \"@acme/portal\"\n}\n",
    );
    fx.write("web/apps/portal/index.ts", "export const ok = true;\n");

    fx.write(
        "services/auth/go.mod",
        "module github.com/acme/auth\n\ngo 1.22\n",
    );
    fx.write("services/auth/main.go", "package main\nfunc main() {}\n");

    fx.write(
        "ml/pyproject.toml",
        "[project]\nname = \"ml-trainer\"\nversion = \"1.0.0\"\n",
    );
    fx.write("ml/train.py", "def train():\n    pass\n");

    let expanded = fx.map_with(false, None, Some(3000));
    let header = expanded.lines().next().unwrap();
    assert!(
        header.contains("[rust workspace, 2 members]"),
        "expected root workspace marker:\n{header}"
    );
    assert!(
        line_for(&expanded, "core/").contains("core/ [rust: core-lib, lib]"),
        "{expanded}"
    );
    assert!(
        line_for(&expanded, "cli/").contains("cli/ [rust: ripgrep, bin]"),
        "{expanded}"
    );
    assert!(
        line_for(&expanded, "hybrid/").contains("hybrid/ [rust: hybrid, lib+bin]"),
        "{expanded}"
    );
    assert!(
        line_for(&expanded, "web/").contains("web/ [node workspace: web-monorepo]"),
        "{expanded}"
    );
    assert!(
        line_for(&expanded, "portal/").contains("portal/ [ts/js: @acme/portal]"),
        "{expanded}"
    );
    assert!(
        line_for(&expanded, "services/auth/").contains("services/auth/ [go: github.com/acme/auth]"),
        "{expanded}"
    );
    assert!(
        line_for(&expanded, "ml/").contains("ml/ [py: ml-trainer]"),
        "{expanded}"
    );

    let collapsed = fx.map_with(false, Some(1), Some(3000));
    assert!(
        line_for(&collapsed, "web/").contains("web/ [node workspace: web-monorepo] ("),
        "expected marker on collapsed dir:\n{collapsed}"
    );
    assert!(
        line_for(&collapsed, "ml/").contains("ml/ [py: ml-trainer] ("),
        "expected marker on collapsed dir:\n{collapsed}"
    );
    assert!(
        line_for(&collapsed, "services/auth/")
            .contains("services/auth/ [go: github.com/acme/auth] ("),
        "expected marker on collapsed chain dir:\n{collapsed}"
    );

    let filtered = fx.map_globs(vec!["*.rs"], false);
    assert!(
        line_for(&filtered, "core/").contains("core/ [rust: core-lib, lib]"),
        "expected crate marker even when Cargo.toml is filtered out by globs:\n{filtered}"
    );
}

#[test]
fn source_directories_expand_before_evals_scripts_generated_and_migrations() {
    let fx = Fx::new("priority");

    for i in 0..4 {
        fx.write(&format!("src/mod_{i}.rs"), &format!("pub fn s{i}() {{}}\n"));
    }
    fx.write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
    );
    for i in 0..3 {
        fx.write(
            &format!("crates/core/src/c_{i}.rs"),
            &format!("pub fn c{i}() {{}}\n"),
        );
    }

    for (dir, count) in [
        ("evals", 40),
        ("scripts", 30),
        ("generated", 30),
        ("migrations", 30),
        ("venv", 30),
        ("coverage", 30),
        ("target", 30),
    ] {
        for i in 0..count {
            fx.write(
                &format!("{dir}/item_{i:02}.txt"),
                &format!("payload {dir} {i}\n"),
            );
        }
    }

    let out = fx.map_with(false, None, Some(280));
    assert!(
        out.contains("mod_0.rs"),
        "expected src/ to expand under tight budget:\n{out}"
    );
    assert!(
        out.contains("crates/core/ [rust: core]") && out.contains("c_0.rs"),
        "expected crates/core/src/ to expand under tight budget:\n{out}"
    );
    for deprioritized in [
        "evals/",
        "scripts/",
        "generated/",
        "migrations/",
        "venv/",
        "coverage/",
        "target/",
    ] {
        let line = line_for(&out, deprioritized);
        assert!(
            line.contains("files,"),
            "expected {deprioritized} to stay collapsed under tight budget:\n{out}"
        );
    }
    assert!(
        !out.contains("item_00.txt"),
        "expected non-source files to stay collapsed:\n{out}"
    );
}

#[test]
fn effective_penalty_keeps_evals_src_behind_crates_core() {
    let fx = Fx::new("ancestor-penalty");

    fx.write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
    );
    for i in 0..4 {
        fx.write(
            &format!("crates/core/src/core_{i}.rs"),
            &format!("pub fn core_{i}() {{}}\n"),
        );
    }

    for i in 0..40 {
        fx.write(
            &format!("evals/src/eval_{i:02}.rs"),
            &format!("pub fn eval_{i}() {{}}\n"),
        );
    }
    fx.write("evals/README.md", "# evals\n");

    let out = fx.map_with(false, None, Some(180));
    assert!(
        out.contains("core_0.rs"),
        "expected crates/core/src/ to expand before evals/src/:\n{out}"
    );
    assert!(
        !out.contains("eval_00.rs"),
        "expected evals/src/ to inherit evals/ penalty and stay collapsed:\n{out}"
    );
}

#[test]
fn package_json_edge_cases_and_poetry_fallback_and_symlink_boundary() {
    let fx = Fx::new("manifest-regressions");

    fx.write("bad-escape/package.json", "{\"name\":\"\\é\"}");
    fx.write("bad-escape/index.js", "export const x = 1;\n");

    let mut huge_pkg = String::from("{\"name\":\"early-name\",\"blob\":\"");
    huge_pkg.push_str(&"a".repeat(20_000));
    huge_pkg.push_str("\"}");
    fx.write("truncated-pkg/package.json", &huge_pkg);
    fx.write("truncated-pkg/index.js", "export const y = 2;\n");

    fx.write(
        "poetry-app/pyproject.toml",
        "[tool.poetry]\nname = \"poetry-fallback\"\n",
    );
    fx.write("poetry-app/app.py", "def main():\n    pass\n");

    #[cfg(unix)]
    let outside = {
        let out_fx = Fx::new("outside-boundary");
        out_fx.write("Cargo.toml", "[package]\nname = \"secret-outside\"\n");
        out_fx.write("package.json", "{\"name\":\"secret-node\"}\n");
        fx.mkdir("linked");
        fx.write("linked/ok.rs", "pub fn ok() {}\n");
        std::os::unix::fs::symlink(
            out_fx.dir.join("Cargo.toml"),
            fx.dir.join("linked/Cargo.toml"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            out_fx.dir.join("package.json"),
            fx.dir.join("linked/package.json"),
        )
        .unwrap();
        out_fx
    };

    let out = fx.map_with(false, None, Some(3000));

    let bad_line = line_for(&out, "bad-escape/");
    assert!(!bad_line.contains("[ts/js:"), "{bad_line}");

    let trunc_line = line_for(&out, "truncated-pkg/");
    assert!(
        trunc_line.contains("truncated-pkg/ [ts/js: early-name]"),
        "{trunc_line}"
    );

    let poetry_line = line_for(&out, "poetry-app/");
    assert!(
        poetry_line.contains("poetry-app/ [py: poetry-fallback]"),
        "{poetry_line}"
    );

    #[cfg(unix)]
    {
        let _ = &outside;
        assert!(
            !out.contains("secret-outside") && !out.contains("secret-node"),
            "symlinked manifests outside workspace must not be surfaced:\n{out}"
        );
    }
}

#[test]
fn dot_directories_stay_collapsed_and_sort_after_source_unless_explicitly_targeted() {
    let fx = Fx::new("dot-dirs-order");
    fx.write(".agents/plugins/demo/plugin.json", "{}\n");
    fx.write(".agents/plugins/demo/rules/rule.md", "# rule\n");
    fx.write(".github/workflows/ci.yml", "name: CI\n");
    fx.write("src/lib.rs", "pub fn alpha() {}\n");
    fx.write("docs/guide.md", "# guide\n");

    let out = fx.map_with(false, None, Some(4000));
    let src_pos = out.find("src/").expect("src/ missing");
    let docs_pos = out.find("docs/").expect("docs/ missing");
    let agents_pos = out.find(".agents/").expect(".agents/ missing");
    let github_pos = out.find(".github/").expect(".github/ missing");
    assert!(
        docs_pos < src_pos && src_pos < agents_pos && agents_pos < github_pos,
        "regular dirs must render ahead of dot-dirs:\n{out}"
    );
    assert!(
        out.contains("lib.rs") && !out.contains("plugin.json") && !out.contains("ci.yml"),
        "dot-dirs should stay collapsed by default while src/ expands:\n{out}"
    );

    let explicit_depth = fx.map_with(false, Some(4), Some(4000));
    assert!(
        explicit_depth.contains("ci.yml"),
        "explicit depth should expand dot-dirs:\n{explicit_depth}"
    );

    let explicit_glob = fx.map_globs(vec![".github/**"], false);
    assert!(
        explicit_glob.contains("ci.yml"),
        "explicit glob should expand matching dot-dirs:\n{explicit_glob}"
    );

    let ws = Workspace::new(vec![fx.dir.clone()], false, false).unwrap();
    let engine = Engine::new(ws, Config::default());
    let targeted = map(
        &engine,
        &MapRequest {
            path: Some(fx.dir.join(".agents").to_string_lossy().into_owned()),
            depth: None,
            budget: Some(4000),
            symbols: false,
            globs: Vec::new(),
        },
    );
    assert!(
        targeted.contains("plugin.json"),
        "mapping directly into a dot-dir must expand it:\n{targeted}"
    );

    let chain_fx = Fx::new("dot-chain-and-neg-glob");
    chain_fx.write("templates/.github/workflows/ci.yml", "name: CI\n");
    chain_fx.write("src/main.rs", "fn main() {}\n");
    let chain_out = chain_fx.map_with(false, None, Some(4000));
    assert!(
        chain_out.contains("main.rs") && !chain_out.contains("ci.yml"),
        "non-dot chain entering a dot-dir should stay collapsed:\n{chain_out}"
    );
    let neg_glob_out = chain_fx.map_globs(vec!["!*.lock"], false);
    assert!(
        neg_glob_out.contains("main.rs") && !neg_glob_out.contains("ci.yml"),
        "exclude-only glob must not auto-expand dot-dirs:\n{neg_glob_out}"
    );
}

#[test]
fn facade_files_stay_visible_under_max_files_and_pnpm_workspace_marker_renders() {
    let fx = Fx::new("facade-and-pnpm");
    fx.write(
        "pnpm-workspace.yaml",
        "packages:\n  - 'packages/*'\n  - 'apps/*'\n",
    );
    for i in 1..=18 {
        fx.write(
            &format!("crates/core/a{i:02}.rs"),
            &format!("pub fn f{i}() {{}}\n"),
        );
    }
    fx.write("crates/core/lib.rs", "pub mod a01;\n");
    fx.write("crates/core/mod.rs", "pub mod a02;\n");

    let out = fx.map_with(false, None, Some(6000));
    assert!(out.contains("[pnpm workspace]"), "{out}");
    assert!(out.contains("lib.rs"), "{out}");
    assert!(out.contains("mod.rs"), "{out}");
    assert!(out.contains("⋯ 6 files more (.rs 6)"), "{out}");
}
