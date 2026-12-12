//! Relationship kinds and evidence in `trace` (docs/specs/05-relationship-kinds.md).

use std::path::PathBuf;
use std::process::Command;

const RUST: &str = "\
pub fn target(x: u32) -> u32 {
    x + 1
}

pub fn direct() -> u32 {
    target(1)
}

pub fn in_closure(items: &[u32]) -> u32 {
    let mut n = 0;
    items.iter().for_each(|i| {
        n += target(*i);
    });
    n
}

pub fn passes(xs: Vec<u32>) -> Vec<u32> {
    xs.into_iter().map(target).collect()
}

pub fn assigns() -> u32 {
    let f = target;
    f(2)
}

pub fn shadow(target: u32) -> u32 {
    consume(target)
}

pub fn rebinds() -> u32 {
    let target = 3;
    consume(target)
}

fn consume(x: u32) -> u32 {
    x
}

pub const LIMIT: u32 = 3;

pub fn uses_limit() -> u32 {
    consume(LIMIT)
}

pub fn only_called() -> u32 {
    1
}

pub fn calls_only() -> u32 {
    only_called()
}
";

const TS: &str = "\
export function authenticate(req: Req): boolean {
  return req.ok;
}

export function register(router: Router) {
  router.post(\"/login\", authenticate, finish);
  const check = authenticate;
  const table = { auth: authenticate };
  reqs.forEach((r) => {
    authenticate(r);
  });
  return authenticate;
}

export function plain(req: Req) {
  return authenticate(req);
}

export function shadowed(authenticate: boolean) {
  log(authenticate);
}

export const arrow = (req: Req) => {
  return authenticate(req);
};
";

const GO: &str = "\
package main

func handle(w Writer) {
	w.Write(\"x\")
}

func setup(mux *Mux) {
	mux.HandleFunc(\"/x\", handle)
	h := handle
	go func() {
		handle(nil)
	}()
	h(nil)
}
";

const PY: &str = "\
def work(item):
    return item * 2


def schedule(pool, items):
    pool.map(work, items)
    callback = work
    run(lambda x: work(x))
    return work


def other(work):
    print(work)
";

const TS_MODEL: &str = "\
export function count(xs: number[]): number {
  return xs.length;
}

export class Mock {
  get ready(): boolean {
    return true;
  }
  run(): void {}
  wire(bus: Bus) {
    bus.on(\"tick\", this.run);
    bus.on(\"ready\", this.ready);
  }
}

export function fields(node: Item, sizes: Set<count>) {
  log(node.count);
  const copy = { count: node.count };
  const n = 7 as count;
  return each(count);
}
";

const RUST_BUILDER: &str = "\
pub struct Builder {
    limit: u32,
}

impl Builder {
    pub fn limit(&self) -> u32 {
        self.limit
    }

    pub fn show(&self) {
        consume(self.limit);
        let f = Builder::limit;
        let g = Self::limit;
        let n = self.limit();
    }
}
";

struct Fx {
    dir: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir =
            std::env::temp_dir().join(format!("speedread-trace-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let dir = dir.canonicalize().unwrap();
        for (rel, text) in [
            ("src/lib.rs", RUST),
            ("src/app.ts", TS),
            ("src/main.go", GO),
            ("src/job.py", PY),
            ("src/model.ts", TS_MODEL),
            ("src/builder.rs", RUST_BUILDER),
        ] {
            std::fs::write(dir.join(rel), text).unwrap();
        }
        Fx { dir }
    }

    fn trace(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_speedread"))
            .arg("--root")
            .arg(&self.dir)
            .arg("trace")
            .args(args)
            .current_dir("/")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The site line for `line` (1-based), without its indentation.
fn site(out: &str, line: u32) -> Option<&str> {
    let prefix = format!("{line}\t");
    out.lines()
        .map(str::trim_start)
        .find(|l| l.starts_with(&prefix))
}

#[test]
fn rust_closures_and_value_uses() {
    let fx = Fx::new("rust");
    let out = fx.trace(&["src/lib.rs#target"]);
    assert_eq!(site(&out, 6), Some("6\ttarget(1)"), "{out}");
    assert_eq!(site(&out, 12), Some("12\tn += target(*i);  λ"), "{out}");
    assert_eq!(
        site(&out, 18),
        Some("18\txs.into_iter().map(target).collect()  → passed to ….map"),
        "{out}"
    );
    assert_eq!(
        site(&out, 22),
        Some("22\tlet f = target;  → assigned"),
        "{out}"
    );
    // A parameter or local of the same name is not the function.
    assert_eq!(site(&out, 27), None, "{out}");
    assert_eq!(site(&out, 32), None, "{out}");
    let summary = out.lines().nth(2).unwrap();
    assert!(
        summary
            .starts_with("2 call sites + 2 passed as value in 4 functions, 1 inside a closure · "),
        "{summary}"
    );
    assert!(
        summary.contains("λ = ") && summary.contains("→ = "),
        "{summary}"
    );
}

#[test]
fn typescript_registration_assignment_return() {
    let fx = Fx::new("ts");
    let out = fx.trace(&["src/app.ts#authenticate"]);
    assert_eq!(
        site(&out, 6),
        Some("6\trouter.post(\"/login\", authenticate, finish);  → passed to router.post"),
        "{out}"
    );
    assert_eq!(
        site(&out, 7),
        Some("7\tconst check = authenticate;  → assigned"),
        "{out}"
    );
    assert_eq!(
        site(&out, 8),
        Some("8\tconst table = { auth: authenticate };  → assigned"),
        "{out}"
    );
    assert_eq!(site(&out, 10), Some("10\tauthenticate(r);  λ"), "{out}");
    assert_eq!(
        site(&out, 12),
        Some("12\treturn authenticate;  → returned"),
        "{out}"
    );
    assert_eq!(
        site(&out, 16),
        Some("16\treturn authenticate(req);"),
        "{out}"
    );
    assert_eq!(site(&out, 20), None, "{out}");
    // An arrow function that is itself the named symbol is not a nested closure.
    assert_eq!(
        site(&out, 24),
        Some("24\treturn authenticate(req);"),
        "{out}"
    );
    // Calls come first within a function.
    let at = |n: u32| out.find(&format!("\n    {n}\t")).unwrap();
    assert!(at(10) < at(6) && at(6) < at(7) && at(8) < at(12), "{out}");
}

#[test]
fn go_and_python() {
    let fx = Fx::new("gopy");
    let go = fx.trace(&["src/main.go#handle"]);
    assert_eq!(
        site(&go, 8),
        Some("8\tmux.HandleFunc(\"/x\", handle)  → passed to mux.HandleFunc"),
        "{go}"
    );
    assert_eq!(site(&go, 9), Some("9\th := handle  → assigned"), "{go}");
    assert_eq!(site(&go, 11), Some("11\thandle(nil)  λ"), "{go}");

    let py = fx.trace(&["src/job.py#work"]);
    assert_eq!(
        site(&py, 6),
        Some("6\tpool.map(work, items)  → passed to pool.map"),
        "{py}"
    );
    assert_eq!(site(&py, 7), Some("7\tcallback = work  → assigned"), "{py}");
    assert_eq!(site(&py, 8), Some("8\trun(lambda x: work(x))  λ"), "{py}");
    assert_eq!(site(&py, 9), Some("9\treturn work  → returned"), "{py}");
    assert_eq!(site(&py, 13), None, "{py}");
}

#[test]
fn answers_without_closures_or_value_uses_are_unchanged() {
    let fx = Fx::new("same");
    let out = fx.trace(&["src/lib.rs#only_called"]);
    assert_eq!(
        out,
        "==> callers of only_called (src/lib.rs:45-47)\n\
         pub fn only_called() -> u32\n\
         1 call site in 1 function · syntactic: comments, strings and the definition excluded\n\
         src/lib.rs\n  [49-51] pub fn calls_only() -> u32\n    50\tonly_called()\n"
    );
}

#[test]
fn only_callables_have_value_uses() {
    let fx = Fx::new("const");
    // A constant passed to a function is a reference, not a registration.
    let callers = fx.trace(&["src/lib.rs#LIMIT"]);
    assert!(!callers.contains("passed"), "{callers}");
    let refs = fx.trace(&["src/lib.rs#LIMIT", "-d", "refs"]);
    assert_eq!(site(&refs, 42), Some("42\tconsume(LIMIT)"), "{refs}");
}

#[test]
fn refs_carry_the_same_marks() {
    let fx = Fx::new("refs");
    let out = fx.trace(&["src/lib.rs#target", "-d", "refs"]);
    assert_eq!(site(&out, 12), Some("12\tn += target(*i);  λ"), "{out}");
    assert_eq!(
        site(&out, 22),
        Some("22\tlet f = target;  → assigned"),
        "{out}"
    );
    // Refs still lists every mention, including ones that are not the function.
    assert_eq!(site(&out, 27), Some("27\tconsume(target)"), "{out}");
}

#[test]
fn fields_types_and_getters_are_not_value_uses() {
    let fx = Fx::new("precision");
    // `node.count` is a field of something unknown, `Set<count>` and
    // `7 as count` are types: only the bare name handed to `each` counts.
    let out = fx.trace(&["src/model.ts#count"]);
    assert_eq!(
        site(&out, 20),
        Some("20\treturn each(count);  → passed to each"),
        "{out}"
    );
    for line in [16, 17, 18, 19] {
        assert_eq!(site(&out, line), None, "line {line}: {out}");
    }
    assert!(out.contains("0 call sites + 1 passed as value"), "{out}");

    // `this.run` inside the owner is the method; `this.ready` reads a getter.
    let run = fx.trace(&["src/model.ts#Mock.run"]);
    assert_eq!(
        site(&run, 11),
        Some("11\tbus.on(\"tick\", this.run);  → passed to bus.on"),
        "{run}"
    );
    let ready = fx.trace(&["src/model.ts#Mock.ready"]);
    assert_eq!(site(&ready, 12), None, "{ready}");

    // Rust fields and methods have separate namespaces: `self.limit` is the
    // field, `Builder::limit` and `Self::limit` are the method.
    let limit = fx.trace(&["src/builder.rs#Builder.limit"]);
    assert_eq!(site(&limit, 11), None, "{limit}");
    assert_eq!(
        site(&limit, 12),
        Some("12\tlet f = Builder::limit;  → assigned"),
        "{limit}"
    );
    assert_eq!(
        site(&limit, 13),
        Some("13\tlet g = Self::limit;  → assigned"),
        "{limit}"
    );
    assert_eq!(
        site(&limit, 14),
        Some("14\tlet n = self.limit();"),
        "{limit}"
    );
}

#[test]
fn rust_inline_cfg_test_sorts_below_prod_callers_and_respects_target_is_test() {
    let fx = Fx::new("inline-cfg-test");
    std::fs::write(
        fx.dir.join("src/core.rs"),
        "\
pub fn compute_val(x: u32) -> u32 {
    x + 1
}

#[cfg(test)]
mod tests {
    use super::compute_val;

    fn test_helper(x: u32) -> u32 {
        compute_val(x)
    }

    #[test]
    fn t_one() {
        let _ = compute_val(1);
        let _ = test_helper(1);
    }

    #[test]
    fn t_two() {
        let _ = compute_val(2);
        let _ = test_helper(2);
    }

    #[test]
    fn t_three() {
        let _ = compute_val(3);
    }
}
",
    )
    .unwrap();
    std::fs::write(
        fx.dir.join("src/service.rs"),
        "\
use crate::core::compute_val;

pub fn handle_req() -> u32 {
    compute_val(9)
}
",
    )
    .unwrap();

    let out = fx.trace(&["src/core.rs#compute_val"]);
    let p_service = out
        .find("src/service.rs")
        .expect("service.rs caller missing");
    let p_inline_test = out.find("fn t_one()").expect("inline test missing");
    assert!(
        p_service < p_inline_test,
        "cross-file prod caller must outrank inline #[cfg(test)] mod tests:\n{out}"
    );

    let tight = fx.trace(&["src/core.rs#compute_val", "--budget", "90"]);
    assert!(
        tight.contains("in tests"),
        "omitted inline #[cfg(test)] callers must count as tests:\n{tight}"
    );

    let helper_callers = fx.trace(&["src/core.rs#test_helper"]);
    assert!(helper_callers.contains("fn t_one()"), "{helper_callers}");
    assert!(helper_callers.contains("fn t_two()"), "{helper_callers}");

    std::fs::create_dir_all(fx.dir.join("tests")).unwrap();
    std::fs::write(
        fx.dir.join("tests/harness.rs"),
        "\
pub fn harness_step() {}

#[test]
fn local_test_caller() {
    harness_step();
}
",
    )
    .unwrap();
    std::fs::write(
        fx.dir.join("src/runner.rs"),
        "pub fn prod_runner() {\n    harness_step();\n}\n",
    )
    .unwrap();
    let harness_out = fx.trace(&["tests/harness.rs#harness_step"]);
    let p_local = harness_out
        .find("tests/harness.rs")
        .expect("local test caller missing");
    let p_prod = harness_out
        .find("src/runner.rs")
        .expect("prod caller missing");
    assert!(
        p_local < p_prod,
        "tracing inside a test target must not demote test callers below farther prod callers:\n{harness_out}"
    );
}

#[test]
fn js_ts_reexport_and_require_classified_as_imports() {
    let fx = Fx::new("js-ts-imports");
    std::fs::write(
        fx.dir.join("src/source.ts"),
        "\
export function alphaOp(x: number): number {
  return x + 1;
}
export function resolvePath(): string {
  return \"./source\";
}
",
    )
    .unwrap();
    std::fs::write(
        fx.dir.join("src/reexport.ts"),
        "export { alphaOp } from \"./source\";\nexport { alphaOp as renamedOp } from \"./source\";\n",
    )
    .unwrap();
    std::fs::write(
        fx.dir.join("src/cjs.js"),
        "\
const { alphaOp } = require(\"./source\");
const refFn = require(\"./source\").alphaOp;
const dynMod = require(resolvePath());
export function runCjs(router) {
  const a = alphaOp(1);
  const b = require(\"./source\").alphaOp(2);
  router.use(require(\"./source\").alphaOp);
  return a + b + dynMod;
}
",
    )
    .unwrap();
    std::fs::write(
        fx.dir.join("src/ts_req.ts"),
        "import alphaOp = require(\"./source\");\nexport function runTsReq() {\n  return alphaOp(3);\n}\n",
    )
    .unwrap();

    let callers = fx.trace(&["src/source.ts#alphaOp"]);
    assert!(
        !callers.contains("src/reexport.ts"),
        "re-exports must not appear as callers:\n{callers}"
    );
    assert!(
        !callers.contains("const { alphaOp } = require"),
        "require destructuring must not appear as caller:\n{callers}"
    );
    assert!(
        !callers.contains("const refFn = require"),
        "require member bind must not appear as caller:\n{callers}"
    );
    assert!(
        !callers.contains("import alphaOp = require"),
        "import_require_clause must not appear as caller:\n{callers}"
    );
    assert_eq!(
        site(&callers, 5),
        Some("5\tconst a = alphaOp(1);"),
        "{callers}"
    );
    assert_eq!(
        site(&callers, 6),
        Some("6\tconst b = require(\"./source\").alphaOp(2);"),
        "{callers}"
    );
    assert!(callers.contains("runTsReq"), "{callers}");

    let resolve_callers = fx.trace(&["src/source.ts#resolvePath"]);
    assert_eq!(
        site(&resolve_callers, 3),
        Some("3\tconst dynMod = require(resolvePath());"),
        "call inside require(...) arguments must not be swallowed as import:\n{resolve_callers}"
    );

    let refs = fx.trace(&["src/source.ts#alphaOp", "-d", "refs"]);
    assert!(
        refs.contains("(imports)") && refs.contains("src/reexport.ts"),
        "re-export must be grouped under (imports):\n{refs}"
    );
    assert!(
        refs.contains("5 imports, 1 other"),
        "expected 5 imports and 1 non-import callback ref (router.use):\n{refs}"
    );
}

#[test]
fn impls_single_pass_finds_outlined_and_synthesized_subtypes() {
    let fx = Fx::new("impls-single-pass");
    std::fs::write(
        fx.dir.join("src/base.py"),
        "class BaseCodec:\n    def encode(self, x):\n        return x\n",
    )
    .unwrap();
    std::fs::write(
        fx.dir.join("src/sub.py"),
        "\
from base import BaseCodec

class JsonCodec(BaseCodec):
    def encode(self, x):
        return str(x)

def make_local():
    class LocalCodec(BaseCodec):
        def encode(self, x):
            return x
    return LocalCodec()
",
    )
    .unwrap();

    let out = fx.trace(&["src/base.py#BaseCodec", "-d", "impls"]);
    assert!(out.contains("JsonCodec"), "{out}");
    assert!(out.contains("LocalCodec"), "{out}");
}

#[test]
fn js_ts_object_shorthand_destructuring_and_param_field_storage() {
    let fx = Fx::new("js-ts-shorthand");
    std::fs::write(
        fx.dir.join("src/hooks.ts"),
        "\
export function onEvent() {}

export function bundle() {
  return { onEvent };
}

export function extract(bag: { onEvent: () => void }) {
  const { onEvent } = bag;
  return onEvent;
}

export class Holder {
  onEvent: () => void;
  constructor(onEvent: () => void) {
    this.onEvent = onEvent;
  }
}
",
    )
    .unwrap();

    let out = fx.trace(&["src/hooks.ts#onEvent"]);
    assert_eq!(
        site(&out, 4),
        Some("4\treturn { onEvent };  → assigned"),
        "{out}"
    );
    assert_eq!(site(&out, 8), None, "{out}");
    assert_eq!(site(&out, 9), None, "{out}");
    assert_eq!(site(&out, 15), None, "{out}");
}
