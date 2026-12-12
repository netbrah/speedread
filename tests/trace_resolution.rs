use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use speedread::engine::{Config, Engine};
use speedread::trace::{Direction, TraceRequest, trace};
use speedread::workspace::Workspace;

struct Fx {
    dir: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("speedread-trace-res-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let dir = dir.canonicalize().unwrap();
        Self { dir }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, content).unwrap();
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

fn line_for(out: &str, line: u32) -> Option<&str> {
    let prefix = format!("{line}\t");
    out.lines()
        .map(str::trim_start)
        .find(|l| l.starts_with(&prefix))
}

#[test]
fn t1_test_tail_folds_when_exceeding_four_test_callers() {
    let fx = Fx::new("fold-tests");
    fx.write(
        "src/core.rs",
        "pub fn compute(x: u32) -> u32 {\n    x + 1\n}\n\npub fn prod_caller() -> u32 {\n    compute(7)\n}\n",
    );
    fx.write(
        "tests/alpha_test.rs",
        "\
use core::compute;
#[test] fn test_a() { compute(1); }
#[test] fn test_b() { compute(2); }
#[test] fn test_c() { compute(3); }
#[test] fn test_d() { compute(4); }
#[test] fn test_e() { compute(5); }
#[test] fn test_f() { compute(6); }
",
    );
    fx.write(
        "tests/beta_test.rs",
        "\
use core::compute;
#[test] fn test_g() { compute(7); }
#[test] fn test_h() { compute(8); }
",
    );

    let out = fx.trace(&["src/core.rs#compute"]);
    assert!(out.contains("pub fn prod_caller()"), "{out}");
    assert!(out.contains("compute(7)"), "{out}");
    assert!(
        out.contains("tests/alpha_test.rs: test_a, test_b, test_c, test_d (+2)"),
        "expected folded compact line for alpha_test.rs:\n{out}"
    );
    assert!(
        out.contains("tests/beta_test.rs: test_g, test_h"),
        "expected folded compact line for beta_test.rs:\n{out}"
    );
    assert!(
        !out.contains("fn test_a()"),
        "excess test callers should not render full function snippets:\n{out}"
    );
}

#[test]
fn t1_many_test_files_emit_compact_summary_line() {
    let fx = Fx::new("fold-tests-many-files");
    fx.write(
        "src/core.rs",
        "pub fn ping() -> u32 {\n    1\n}\n\npub fn entry() -> u32 {\n    ping()\n}\n",
    );
    for i in 0..16 {
        fx.write(
            &format!("tests/suite_{i:02}_test.rs"),
            &format!("#[test] fn t_{i}_a() {{ ping(); }}\n#[test] fn t_{i}_b() {{ ping(); }}\n"),
        );
    }

    let out = fx.trace(&["src/core.rs#ping"]);
    assert!(out.contains("pub fn entry()"), "{out}");
    assert!(
        out.contains("⋯ +8 test callers across 4 files"),
        "expected summary tail beyond 12 folded test files:\n{out}"
    );
}

#[test]
fn t1_tight_budget_degrades_tail_callers_to_compact_before_omitting() {
    let fx = Fx::new("compact-tail");
    fx.write("src/core.rs", "pub fn target_op(v: u32) -> u32 { v + 1 }\n");
    for i in 0..18 {
        fx.write(
            &format!("src/mod_{i:02}.rs"),
            &format!(
                "pub fn caller_{i:02}_alpha() -> u32 {{\n    let x = target_op({i});\n    x\n}}\n\
                 pub fn caller_{i:02}_beta() -> u32 {{\n    let y = target_op({i} + 100);\n    y\n}}\n"
            ),
        );
    }

    let out = fx.trace(&["src/core.rs#target_op", "--budget", "280"]);
    let compact_lines: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("src/mod_") && l.contains(": caller_"))
        .collect();
    assert!(
        !compact_lines.is_empty(),
        "expected compact 1-line-per-file tail entries before omission:\n{out}"
    );
    assert!(
        out.contains("… ") && out.contains("more in:"),
        "expected remaining overflow past compact tail to hard-omit to bare filenames:\n{out}"
    );
}

#[test]
fn t1_max_expand_truncation_emits_explicit_notice_for_callers_and_impls() {
    let fx = Fx::new("max-expand");
    fx.write("src/core.rs", "pub fn leaf() -> u32 { 1 }\n");
    let mut mid_code = String::new();
    let mut top_code = String::new();
    for i in 0..28 {
        mid_code.push_str(&format!("pub fn mid_{i:02}() -> u32 {{ leaf() }}\n"));
        top_code.push_str(&format!("pub fn top_{i:02}() -> u32 {{ mid_{i:02}() }}\n"));
    }
    fx.write("src/mid.rs", &mid_code);
    fx.write("src/top.rs", &top_code);

    let callers = fx.trace(&["src/core.rs#leaf", "--depth", "2"]);
    assert!(
        callers.contains("expanded first 24 of 28 callers at depth 2"),
        "expected explicit MAX_EXPAND truncation notice for callers:\n{callers}"
    );

    fx.write(
        "src/base.py",
        "class Root:\n    def run(self):\n        pass\n",
    );
    let mut sub_py = String::from("from base import Root\n\n");
    for i in 0..27 {
        sub_py.push_str(&format!(
            "class Mid{i:02}(Root):\n    pass\n\nclass Leaf{i:02}(Mid{i:02}):\n    pass\n\n"
        ));
    }
    fx.write("src/subs.py", &sub_py);

    let impls = fx.trace(&["src/base.py#Root", "-d", "impls", "--depth", "2"]);
    assert!(
        impls.contains("expanded first 24 of 27 types at depth 2"),
        "expected explicit MAX_EXPAND truncation notice for impls:\n{impls}"
    );
}

#[test]
fn t1_zero_caller_diagnostics_attributes_refs_imports_and_aliases() {
    let fx = Fx::new("zero-caller-diag");
    fx.write(
        "src/props.py",
        "\
class Account:
    @property
    def balance(self) -> int:
        return 42

def show(acc: Account) -> int:
    return acc.balance
",
    );
    fx.write(
        "src/ffi.rs",
        "\
#[no_mangle]
pub extern \"C\" fn c_entry_point() -> i32 {
    0
}
",
    );
    fx.write(
        "src/alias.rs",
        "\
pub fn aliased_fn(x: u32) -> u32 {
    x + 1
}

pub fn indirect() -> u32 {
    let f = aliased_fn;
    f(3)
}
",
    );
    fx.write("src/alias_import.rs", "use crate::alias::aliased_fn;\n");

    let prop_out = fx.trace(&["src/props.py#Account.balance"]);
    assert!(
        prop_out
            .contains("decorated with property (may be invoked via framework/attribute dispatch)"),
        "{prop_out}"
    );
    assert!(
        prop_out.contains("0 direct call sites (1 ref"),
        "{prop_out}"
    );

    let ffi_out = fx.trace(&["src/ffi.rs#c_entry_point"]);
    assert!(
        ffi_out
            .contains("decorated with no_mangle (may be invoked via framework/attribute dispatch)"),
        "{ffi_out}"
    );

    let alias_out = fx.trace(&["src/alias.rs#aliased_fn"]);
    assert!(
        alias_out.contains("0 direct call sites")
            && alias_out.contains("1 import")
            && alias_out.contains("assigned to alias, calls through alias are not followed"),
        "{alias_out}"
    );
}

#[test]
fn t1_outline_interrupted_by_request_limit_reports_limit_not_unsupported() {
    let fx = Fx::new("outline-limit");
    fx.write("src/app.rs", "pub fn alpha() -> u32 { 1 }\n");

    let ws = Workspace::new(vec![fx.dir.clone()], false, false).unwrap();
    let cfg = Config {
        deadline: Some(Duration::from_millis(1)),
        ..Config::default()
    };
    let engine = Engine::new(ws, cfg);
    let scoped = engine.scoped(None).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let out = trace(
        &scoped,
        &TraceRequest {
            target: "src/app.rs#alpha".into(),
            direction: Direction::Callers,
            depth: 1,
            budget: None,
        },
    );
    assert!(
        out.contains("symbol outline interrupted by request limit"),
        "expected request-limit error rather than unsupported language:\n{out}"
    );
    assert!(!out.contains("unsupported language"), "{out}");
}

#[test]
fn t1_js_ts_shorthand_destructuring_and_param_storage() {
    let fx = Fx::new("js-spec05");
    fx.write(
        "src/handlers.ts",
        "\
export function handler(x: number): number {
  return x + 1;
}

export function exportMap() {
  return { handler };
}

export function destructure(obj: { handler: number; a: number }) {
  const { handler } = obj;
  const { a: renamed } = obj;
  return handler + renamed;
}

export function destructureRename(obj: { a: number }) {
  const { a: handler } = obj;
  return handler;
}

export class Controller {
  handler: (x: number) => number;
  constructor(handler: (x: number) => number) {
    this.handler = handler;
  }
  attachDefault() {
    this.handler = handler;
  }
}
",
    );

    let out = fx.trace(&["src/handlers.ts#handler"]);
    assert_eq!(
        line_for(&out, 6),
        Some("6\treturn { handler };  → assigned"),
        "object shorthand must be captured as value-use:\n{out}"
    );
    assert_eq!(
        line_for(&out, 10),
        None,
        "LHS destructuring `const {{ handler }} = obj` must not be value-use:\n{out}"
    );
    assert_eq!(
        line_for(&out, 16),
        None,
        "LHS pair destructuring `const {{ a: handler }} = obj` must not be value-use:\n{out}"
    );
    assert_eq!(
        line_for(&out, 23),
        None,
        "parameter-to-field storage `this.handler = handler` must not attribute to free fn:\n{out}"
    );
    assert_eq!(
        line_for(&out, 26),
        Some("26\tthis.handler = handler;  → assigned"),
        "non-parameter field storage of free fn must be captured:\n{out}"
    );
}

#[test]
fn t1_php_and_lua_non_member_dot_operators() {
    let fx = Fx::new("non-member-dot");
    fx.write(
        "src/app.php",
        "\
<?php
function fmt_val() { return 'ok'; }
class Other {
    public function fmt_val() { return 'other'; }
}
function use_php($prefix, $other) {
    $a = $prefix.fmt_val();
    $b = $other->fmt_val();
    $c = $other?->fmt_val();
    return $a . $b . $c;
}
",
    );
    fx.write(
        "src/app.lua",
        "\
local function tag() return 'x' end
local M = {}
function M.tag() return 'm' end
local function run(prefix)
    local a = prefix..tag()
    local b = M.tag()
    return a .. b
end
",
    );

    let php = fx.trace(&["src/app.php#fmt_val"]);
    assert_eq!(
        line_for(&php, 7),
        Some("7\t$a = $prefix.fmt_val();"),
        "PHP string concat `.` must not treat `$prefix` as receiver:\n{php}"
    );

    let lua = fx.trace(&["src/app.lua#tag"]);
    assert_eq!(
        line_for(&lua, 5),
        Some("5\tlocal a = prefix..tag()"),
        "Lua string concat `..` must not treat `prefix` as receiver:\n{lua}"
    );
    assert_eq!(line_for(&lua, 6), None, "M.tag() must belong to M:\n{lua}");
}

#[test]
fn t2_rust_local_receiver_disambiguation_and_macro_callees() {
    let fx = Fx::new("rust-disambig");
    fx.write(
        "src/store.rs",
        "\
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct Store;
impl Store {
    pub fn new() -> Self { Store }
    pub fn save(&self) -> u32 { 1 }
    pub fn render(&self) -> u32 { 2 }
}

pub struct Cache;
impl Cache {
    pub fn new() -> Self { Cache }
    pub fn save(&self) -> u32 { 2 }
    pub fn render(&self) -> u32 { 3 }
}

pub struct App {
    store: Arc<Mutex<Store>>,
    cache: Mutex<Cache>,
}

pub fn helper() -> u32 { 9 }

impl App {
    pub fn typed_local(&self, s: &Store, c: &Cache) -> u32 {
        let local_s: Store = Store::new();
        local_s.save() + s.save() + c.save()
    }

    pub fn mutex_chain(&self) -> u32 {
        let a = self.store.lock().unwrap().save();
        let b = self.cache.lock().unwrap().save();
        a + b
    }

    pub fn iter_closure(&self, items: Vec<Store>, other: Vec<Cache>) -> Vec<u32> {
        let _a: Vec<u32> = other.iter().map(|x| x.save()).collect();
        items.iter().map(|x| x.save()).collect()
    }

    pub fn ctor_and_try(&self, opt: Option<Store>, bad: Option<Cache>) -> Option<u32> {
        let _ = Cache::new().save();
        let _ = bad?.save();
        let a = Store::new().save();
        let b = opt?.save();
        Some(a + b)
    }

    pub fn map_and_if_let(&self, m: HashMap<String, Store>, maybe: Option<Store>) -> u32 {
        let mut total = 0;
        if let Some(s) = maybe {
            total += s.save();
        }
        if let Some(v) = m.get(\"k\") {
            total += v.save();
        }
        total
    }

    pub fn macro_calls(&self) -> String {
        let s = Store::new();
        let xs = vec![Cache::new()];
        assert!(s.save() > 0);
        let msg = format!(\"{} {} {}\", s.render(), helper(), xs.len());
        tracing::debug!(?msg, \"{}\", helper());
        msg
    }
}
",
    );

    let store_save = fx.trace(&["src/store.rs#Store.save"]);
    assert!(
        !store_save.contains("? ["),
        "all Store.save callers should be attributed without `?`:\n{store_save}"
    );
    assert!(store_save.contains("local_s.save()"), "{store_save}");
    assert!(
        store_save.contains("self.store.lock().unwrap().save()"),
        "{store_save}"
    );
    assert!(
        store_save.contains("items.iter().map(|x| x.save())"),
        "{store_save}"
    );
    assert!(store_save.contains("Store::new().save()"), "{store_save}");
    assert!(store_save.contains("opt?.save()"), "{store_save}");
    assert!(store_save.contains("total += s.save();"), "{store_save}");
    assert!(store_save.contains("total += v.save();"), "{store_save}");
    assert!(
        !store_save.contains("other.iter().map(|x| x.save())"),
        "Cache closure call must be excluded as Attr::Other:\n{store_save}"
    );
    assert!(
        !store_save.contains("Cache::new().save()"),
        "Cache::new().save() must be excluded:\n{store_save}"
    );
    assert!(
        !store_save.contains("bad?.save()"),
        "Option<Cache> try call must be excluded:\n{store_save}"
    );
    assert!(
        !store_save.contains("self.cache.lock().unwrap().save()"),
        "self.cache.lock().unwrap().save() must be excluded:\n{store_save}"
    );

    let callees = fx.trace(&["src/store.rs#App.macro_calls", "-d", "callees"]);
    assert!(
        callees.contains("src/store.rs") && callees.contains("fn helper()"),
        "Rust macro token_tree must recover helper():\n{callees}"
    );
    assert!(
        callees.contains("Cache::new()") || callees.contains("pub fn new() -> Self"),
        "Rust macro token_tree must recover Cache::new() inside vec![]:\n{callees}"
    );
    assert!(
        callees.contains("fn render(&self) -> u32") && callees.contains("s.render()"),
        "Rust macro token_tree must recover s.render() inside format!:\n{callees}"
    );
    assert!(
        callees.contains("fn save(&self) -> u32") && callees.contains("s.save()"),
        "Rust macro token_tree must recover s.save() inside assert!:\n{callees}"
    );
    assert!(
        !callees.contains("(? 2 candidates"),
        "disambiguated macro callees s.save()/s.render()/Cache::new() should resolve unambiguously:\n{callees}"
    );
}

#[test]
fn t2_go_receiver_short_var_range_and_type_switch() {
    let fx = Fx::new("go-disambig");
    fx.write(
        "src/app.go",
        "\
package app

type Context struct{}
func (c *Context) Next() {}
func (c *Context) Abort() {
	c.Next()
}

type OtherCtx struct{}
func (o *OtherCtx) Next() {}
func (o *OtherCtx) Cancel() {
	o.Next()
}

type Server struct{}
func (s *Server) Handle() {}

type Proxy struct{}
func (p *Proxy) Handle() {}

func start() {
	s := &Server{}
	s.Handle()
	p := Proxy{}
	p.Handle()
}

type WorkerA struct{}
func (a *WorkerA) Run() {}

type WorkerB struct{}
func (b *WorkerB) Run() {}

func dispatch(items []*WorkerA, others []*WorkerB, x any) {
	for _, v := range items {
		v.Run()
	}
	for _, w := range others {
		w.Run()
	}
	switch v := x.(type) {
	case *WorkerA:
		v.Run()
	case *WorkerB:
		v.Run()
	}
}
",
    );

    let ctx_next = fx.trace(&["src/app.go#Context.Next"]);
    assert!(
        !ctx_next.contains("? ["),
        "Context receiver must not be `?`:\n{ctx_next}"
    );
    assert!(ctx_next.contains("c.Next()"), "{ctx_next}");
    assert!(
        !ctx_next.contains("o.Next()"),
        "OtherCtx.Next must be excluded:\n{ctx_next}"
    );

    let srv_handle = fx.trace(&["src/app.go#Server.Handle"]);
    assert!(
        !srv_handle.contains("? ["),
        "short_var `&Server{{}}` must not be `?`:\n{srv_handle}"
    );
    assert!(srv_handle.contains("s.Handle()"), "{srv_handle}");
    assert!(
        !srv_handle.contains("p.Handle()"),
        "Proxy.Handle must be excluded:\n{srv_handle}"
    );

    let worker_a_run = fx.trace(&["src/app.go#WorkerA.Run"]);
    assert!(
        !worker_a_run.contains("? ["),
        "range and type_switch must not be `?`:\n{worker_a_run}"
    );
    assert_eq!(
        line_for(&worker_a_run, 36),
        Some("36\tv.Run()"),
        "{worker_a_run}"
    );
    assert_eq!(
        line_for(&worker_a_run, 43),
        Some("43\tv.Run()"),
        "{worker_a_run}"
    );
    assert_eq!(
        line_for(&worker_a_run, 39),
        None,
        "others range must be excluded:\n{worker_a_run}"
    );
    assert_eq!(
        line_for(&worker_a_run, 45),
        None,
        "case *WorkerB must be excluded:\n{worker_a_run}"
    );
}

#[test]
fn t2_python_self_attrs_params_super_and_iteration() {
    let fx = Fx::new("py-disambig");
    fx.write(
        "src/service.py",
        "\
class Repo:
    def get(self):
        return 1

class CacheRepo:
    def get(self):
        return 2

class Service:
    def __init__(self):
        self.repo = None
        self.cache = None

    def setup(self):
        self.repo = Repo()
        self.cache = CacheRepo()

    def fetch(self):
        return self.repo.get()

    def fetch_cached(self):
        return self.cache.get()

def query(r: Repo, c: CacheRepo):
    a = r.get()
    b = c.get()
    return a + b

class Base:
    def run(self):
        return 1

class Other:
    def run(self):
        return 2

class Child(Base):
    def go(self):
        return super().run()

class OtherChild(Other):
    def go(self):
        return super().run()

def run_all(handlers: list[Base], others: list[Other]):
    for i, h in enumerate(sorted(handlers)):
        h.run()
    for o in others:
        o.run()
",
    );

    let repo_get = fx.trace(&["src/service.py#Repo.get"]);
    assert!(
        !repo_get.contains("? ["),
        "Python self.repo and param r must not be `?`:\n{repo_get}"
    );
    assert!(repo_get.contains("self.repo.get()"), "{repo_get}");
    assert!(repo_get.contains("a = r.get()"), "{repo_get}");
    assert!(
        !repo_get.contains("self.cache.get()"),
        "CacheRepo attr must be excluded:\n{repo_get}"
    );
    assert!(
        !repo_get.contains("b = c.get()"),
        "CacheRepo param must be excluded:\n{repo_get}"
    );

    let base_run = fx.trace(&["src/service.py#Base.run"]);
    assert!(
        !base_run.contains("? ["),
        "Python super() and loop elem must not be `?`:\n{base_run}"
    );
    assert_eq!(
        line_for(&base_run, 39),
        Some("39\treturn super().run()"),
        "{base_run}"
    );
    assert_eq!(line_for(&base_run, 47), Some("47\th.run()"), "{base_run}");
    assert_eq!(
        line_for(&base_run, 43),
        None,
        "OtherChild super().run() must be excluded:\n{base_run}"
    );
    assert_eq!(
        line_for(&base_run, 49),
        None,
        "others loop must be excluded:\n{base_run}"
    );
}

#[test]
fn t2_typescript_and_javascript_ctor_fields_and_super() {
    let fx = Fx::new("ts-disambig");
    fx.write(
        "src/auth.ts",
        "\
export class AuthService {
  verify(): boolean {
    return true;
  }
}

export class MockAuth {
  verify(): boolean {
    return false;
  }
}

export function checkAll() {
  const svc = new AuthService();
  const mock = new MockAuth();
  return svc.verify() && !mock.verify();
}

export class Gateway {
  private svc: AuthService;
  private mock: MockAuth;

  constructor() {
    this.svc = new AuthService();
    this.mock = new MockAuth();
  }

  handle(): boolean {
    return this.svc.verify();
  }

  handleMock(): boolean {
    return this.mock.verify();
  }
}

export class StrictAuth extends AuthService {
  check(): boolean {
    return super.verify();
  }
}

export class StrictMock extends MockAuth {
  check(): boolean {
    return super.verify();
  }
}
",
    );

    let auth_verify = fx.trace(&["src/auth.ts#AuthService.verify"]);
    assert!(
        !auth_verify.contains("? ["),
        "TS local, field, and super must not be `?`:\n{auth_verify}"
    );
    assert!(auth_verify.contains("svc.verify()"), "{auth_verify}");
    assert!(auth_verify.contains("this.svc.verify()"), "{auth_verify}");
    assert_eq!(
        line_for(&auth_verify, 39),
        Some("39\treturn super.verify();"),
        "{auth_verify}"
    );
    assert!(
        !auth_verify.contains("this.mock.verify()"),
        "MockAuth field must be excluded:\n{auth_verify}"
    );
    assert_eq!(
        line_for(&auth_verify, 45),
        None,
        "StrictMock super.verify() must be excluded:\n{auth_verify}"
    );

    let callees = fx.trace(&["src/auth.ts#Gateway.handle", "-d", "callees"]);
    assert!(
        callees.contains("src/auth.ts:2-4 verify(): boolean")
            && !callees.contains("(? 2 candidates"),
        "Gateway.handle callees must resolve unambiguously to AuthService.verify:\n{callees}"
    );
}

#[test]
fn t2_rust_extended_wrappers_casts_deref_await_index_and_unknown_marker() {
    let fx = Fx::new("rust-ext");
    fx.write(
        "src/ext.rs",
        "\
use std::collections::BTreeMap;
use std::rc::Rc;

pub struct Store {
    pub id: u32,
}

impl Store {
    pub fn new() -> Self { Store { id: 1 } }
    pub fn valid(&self) -> bool { true }
    pub fn save(&self) -> u32 { self.id }
    pub fn self_ctor() -> u32 {
        let s = Self::new();
        s.save()
    }
}

pub struct Alt;
impl Alt {
    pub fn valid(&self) -> bool { false }
    pub fn save(&self) -> u32 { 0 }
}

pub fn use_all(
    raw: usize,
    boxed: Box<Store>,
    rc: Rc<Store>,
    arr: Vec<Store>,
    map: BTreeMap<String, Store>,
) -> u32 {
    let lit = Store { id: 2 };
    let a = lit.save();
    let casted = raw as *const Store;
    let b = unsafe { (*casted).save() };
    let c = (*boxed).save() + rc.clone().save();
    let d = arr[0].save();
    let mut e = 0;
    for item in &arr {
        e += item.save();
    }
    let _kept: Vec<&Store> = arr.iter().filter(|x| x.valid()).collect();
    map.values().for_each(|v| {
        e += v.save();
    });
    a + b + c + d + e
}

pub async fn via_await(fut: impl std::future::Future<Output = Store>) -> u32 {
    fut.await.save()
}

pub fn alt_only(a: Alt, xs: Vec<Alt>) -> u32 {
    let _k: Vec<&Alt> = xs.iter().filter(|x| x.valid()).collect();
    a.save()
}

pub fn unknown_caller(mystery: Mystery) -> u32 {
    mystery.save()
}
",
    );

    let save = fx.trace(&["src/ext.rs#Store.save"]);
    assert!(save.contains("  [12-15] pub fn self_ctor"), "{save}");
    assert!(save.contains("  [24-46] pub fn use_all"), "{save}");
    assert!(save.contains("  [48-50] pub async fn via_await"), "{save}");
    assert!(
        save.contains("  ? [57-59] pub fn unknown_caller"),
        "genuinely unknown receiver must stay marked `?`:\n{save}"
    );
    assert!(save.contains("s.save()"), "{save}");
    assert!(save.contains("lit.save()"), "{save}");
    assert!(save.contains("(*casted).save()"), "{save}");
    assert!(save.contains("(*boxed).save()"), "{save}");
    assert!(save.contains("arr[0].save()"), "{save}");
    assert!(save.contains("item.save()"), "{save}");
    assert!(save.contains("v.save()"), "{save}");
    assert!(save.contains("fut.await.save()"), "{save}");
    assert!(
        !save.contains("a.save()"),
        "Alt.save must be excluded:\n{save}"
    );

    let valid = fx.trace(&["src/ext.rs#Store.valid"]);
    assert!(
        !valid.contains("? ["),
        "filter closure param must resolve:\n{valid}"
    );
    assert!(
        valid.contains("arr.iter().filter(|x| x.valid())"),
        "{valid}"
    );
    assert!(
        !valid.contains("xs.iter().filter(|x| x.valid())"),
        "Alt filter must be excluded:\n{valid}"
    );
}

#[test]
fn t2_go_var_spec_named_return_map_and_chan() {
    let fx = Fx::new("go-ext");
    fx.write(
        "src/ext.go",
        "\
package ext

type Engine struct{}
func (e *Engine) Start() {}

type Dummy struct{}
func (d *Dummy) Start() {}

func viaVar() {
	var e *Engine
	e.Start()
	var d Dummy
	d.Start()
}

func namedRet() (eng *Engine) {
	eng.Start()
	return
}

func mapAndChan(m map[string]*Engine, dm map[string]*Dummy, ch chan *Engine) {
	for _, v := range m {
		v.Start()
	}
	for _, d := range dm {
		d.Start()
	}
	for item := range ch {
		item.Start()
	}
}
",
    );

    let start = fx.trace(&["src/ext.go#Engine.Start"]);
    assert!(
        !start.contains("? ["),
        "all Go Engine.Start sites should resolve:\n{start}"
    );
    assert!(start.contains("e.Start()"), "{start}");
    assert!(start.contains("eng.Start()"), "{start}");
    assert!(start.contains("v.Start()"), "{start}");
    assert!(start.contains("item.Start()"), "{start}");
    assert!(
        !start.contains("d.Start()"),
        "Dummy.Start must be excluded:\n{start}"
    );
}

#[test]
fn t2_python_except_zip_next_and_typing_wrappers() {
    let fx = Fx::new("py-ext");
    fx.write(
        "src/ext.py",
        "\
from typing import Annotated, ClassVar, Final, Optional

class CustomErr(Exception):
    def report(self):
        return 'custom'

class OtherErr(Exception):
    def report(self):
        return 'other'

class Holder:
    primary: Final[CustomErr]
    shared: ClassVar[CustomErr]

def handle_errors(
    opt: Optional[CustomErr],
    ann: Annotated[CustomErr, 'meta'],
    errs: list[CustomErr],
    others: list[OtherErr],
    by_key: dict[str, CustomErr],
):
    opt.report()
    ann.report()
    by_key.get('a').report()
    first = next(iter(errs))
    first.report()
    for e, o in zip(reversed(errs), others):
        e.report()
        o.report()
    try:
        pass
    except CustomErr as ce:
        ce.report()
    except OtherErr as oe:
        oe.report()
",
    );

    let report = fx.trace(&["src/ext.py#CustomErr.report"]);
    assert!(
        !report.contains("? ["),
        "all CustomErr.report sites should resolve:\n{report}"
    );
    assert!(report.contains("opt.report()"), "{report}");
    assert!(report.contains("ann.report()"), "{report}");
    assert!(report.contains("by_key.get('a').report()"), "{report}");
    assert!(report.contains("first.report()"), "{report}");
    assert!(report.contains("e.report()"), "{report}");
    assert!(report.contains("ce.report()"), "{report}");
    assert!(
        !report.contains("o.report()"),
        "OtherErr from zip must be excluded:\n{report}"
    );
    assert!(
        !report.contains("oe.report()"),
        "OtherErr from except must be excluded:\n{report}"
    );
}

#[test]
fn t2_js_super_and_ts_param_props_await_and_array_map() {
    let fx = Fx::new("js-ts-ext");
    fx.write(
        "src/plain.js",
        "\
class Base {
  ping() { return 1; }
}
class Other {
  ping() { return 2; }
}
class Sub extends Base {
  go() { return super.ping(); }
}
class OtherSub extends Other {
  go() { return super.ping(); }
}
",
    );
    fx.write(
        "src/typed.ts",
        "\
export class Client {
  send(): void {}
}
export class FakeClient {
  send(): void {}
}
export class Runner {
  constructor(private readonly client: Client, private fake: FakeClient) {}
  async go(p: Promise<Client>, list: Client[], fakes: FakeClient[]) {
    this.client.send();
    this.fake.send();
    const c = await p;
    c.send();
    list.map((x) => x.send());
    fakes.map((f) => f.send());
  }
}
",
    );

    let js_ping = fx.trace(&["src/plain.js#Base.ping"]);
    assert!(
        !js_ping.contains("? ["),
        "JS super.ping() must resolve:\n{js_ping}"
    );
    assert_eq!(
        line_for(&js_ping, 8),
        Some("8\tgo() { return super.ping(); }"),
        "{js_ping}"
    );
    assert_eq!(
        line_for(&js_ping, 11),
        None,
        "OtherSub super.ping() must be excluded:\n{js_ping}"
    );

    let ts_send = fx.trace(&["src/typed.ts#Client.send"]);
    assert!(
        !ts_send.contains("? ["),
        "TS param prop, await, and map must resolve:\n{ts_send}"
    );
    assert!(ts_send.contains("this.client.send();"), "{ts_send}");
    assert!(ts_send.contains("c.send();"), "{ts_send}");
    assert!(ts_send.contains("list.map((x) => x.send());"), "{ts_send}");
    assert!(
        !ts_send.contains("this.fake.send();"),
        "FakeClient field must be excluded:\n{ts_send}"
    );
    assert!(
        !ts_send.contains("fakes.map((f) => f.send());"),
        "FakeClient map must be excluded:\n{ts_send}"
    );
}

#[test]
fn t1_excluded_only_zero_callers_and_test_target_not_folded() {
    let fx = Fx::new("excluded-and-test-target");
    fx.write(
        "src/dup.rs",
        "\
pub struct Unused;
impl Unused {
    pub fn fire(&self) {}
}

pub struct Active;
impl Active {
    pub fn fire(&self) {}
}

pub fn go(a: &Active) {
    a.fire();
}
",
    );
    fx.write(
        "tests/helper_test.rs",
        "\
pub fn helper_fn() {}
#[test] fn t1() { helper_fn(); }
#[test] fn t2() { helper_fn(); }
#[test] fn t3() { helper_fn(); }
#[test] fn t4() { helper_fn(); }
#[test] fn t5() { helper_fn(); }
#[test] fn t6() { helper_fn(); }
",
    );

    let unused = fx.trace(&["src/dup.rs#Unused.fire"]);
    assert!(
        unused.contains(
            "0 direct call sites (1 site attributed to other definitions; try direction=refs)"
        ),
        "expected excluded-count diagnostic on 0 callers:\n{unused}"
    );

    let test_target = fx.trace(&["tests/helper_test.rs#helper_fn"]);
    assert!(
        test_target.contains("fn t1()") && test_target.contains("fn t6()"),
        "tracing a test target itself must not fold its test callers:\n{test_target}"
    );
}

#[test]
fn review_deep_nesting_stress_never_overflows() {
    let fx = Fx::new("deep-nesting");
    let open_p = "(".repeat(300);
    let close_p = ")".repeat(300);
    let open_opt = "Option<".repeat(300);
    let close_opt = ">".repeat(300);
    fx.write(
        "src/deep.rs",
        &format!(
            "\
pub struct A;
impl A {{ pub fn work(&self) {{}} }}
pub struct B;
impl B {{ pub fn work(&self) {{}} }}
pub fn helper() {{}}
pub fn deep_rust(x: {open_opt}A{close_opt}) {{
    let y = {open_p}x{close_p};
    y.work();
    foo!({open_p}helper(){close_p});
}}
"
        ),
    );

    let open_list = "list[".repeat(250);
    let close_list = "]".repeat(250);
    let mut py_classes =
        String::from("class A:\n    def work(self): pass\nclass B:\n    def work(self): pass\n");
    for d in 0..40 {
        let indent = "    ".repeat(d);
        py_classes.push_str(&format!("{indent}class Nest{d}:\n"));
    }
    py_classes.push_str(&format!("{}pass\n", "    ".repeat(40)));
    py_classes.push_str(&format!(
        "def deep_py(x: {open_list}A{close_list}):\n    y = {open_p}x{close_p}\n    y.work()\n"
    ));
    fx.write("src/deep.py", &py_classes);

    let open_arr = "Array<".repeat(250);
    let close_arr = ">".repeat(250);
    fx.write(
        "src/deep.ts",
        &format!(
            "\
export class A {{ work() {{}} }}
export class B {{ work() {{}} }}
export function deepTs(x: {open_arr}A{close_arr}) {{
  const y = {open_p}x{close_p};
  y.work();
}}
"
        ),
    );

    let _ = fx.trace(&["src/deep.rs#A.work"]);
    let _ = fx.trace(&["src/deep.rs#deep_rust", "-d", "callees"]);
    let _ = fx.trace(&["src/deep.py#A.work"]);
    let _ = fx.trace(&["src/deep.ts#A.work"]);
}

#[test]
fn review_chained_field_does_not_conflate_with_unrelated_local() {
    let fx = Fx::new("chained-field");
    fx.write(
        "src/chain.rs",
        "\
pub struct StoreA;
impl StoreA {
    pub fn new() -> Self { StoreA }
    pub fn save(&self) -> u32 { 1 }
}

pub struct StoreB;
impl StoreB {
    pub fn save(&self) -> u32 { 2 }
}

pub fn direct_chain(holder: UnknownHolder) -> u32 {
    let store = StoreA::new();
    let _ = store;
    holder.store.save()
}

pub fn macro_chain(holder: UnknownHolder) {
    let store = StoreA::new();
    let _ = store;
    assert!(holder.store.save() > 0);
}
",
    );

    let callers = fx.trace(&["src/chain.rs#StoreA.save"]);
    assert!(
        callers.contains("? [12-16] pub fn direct_chain"),
        "holder.store.save() must not conflate with local `store: StoreA`:\n{callers}"
    );
    assert!(
        callers.contains("? [18-22] pub fn macro_chain"),
        "assert!(holder.store.save()) must not conflate with local `store: StoreA`:\n{callers}"
    );

    let macro_callees = fx.trace(&["src/chain.rs#macro_chain", "-d", "callees"]);
    assert!(
        macro_callees.contains("(? 2 candidates"),
        "chained field call inside macro must stay ambiguous rather than resolving to local `store`:\n{macro_callees}"
    );
}

#[test]
fn review_inner_shadowing_stops_outward_walk() {
    let fx = Fx::new("inner-shadow");
    fx.write(
        "src/shadow.py",
        "\
class ServiceA:
    def run(self):
        return 1

class ServiceB:
    def run(self):
        return 2

svc = ServiceA()

def handle(svc):
    return svc.run()
",
    );
    fx.write(
        "src/shadow.rs",
        "\
pub struct StoreA;
impl StoreA {
    pub fn new() -> Self { StoreA }
    pub fn save(&self) -> u32 { 1 }
}

pub struct StoreB;
impl StoreB {
    pub fn save(&self) -> u32 { 2 }
}

pub fn shadowed_let() -> u32 {
    let x = StoreA::new();
    let _ = x;
    let x = make_store_b();
    x.save()
}

pub fn shadowed_closure(unknown_iter: UnknownIter) {
    let x = StoreA::new();
    let _ = x;
    unknown_iter.map(|x| x.save());
}
",
    );
    fx.write(
        "src/shadow.go",
        "\
package shadow

type WorkerA struct{}
func (a *WorkerA) Run() {}

type WorkerB struct{}
func (b *WorkerB) Run() {}

func shadowedRange(items []*WorkerA) {
	x := &WorkerA{}
	_ = x
	for x := range items {
		x.Run()
	}
}
",
    );

    let py = fx.trace(&["src/shadow.py#ServiceA.run"]);
    assert!(
        py.contains("? [11-12] def handle(svc)"),
        "untyped Python param `svc` must shadow module `svc = ServiceA()`:\n{py}"
    );

    let rs = fx.trace(&["src/shadow.rs#StoreA.save"]);
    assert!(
        rs.contains("? [12-17] pub fn shadowed_let"),
        "Rust `let x = make_store_b()` must shadow earlier `let x = StoreA::new()`:\n{rs}"
    );
    assert!(
        rs.contains("? [19-23] pub fn shadowed_closure"),
        "Rust closure param `|x|` on unknown iter must shadow outer `x`:\n{rs}"
    );

    let go = fx.trace(&["src/shadow.go#WorkerA.Run"]);
    assert!(
        go.contains("? [9-15] func shadowedRange"),
        "Go `for x := range items` must shadow outer `x := &WorkerA{{}}`:\n{go}"
    );
}

#[test]
fn review_callee_dedup_preserves_distinct_resolved_owners() {
    let fx = Fx::new("callee-dedup");
    fx.write(
        "src/dedup.rs",
        "\
pub struct Store;
impl Store { pub fn save(&self) -> u32 { 1 } }
pub struct Cache;
impl Cache { pub fn save(&self) -> u32 { 2 } }

pub fn iter_closure(items: Vec<Store>, other: Vec<Cache>) -> Vec<u32> {
    let _a: Vec<u32> = other.iter().map(|x| x.save()).collect();
    items.iter().map(|x| x.save()).collect()
}
",
    );

    let callees = fx.trace(&["src/dedup.rs#iter_closure", "-d", "callees"]);
    assert!(
        callees.contains("src/dedup.rs:4-4 pub fn save(&self) -> u32"),
        "Cache::save must appear in callees:\n{callees}"
    );
    assert!(
        callees.contains("src/dedup.rs:2-2 pub fn save(&self) -> u32"),
        "Store::save must NOT be collapsed into Cache::save (x2):\n{callees}"
    );
    assert!(
        !callees.contains("(×2)"),
        "distinct resolved owners must not merge with (×2):\n{callees}"
    );
}

#[test]
fn review_rhs_destructuring_preserved_and_lhs_rejected() {
    let fx = Fx::new("rhs-destruct");
    fx.write(
        "src/destruct.ts",
        "\
export function handler() {}

export function lhsOnly(obj: { handler: () => void }) {
  const { handler } = obj;
  return handler;
}

export function rhsDestructure() {
  const { bind } = handler;
  return bind;
}
",
    );

    let out = fx.trace(&["src/destruct.ts#handler"]);
    assert_eq!(
        line_for(&out, 4),
        None,
        "LHS destructuring must stay excluded:\n{out}"
    );
    assert_eq!(
        line_for(&out, 9),
        Some("9\tconst { bind } = handler;  → assigned"),
        "RHS value-use in destructuring must be preserved:\n{out}"
    );
}

#[test]
fn review_mutex_guard_option_and_store_methods_not_conflated() {
    let fx = Fx::new("mutex-guard");
    fx.write(
        "src/guards.rs",
        "\
use std::sync::{Mutex, MutexGuard};

pub struct Store;
impl Store {
    pub fn save(&self) -> u32 { 1 }
    pub fn ok(&self) -> bool { true }
}

pub struct Alt;
impl Alt {
    pub fn save(&self) -> u32 { 2 }
    pub fn ok(&self) -> bool { false }
}

pub struct Holder {
    store: Mutex<Store>,
}

impl Holder {
    pub fn std_unwrap(&self) -> u32 {
        self.store.lock().unwrap().save()
    }
    pub fn std_try(&self) -> Result<u32, ()> {
        Ok(self.store.lock()?.save())
    }
    pub fn parking_lot_style(&self) -> u32 {
        self.store.lock().save()
    }
}

pub fn guard_option(g: MutexGuard<'_, Option<Store>>) -> u32 {
    g.unwrap().save()
}

pub fn guard_ok(g: MutexGuard<'_, Store>, alt: MutexGuard<'_, Alt>) -> bool {
    let _ = alt.ok();
    g.ok()
}
",
    );

    let save = fx.trace(&["src/guards.rs#Store.save"]);
    assert!(
        !save.contains("? ["),
        "all lock/guard save calls must resolve:\n{save}"
    );
    assert!(save.contains("self.store.lock().unwrap().save()"), "{save}");
    assert!(save.contains("self.store.lock()?.save()"), "{save}");
    assert!(save.contains("self.store.lock().save()"), "{save}");
    assert!(save.contains("g.unwrap().save()"), "{save}");

    let ok = fx.trace(&["src/guards.rs#Store.ok"]);
    assert!(
        !ok.contains("? ["),
        "MutexGuard<Store>.ok() must resolve to Store.ok:\n{ok}"
    );
    assert!(ok.contains("g.ok()"), "{ok}");
    assert!(
        !ok.contains("alt.ok()"),
        "MutexGuard<Alt>.ok() must be excluded:\n{ok}"
    );
}

#[test]
fn review_vec_macro_does_not_misinfer_factory_or_screaming_case() {
    let fx = Fx::new("vec-macro");
    fx.write(
        "src/vecs.rs",
        "\
pub struct Factory;
impl Factory {
    pub fn make_store() -> UnknownStore { loop {} }
    pub fn save(&self) {}
}

pub struct Store;
impl Store {
    pub fn new() -> Self { Store }
    pub fn save(&self) {}
}

pub fn from_factory() {
    let xs = vec![Factory::make_store()];
    xs[0].save();
}

pub fn from_ctor() {
    let ys = vec![Store::new()];
    ys[0].save();
}
",
    );

    let factory_save = fx.trace(&["src/vecs.rs#Factory.save"]);
    assert!(
        factory_save.contains("? [13-16] pub fn from_factory"),
        "vec![Factory::make_store()] must not be inferred as Vec<Factory>:\n{factory_save}"
    );
    assert!(
        !factory_save.contains("ys[0].save()"),
        "vec![Store::new()] must be excluded from Factory.save:\n{factory_save}"
    );

    let store_save = fx.trace(&["src/vecs.rs#Store.save"]);
    assert!(
        store_save.contains("  [18-21] pub fn from_ctor"),
        "vec![Store::new()] must resolve to Store.save without `?`:\n{store_save}"
    );
}

#[test]
fn review_staticmethod_ruby_super_php_parent_extern_param_and_tuple_struct() {
    let fx = Fx::new("misc-review");
    fx.write(
        "src/py_misc.py",
        "\
class Repo:
    def get(self):
        return 1

class OtherRepo:
    def get(self):
        return 2

class Service:
    def __init__(self):
        self.repo = make_repo()

    def use_repo(self):
        \"\"\"mention @staticmethod in docstring\"\"\"
        return self.repo.get()

    @staticmethod
    def static_use(first):
        return first.get()

def make_repo() -> Repo:
    return Repo()

def load(extern: bool):
    return extern
",
    );
    fx.write(
        "src/ruby_super.rb",
        "\
class Base
  def bar
    1
  end
end

class Other
  def bar
    2
  end
end

class Child < Base
  def go
    super.bar
  end
end
",
    );
    fx.write(
        "src/php_parent.php",
        "\
<?php
class Base {
    public function run() { return 1; }
}
class Other {
    public function run() { return 2; }
}
class Child extends Base {
    public function go() {
        return parent::run();
    }
}
",
    );
    fx.write(
        "src/tuple_struct.rs",
        "\
pub struct Store;
impl Store { pub fn save(&self) -> u32 { 1 } }
pub struct Alt;
impl Alt { pub fn save(&self) -> u32 { 2 } }
pub struct Wrap(pub Store);
pub fn use_wrap(w: Wrap) -> u32 {
    w.0.save()
}
",
    );

    let py_repo = fx.trace(&["src/py_misc.py#Repo.get"]);
    assert!(
        py_repo.contains("  [13-15] def use_repo(self)"),
        "forward-declared make_repo() and docstring '@staticmethod' must still resolve self.repo:\n{py_repo}"
    );
    assert!(
        py_repo.contains("? [17-19] def static_use(first)"),
        "@staticmethod first param must not be bound as self:\n{py_repo}"
    );

    let py_load = fx.trace(&["src/py_misc.py#load"]);
    assert!(
        !py_load.contains("decorated with extern"),
        "parameter named `extern` must not trigger extern attribute diagnostic:\n{py_load}"
    );

    let rb = fx.trace(&["src/ruby_super.rb#Base.bar"]);
    assert!(
        rb.contains("? [14-16] def go"),
        "Ruby super.bar invokes bar on super's return value and must stay `?`:\n{rb}"
    );

    let php_base = fx.trace(&["src/php_parent.php#Base.run"]);
    assert!(
        !php_base.contains("? ["),
        "PHP parent::run() must resolve to Base.run without `?`:\n{php_base}"
    );
    assert!(php_base.contains("parent::run()"), "{php_base}");
    let php_other = fx.trace(&["src/php_parent.php#Other.run"]);
    assert!(
        !php_other.contains("parent::run()"),
        "PHP parent::run() in Child extends Base must be excluded from Other.run:\n{php_other}"
    );

    let tuple_rs = fx.trace(&["src/tuple_struct.rs#Store.save"]);
    assert!(
        !tuple_rs.contains("? ["),
        "pub struct Wrap(pub Store) must index Store at field 0:\n{tuple_rs}"
    );
    assert!(tuple_rs.contains("w.0.save()"), "{tuple_rs}");
}

#[test]
fn t3_js_ts_monorepo_tsconfig_exports_subpath_esm_and_barrel_chase() {
    let fx = Fx::new("t3-js-monorepo");
    fx.write(
        "package.json",
        r#"{
  "name": "acme-root",
  "private": true,
  "workspaces": ["packages/*", "apps/*"]
}
"#,
    );
    fx.write(
        "tsconfig.base.json",
        r#"{
  // Base monorepo paths with JSONC comments and trailing commas
  "compilerOptions": {
    "baseUrl": ".",
    /* keep URL string intact: https://example.com//docs */
    "paths": {
      "@acme/alias": ["./packages/alias/src/index.ts",],
      "@acme/alias/*": ["./packages/alias/src/*",],
    },
  },
}
"#,
    );
    fx.write(
        "apps/web/tsconfig.json",
        r#"{
  // Inherits base paths via extensionless relative extends
  "extends": "../../tsconfig.base",
  "compilerOptions": {
    "strict": true,
  },
}
"#,
    );
    fx.write(
        "packages/core/package.json",
        r#"{
  "name": "@acme/core",
  "exports": {
    ".": {
      "types": "./dist/types/index.d.ts",
      "import": "./dist/esm/index.js",
      "require": "./dist/cjs/index.cjs"
    },
    "./*": {
      "types": "./dist/types/*.d.ts",
      "import": "./dist/esm/*.js"
    }
  }
}
"#,
    );
    fx.write(
        "packages/core/src/index.ts",
        "\
export * from \"./sub\";
export { orig as aliasedOp } from \"./renamed\";
export { default as DefaultOp } from \"./default_op\";
",
    );
    fx.write(
        "packages/core/src/sub.ts",
        "export { compute } from \"./impl\";\n",
    );
    fx.write(
        "packages/core/src/impl.ts",
        "export function compute(x: number): number {\n  return x + 1;\n}\n",
    );
    fx.write(
        "packages/core/src/renamed.ts",
        "export function orig(x: number): number {\n  return x * 2;\n}\n",
    );
    fx.write(
        "packages/core/src/default_op.ts",
        "export default function defaultOp(x: number): number {\n  return x * 3;\n}\n",
    );
    fx.write(
        "packages/core/src/math.ts",
        "export function compute(x: number): number {\n  return x + 100;\n}\n",
    );
    fx.write(
        "packages/alias/src/index.ts",
        "export function compute(x: number): number {\n  return x + 200;\n}\n",
    );
    fx.write(
        "apps/web/package.json",
        r##"{
  "name": "@acme/web",
  "imports": {
    "#internal/*": "./src/internal/*.ts"
  }
}
"##,
    );
    fx.write(
        "apps/web/src/internal/helper.ts",
        "export function compute(x: number): number {\n  return x + 300;\n}\n",
    );
    fx.write(
        "apps/web/src/util.ts",
        "\
export function compute(x: number): number {
  return x + 400;
}
export function join(a: string, b: string): string {
  return a + b;
}
",
    );
    fx.write(
        "apps/web/src/other_alias.ts",
        "export function aliasedOp(x: number): number {\n  return x - 1;\n}\n",
    );
    fx.write(
        "apps/web/src/app.ts",
        "\
import path from \"node:path\";
import { compute, aliasedOp, DefaultOp } from \"@acme/core\";
import * as coreNs from \"@acme/core\";

export function runCore(): number {
  const p = path.join(\"a\", \"b\");
  return compute(1) + coreNs.compute(2) + aliasedOp(3) + DefaultOp(4) + p.length;
}
",
    );
    fx.write(
        "apps/web/src/alias_caller.ts",
        "\
import { compute } from \"@acme/alias\";

export function runAlias(): number {
  return compute(10);
}
",
    );
    fx.write(
        "apps/web/src/esm_caller.ts",
        "\
import { compute } from \"./util.js\";

export function runEsm(): number {
  return compute(20);
}
",
    );
    fx.write(
        "apps/web/src/internal_caller.ts",
        "\
import { compute } from \"#internal/helper\";

export function runInternal(): number {
  return compute(30);
}
",
    );
    fx.write(
        "apps/web/src/math_caller.ts",
        "\
import { compute } from \"@acme/core/math\";

export function runMath(): number {
  return compute(40);
}
",
    );

    let core_impl = fx.trace(&["packages/core/src/impl.ts#compute"]);
    assert!(
        !core_impl.contains("? ["),
        "no `?` noise expected:\n{core_impl}"
    );
    assert!(core_impl.contains("apps/web/src/app.ts"), "{core_impl}");
    assert!(core_impl.contains("compute(1)"), "{core_impl}");
    assert!(!core_impl.contains("alias_caller.ts"), "{core_impl}");
    assert!(!core_impl.contains("esm_caller.ts"), "{core_impl}");
    assert!(!core_impl.contains("internal_caller.ts"), "{core_impl}");
    assert!(!core_impl.contains("math_caller.ts"), "{core_impl}");

    let alias_impl = fx.trace(&["packages/alias/src/index.ts#compute"]);
    assert!(!alias_impl.contains("? ["), "{alias_impl}");
    assert!(
        alias_impl.contains("apps/web/src/alias_caller.ts"),
        "{alias_impl}"
    );
    assert!(!alias_impl.contains("apps/web/src/app.ts"), "{alias_impl}");
    assert!(!alias_impl.contains("esm_caller.ts"), "{alias_impl}");

    let esm_impl = fx.trace(&["apps/web/src/util.ts#compute"]);
    assert!(!esm_impl.contains("? ["), "{esm_impl}");
    assert!(
        esm_impl.contains("apps/web/src/esm_caller.ts"),
        "{esm_impl}"
    );
    assert!(!esm_impl.contains("apps/web/src/app.ts"), "{esm_impl}");
    assert!(!esm_impl.contains("internal_caller.ts"), "{esm_impl}");

    let internal_impl = fx.trace(&["apps/web/src/internal/helper.ts#compute"]);
    assert!(!internal_impl.contains("? ["), "{internal_impl}");
    assert!(
        internal_impl.contains("apps/web/src/internal_caller.ts"),
        "{internal_impl}"
    );
    assert!(
        !internal_impl.contains("apps/web/src/app.ts"),
        "{internal_impl}"
    );

    let math_impl = fx.trace(&["packages/core/src/math.ts#compute"]);
    assert!(!math_impl.contains("? ["), "{math_impl}");
    assert!(
        math_impl.contains("apps/web/src/math_caller.ts"),
        "{math_impl}"
    );
    assert!(!math_impl.contains("apps/web/src/app.ts"), "{math_impl}");

    let other_alias = fx.trace(&["apps/web/src/other_alias.ts#aliasedOp"]);
    assert!(
        !other_alias.contains("apps/web/src/app.ts"),
        "barrel `export {{ orig as aliasedOp }}` must exclude app.ts from other_alias.ts:\n{other_alias}"
    );

    let util_join = fx.trace(&["apps/web/src/util.ts#join"]);
    assert!(
        !util_join.contains("path.join"),
        "node:path external receiver must be excluded:\n{util_join}"
    );

    let callees = fx.trace(&["apps/web/src/app.ts#runCore", "-d", "callees"]);
    assert!(
        callees.contains("packages/core/src/impl.ts:1-3")
            && !callees.contains("(? 5 candidates")
            && !callees.contains("(? 2 candidates"),
        "callees must resolve compute through unbuilt exports + 2-hop barrel without ambiguity:\n{callees}"
    );
    assert!(
        callees.contains("packages/core/src/renamed.ts:1-3"),
        "aliased barrel callee must resolve to renamed.ts#orig:\n{callees}"
    );
    assert!(
        !callees.contains("apps/web/src/util.ts:4-6"),
        "path.join must not link to workspace util.ts#join:\n{callees}"
    );
}

#[test]
fn t3_python_relative_absolute_type_checking_and_external_suppression() {
    let fx = Fx::new("t3-python-imports");
    fx.write(
        "src/pkg/__init__.py",
        "\
def g():
    return 10
",
    );
    fx.write(
        "src/pkg/util.py",
        "\
class Helper:
    pass


def f():
    return 1


def parse(raw):
    return raw.strip()
",
    );
    fx.write(
        "src/pkg/other.py",
        "\
def f():
    return 2


def g():
    return 20
",
    );
    fx.write("src/pkg/sub/__init__.py", "");
    fx.write(
        "src/pkg/sub/rel_caller.py",
        "\
import json
from typing import TYPE_CHECKING
from .. import g
from .. import util
from ..util import f
if TYPE_CHECKING:
    from ..util import Helper


def call_rel(h: \"Helper\"):
    a = f()
    b = util.f()
    c = g()
    d = json.parse(\"{}\")
    return (a, b, c, d, h)
",
    );
    fx.write(
        "src/pkg/sib_caller.py",
        "\
from .util import f
from .other import g


def call_sib():
    return f() + g()
",
    );
    fx.write(
        "tests/abs_caller.py",
        "\
import json
import pkg.other as po
from pkg.util import parse


def call_abs():
    x = po.f()
    y = po.g()
    z = parse(\" ok \")
    ext = json.parse(\"ignored\")
    return (x, y, z, ext)
",
    );

    let util_f = fx.trace(&["src/pkg/util.py#f"]);
    assert!(!util_f.contains("? ["), "{util_f}");
    assert!(util_f.contains("a = f()"), "{util_f}");
    assert!(util_f.contains("b = util.f()"), "{util_f}");
    assert!(util_f.contains("return f() + g()"), "{util_f}");
    assert!(
        !util_f.contains("x = po.f()"),
        "pkg.other alias call must be excluded from pkg.util#f:\n{util_f}"
    );

    let other_f = fx.trace(&["src/pkg/other.py#f"]);
    assert!(!other_f.contains("? ["), "{other_f}");
    assert!(other_f.contains("x = po.f()"), "{other_f}");
    assert!(!other_f.contains("a = f()"), "{other_f}");
    assert!(!other_f.contains("b = util.f()"), "{other_f}");

    let init_g = fx.trace(&["src/pkg/__init__.py#g"]);
    assert!(!init_g.contains("? ["), "{init_g}");
    assert!(init_g.contains("c = g()"), "{init_g}");
    assert!(
        !init_g.contains("return f() + g()"),
        "from .other import g must be excluded from pkg.__init__.g:\n{init_g}"
    );
    assert!(!init_g.contains("y = po.g()"), "{init_g}");

    let parse_out = fx.trace(&["src/pkg/util.py#parse"]);
    assert!(parse_out.contains("z = parse("), "{parse_out}");
    assert!(
        !parse_out.contains("json.parse"),
        "external import json must suppress json.parse():\n{parse_out}"
    );

    let helper_refs = fx.trace(&["src/pkg/util.py#Helper", "-d", "refs"]);
    assert!(
        helper_refs.contains("src/pkg/sub/rel_caller.py"),
        "TYPE_CHECKING import must be resolved:\n{helper_refs}"
    );

    let callees = fx.trace(&["tests/abs_caller.py#call_abs", "-d", "callees"]);
    assert!(callees.contains("src/pkg/other.py"), "{callees}");
    assert!(callees.contains("src/pkg/util.py"), "{callees}");
    assert!(
        callees.contains("json.parse"),
        "json.parse must be reported as external callee:\n{callees}"
    );
}

#[test]
fn t3_go_mod_internal_packages_aliases_and_stdlib_suppression() {
    let fx = Fx::new("t3-go-imports");
    fx.write("go.mod", "module my/mod\n\ngo 1.22\n");
    fx.write(
        "pkg/do.go",
        "\
package pkg

func Do() int {
	return 1
}

func Marshal(v any) []byte {
	return nil
}
",
    );
    fx.write(
        "other/do.go",
        "\
package other

func Do() int {
	return 2
}
",
    );
    fx.write(
        "a/util/run.go",
        "\
package util

func Run() int {
	return 10
}
",
    );
    fx.write(
        "b/util/run.go",
        "\
package util

func Run() int {
	return 20
}
",
    );
    fx.write(
        "cmd/main.go",
        "\
package main

import (
	\"encoding/json\"
	\"fmt\"
	p \"my/mod/pkg\"
	\"my/mod/other\"
	\"my/mod/a/util\"
)

type Logger struct{}

func (Logger) Println(s string) {}

func run(l Logger) int {
	a := p.Do()
	b := other.Do()
	c := util.Run()
	_, _ = json.Marshal(nil)
	fmt.Println(\"stdlib\")
	l.Println(\"workspace\")
	return a + b + c
}
",
    );
    fx.write(
        "cmd/dot.go",
        "\
package main

import . \"my/mod/pkg\"

func dotCall() int {
	return Do()
}
",
    );

    let pkg_do = fx.trace(&["pkg/do.go#Do"]);
    assert!(!pkg_do.contains("? ["), "{pkg_do}");
    assert!(pkg_do.contains("a := p.Do()"), "{pkg_do}");
    assert!(pkg_do.contains("return Do()"), "{pkg_do}");
    assert!(!pkg_do.contains("b := other.Do()"), "{pkg_do}");

    let a_util_run = fx.trace(&["a/util/run.go#Run"]);
    assert!(!a_util_run.contains("? ["), "{a_util_run}");
    assert!(a_util_run.contains("c := util.Run()"), "{a_util_run}");

    let b_util_run = fx.trace(&["b/util/run.go#Run"]);
    assert!(
        !b_util_run.contains("c := util.Run()"),
        "import my/mod/a/util must exclude b/util.Run despite identical package name:\n{b_util_run}"
    );

    let pkg_marshal = fx.trace(&["pkg/do.go#Marshal"]);
    assert!(
        !pkg_marshal.contains("json.Marshal"),
        "encoding/json stdlib import must suppress json.Marshal:\n{pkg_marshal}"
    );

    let logger_println = fx.trace(&["cmd/main.go#Logger.Println"]);
    assert!(!logger_println.contains("? ["), "{logger_println}");
    assert!(
        logger_println.contains("l.Println(\"workspace\")"),
        "{logger_println}"
    );
    assert!(
        !logger_println.contains("fmt.Println"),
        "fmt stdlib import must suppress fmt.Println:\n{logger_println}"
    );

    let callees = fx.trace(&["cmd/main.go#run", "-d", "callees"]);
    assert!(callees.contains("pkg/do.go:3-5"), "{callees}");
    assert!(callees.contains("other/do.go:3-5"), "{callees}");
    assert!(callees.contains("a/util/run.go:3-5"), "{callees}");
    assert!(!callees.contains("b/util/run.go"), "{callees}");
    assert!(callees.contains("json.Marshal"), "{callees}");
    assert!(callees.contains("fmt.Println"), "{callees}");
}

#[test]
fn t3_rust_use_trees_external_suppression_and_local_shadowing() {
    let fx = Fx::new("t3-rust-imports");
    fx.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde_json = \"1\"\n",
    );
    fx.write(
        "src/lib.rs",
        "pub mod store;\npub mod other;\npub mod parser;\npub mod sub;\npub mod callers;\n",
    );
    fx.write(
        "src/store.rs",
        "\
pub struct Store;

impl Store {
    pub fn save(&self) -> u32 {
        10
    }
}

pub fn save() -> u32 {
    1
}
",
    );
    fx.write(
        "src/other.rs",
        "\
pub fn save() -> u32 {
    2
}

pub fn baz() -> u32 {
    99
}
",
    );
    fx.write(
        "src/parser.rs",
        "\
pub fn from_str(s: &str) -> usize {
    s.len()
}
",
    );
    fx.write(
        "src/sub/mod.rs",
        "\
pub mod child;

pub fn baz() -> u32 {
    7
}
",
    );
    fx.write(
        "src/sub/child.rs",
        "\
use super::baz;

pub fn call_super() -> u32 {
    baz()
}
",
    );
    fx.write(
        "src/callers.rs",
        "\
use crate::store::{self, save, Store};
use crate::other as other_mod;
use serde_json as json;

pub fn direct_store_save() -> u32 {
    save() + store::save()
}

pub fn call_other_mod() -> u32 {
    other_mod::save()
}

pub fn call_external(raw: &str) -> usize {
    json::from_str(raw)
}

pub fn local_shadow_beats_external_import(json: &Store) -> u32 {
    json.save()
}

pub fn local_shadow_beats_unqualified_import() -> u32 {
    let save = || 42u32;
    save()
}
",
    );
    fx.write(
        "src/other_caller.rs",
        "\
use crate::other::save;

pub fn direct_other_save() -> u32 {
    save()
}
",
    );

    let store_save = fx.trace(&["src/store.rs:9"]);
    assert!(
        store_save.contains("save() + store::save()"),
        "{store_save}"
    );
    assert!(
        !store_save.contains("other_mod::save()"),
        "other_mod::save() must be excluded from store::save:\n{store_save}"
    );
    assert!(
        !store_save.contains("direct_other_save"),
        "use crate::other::save must be excluded from store::save:\n{store_save}"
    );
    assert!(
        store_save.contains("? [21-24] pub fn local_shadow_beats_unqualified_import"),
        "local let save closure must shadow file import and not be promoted to Target:\n{store_save}"
    );
    assert!(
        store_save.contains("  [5-7] pub fn direct_store_save"),
        "unshadowed store::save must be Target without `?`:\n{store_save}"
    );

    let store_method = fx.trace(&["src/store.rs#Store.save"]);
    assert!(
        store_method.contains("  [17-19] pub fn local_shadow_beats_external_import")
            && store_method.contains("json.save()"),
        "local param `json: &Store` must shadow `use serde_json as json;`:\n{store_method}"
    );

    let parser_from_str = fx.trace(&["src/parser.rs#from_str"]);
    assert!(
        !parser_from_str.contains("json::from_str"),
        "external `use serde_json as json;` must suppress json::from_str:\n{parser_from_str}"
    );

    let sub_baz = fx.trace(&["src/sub/mod.rs#baz"]);
    assert!(!sub_baz.contains("? ["), "{sub_baz}");
    assert!(sub_baz.contains("src/sub/child.rs"), "{sub_baz}");

    let other_baz = fx.trace(&["src/other.rs#baz"]);
    assert!(!other_baz.contains("src/sub/child.rs"), "{other_baz}");

    let ext_callees = fx.trace(&["src/callers.rs#call_external", "-d", "callees"]);
    assert!(
        !ext_callees.contains("src/parser.rs"),
        "json::from_str must not resolve to workspace parser::from_str:\n{ext_callees}"
    );
    assert!(ext_callees.contains("json.from_str"), "{ext_callees}");
}

#[test]
fn t3_multi_worktree_shared_engine_isolation_and_invalidation() {
    let wt_a = Fx::new("t3-wt-a");
    let wt_b = Fx::new("t3-wt-b");

    for (wt, mapped_pkg) in [(&wt_a, "alpha"), (&wt_b, "beta")] {
        wt.write(
            "tsconfig.json",
            &format!(
                r#"{{
  "compilerOptions": {{
    "baseUrl": ".",
    "paths": {{
      "@acme/core": ["./packages/{mapped_pkg}/src/index.ts"]
    }}
  }}
}}
"#
            ),
        );
        wt.write(
            "packages/alpha/src/index.ts",
            "export function compute(x: number): number {\n  return x + 1;\n}\n",
        );
        wt.write(
            "packages/beta/src/index.ts",
            "export function compute(x: number): number {\n  return x + 2;\n}\n",
        );
        wt.write(
            "src/app.ts",
            "import { compute } from \"@acme/core\";\nexport function run(): number {\n  return compute(5);\n}\n",
        );
    }

    let ws = Workspace::new(vec![wt_a.dir.clone(), wt_b.dir.clone()], false, false).unwrap();
    let shared = Engine::new(ws, Config::default());

    let run_trace = |base: &PathBuf, target: &str| {
        let scoped = shared.scoped(Some(base.to_str().unwrap())).unwrap();
        trace(
            &scoped,
            &TraceRequest {
                target: target.to_string(),
                direction: Direction::Callers,
                depth: 1,
                budget: None,
            },
        )
    };

    let a_alpha = run_trace(&wt_a.dir, "packages/alpha/src/index.ts#compute");
    let a_beta = run_trace(&wt_a.dir, "packages/beta/src/index.ts#compute");
    let b_alpha = run_trace(&wt_b.dir, "packages/alpha/src/index.ts#compute");
    let b_beta = run_trace(&wt_b.dir, "packages/beta/src/index.ts#compute");

    assert!(!a_alpha.contains("? ["), "{a_alpha}");
    assert!(a_alpha.contains("src/app.ts"), "{a_alpha}");
    assert!(!a_beta.contains("src/app.ts"), "{a_beta}");

    assert!(!b_beta.contains("? ["), "{b_beta}");
    assert!(b_beta.contains("src/app.ts"), "{b_beta}");
    assert!(!b_alpha.contains("src/app.ts"), "{b_alpha}");

    wt_a.write(
        "tsconfig.json",
        r#"{
  // updated mapping to beta
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@acme/core": ["./packages/beta/src/index.ts"]
    }
  }
}
"#,
    );

    let a_alpha_after = run_trace(&wt_a.dir, "packages/alpha/src/index.ts#compute");
    let a_beta_after = run_trace(&wt_a.dir, "packages/beta/src/index.ts#compute");
    assert!(
        !a_alpha_after.contains("src/app.ts"),
        "edited tsconfig must invalidate cached manifest:\n{a_alpha_after}"
    );
    assert!(
        !a_beta_after.contains("? [") && a_beta_after.contains("src/app.ts"),
        "edited tsconfig must resolve @acme/core to beta:\n{a_beta_after}"
    );
}

#[test]
fn t3_bounded_cyclic_tsconfig_and_cyclic_barrels() {
    let fx = Fx::new("t3-cycles");
    fx.write("tsconfig.a.json", r#"{"extends": "./tsconfig.b.json"}"#);
    fx.write("tsconfig.b.json", r#"{"extends": "./tsconfig.a.json"}"#);
    fx.write("tsconfig.json", r#"{"extends": "./tsconfig.a.json"}"#);
    fx.write("src/barrel_a.ts", "export * from \"./barrel_b\";\n");
    fx.write("src/barrel_b.ts", "export * from \"./barrel_a\";\n");
    fx.write(
        "src/real.ts",
        "export function targetFn(): number {\n  return 1;\n}\n",
    );
    fx.write(
        "src/other.ts",
        "export function targetFn(): number {\n  return 2;\n}\n",
    );
    fx.write(
        "src/caller.ts",
        "\
import { targetFn } from \"./barrel_a\";

export function useCycle(): number {
  return targetFn();
}
",
    );

    let out = fx.trace(&["src/real.ts#targetFn"]);
    assert!(out.contains("==> callers of targetFn"), "{out}");
}

#[test]
fn t3_built_dist_monorepo_and_cjs_class_and_unresolved_alias_safety() {
    let fx = Fx::new("t3-built-dist-cjs");
    fx.write(
        "package.json",
        r#"{
  "name": "built-root",
  "private": true,
  "workspaces": ["packages/*", "apps/*"]
}
"#,
    );
    fx.write(
        "packages/core/package.json",
        r#"{
  "name": "@built/core",
  "exports": {
    ".": {
      "types": "./dist/types/index.d.ts",
      "import": "./dist/esm/index.js"
    }
  }
}
"#,
    );
    fx.write(
        "packages/core/src/index.ts",
        "export function compute(x: number): number {\n  return x + 1;\n}\n",
    );
    fx.write(
        "packages/core/dist/esm/index.js",
        "export function compute(x) {\n  return x + 1;\n}\n",
    );
    fx.write(
        "packages/core/dist/types/index.d.ts",
        "export declare function compute(x: number): number;\n",
    );
    fx.write(
        "packages/other/src/index.ts",
        "export function compute(x: number): number {\n  return x + 2;\n}\n",
    );
    fx.write(
        "apps/web/src/util.ts",
        "export function compute(x: number): number {\n  return x + 3;\n}\n",
    );
    fx.write(
        "apps/web/src/util.js",
        "export function compute(x) {\n  return x + 3;\n}\n",
    );
    fx.write(
        "apps/web/src/store.js",
        "\
class Store {
  static save() {
    return 1;
  }
}
module.exports = Store;
",
    );
    fx.write(
        "apps/web/src/other_store.js",
        "\
class Store {
  static save() {
    return 2;
  }
}
module.exports = Store;
",
    );
    fx.write(
        "apps/web/src/barrel.ts",
        "export { default } from \"./widget\";\n",
    );
    fx.write(
        "apps/web/src/widget.ts",
        "export default class Widget {\n  static render(): number {\n    return 1;\n  }\n}\n",
    );
    fx.write(
        "apps/web/src/other_widget.ts",
        "export default class Widget {\n  static render(): number {\n    return 2;\n  }\n}\n",
    );
    fx.write(
        "apps/web/src/app.ts",
        "\
import { compute } from \"@built/core\";
import { compute as esmCompute } from \"./util.js\";
import Widget from \"./barrel\";

export function run(): number {
  return compute(1) + esmCompute(2) + Widget.render();
}
",
    );
    fx.write(
        "apps/web/src/esm_direct.ts",
        "\
import { compute } from \"./util.js\";

export function runEsm(): number {
  return compute(5);
}
",
    );
    fx.write(
        "apps/web/src/cjs_caller.js",
        "\
const Store = require(\"./store\");

function persist() {
  return Store.save();
}
",
    );
    fx.write(
        "apps/web/src/unconfigured_alias.ts",
        "\
import { compute } from \"@/utils\";

export function viaAlias(): number {
  return compute(9);
}
",
    );

    let core_src = fx.trace(&["packages/core/src/index.ts#compute"]);
    assert!(
        core_src.contains("apps/web/src/app.ts")
            && core_src.contains("  [5-7] export function run(): number"),
        "built dist/esm/index.js on disk must still resolve to packages/core/src/index.ts:\n{core_src}"
    );
    assert!(
        core_src.contains("apps/web/src/unconfigured_alias.ts"),
        "unconfigured @/utils path alias must stay `?` (not dropped as External):\n{core_src}"
    );

    let util_ts = fx.trace(&["apps/web/src/util.ts#compute"]);
    assert!(
        util_ts.contains("apps/web/src/esm_direct.ts")
            && util_ts.contains("  [3-5] export function runEsm(): number"),
        "./util.js must prefer sibling util.ts over built util.js:\n{util_ts}"
    );

    let cjs_store = fx.trace(&["apps/web/src/store.js#Store.save"]);
    assert!(!cjs_store.contains("? ["), "{cjs_store}");
    assert!(
        cjs_store.contains("apps/web/src/cjs_caller.js") && cjs_store.contains("Store.save()"),
        "CJS `const Store = require(\"./store\"); Store.save()` must match Store.save:\n{cjs_store}"
    );
    let other_store = fx.trace(&["apps/web/src/other_store.js#Store.save"]);
    assert!(!other_store.contains("cjs_caller.js"), "{other_store}");

    let widget_render = fx.trace(&["apps/web/src/widget.ts#Widget.render"]);
    assert!(!widget_render.contains("? ["), "{widget_render}");
    assert!(widget_render.contains("Widget.render()"), "{widget_render}");
    let other_widget = fx.trace(&["apps/web/src/other_widget.ts#Widget.render"]);
    assert!(!other_widget.contains("Widget.render()"), "{other_widget}");
}

#[test]
fn t3_workspace_boundary_blocks_out_of_workspace_relative_imports() {
    let outside = Fx::new("t3-outside-secret");
    outside.write(
        "secret.ts",
        "export function secret(): number {\n  return 999;\n}\n",
    );
    let fx = Fx::new("t3-ws-boundary");
    let rel_escape = format!(
        "../../{}/secret.ts",
        outside.dir.file_name().unwrap().to_str().unwrap()
    );
    fx.write(
        "src/local.ts",
        "export function alias(): number {\n  return 1;\n}\n",
    );
    fx.write(
        "src/app.ts",
        &format!(
            "import {{ secret as alias }} from \"{rel_escape}\";\nexport function run(): number {{\n  return alias();\n}}\n"
        ),
    );

    let callees = fx.trace(&["src/app.ts#run", "-d", "callees"]);
    assert!(
        !callees.contains("secret.ts") && !callees.contains("export function secret"),
        "out-of-workspace import must never read or resolve outside workspace:\n{callees}"
    );
}

#[test]
fn t3_rust_inline_mod_tests_super_self_and_unknown_crate_safety() {
    let fx = Fx::new("t3-rust-inline-mod");
    fx.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmy_ext_dep = \"1\"\n",
    );
    fx.write("src/lib.rs", "pub mod foo;\npub mod other;\n");
    fx.write(
        "src/foo.rs",
        "\
pub fn target_op() -> u32 {
    1
}

mod helpers {
    pub fn helper_op() -> u32 {
        2
    }
}

pub fn via_self() -> u32 {
    self::target_op() + helpers::helper_op()
}

#[cfg(test)]
mod tests {
    use super::target_op;
    use super::helpers::helper_op;

    #[test]
    fn tests_super_target() {
        let _ = target_op();
        let _ = super::target_op();
        let _ = helper_op();
    }
}
",
    );
    fx.write(
        "src/other.rs",
        "\
pub fn target_op() -> u32 {
    9
}

pub fn helper_op() -> u32 {
    9
}

pub fn dep_call() -> u32 {
    my_ext_dep::target_op()
}

pub fn unknown_crate_call() -> u32 {
    unlisted_sibling::target_op()
}
",
    );

    let foo_target = fx.trace(&["src/foo.rs#target_op"]);
    assert!(
        foo_target.contains("  [11-13] pub fn via_self() -> u32"),
        "self::target_op() must resolve to src/foo.rs#target_op:\n{foo_target}"
    );
    assert!(
        foo_target.contains("tests_super_target") && !foo_target.contains("? [20-25]"),
        "mod tests `use super::target_op` must resolve to src/foo.rs#target_op without `?`:\n{foo_target}"
    );
    assert!(
        !foo_target.contains("my_ext_dep::target_op()"),
        "Cargo.toml [dependencies] crate must be suppressed as External:\n{foo_target}"
    );

    let other_target = fx.trace(&["src/other.rs#target_op"]);
    assert!(
        !other_target.contains("tests_super_target") && !other_target.contains("via_self"),
        "src/foo.rs mod tests and self:: calls must be excluded from src/other.rs#target_op:\n{other_target}"
    );
    assert!(
        other_target.contains("unknown_crate_call"),
        "undeclared unknown crate must stay `?` (not dropped as External):\n{other_target}"
    );

    let helper_target = fx.trace(&["src/foo.rs#helpers.helper_op"]);
    assert!(
        helper_target.contains("via_self") && helper_target.contains("tests_super_target"),
        "inline mod helpers::helper_op must resolve from both outer and mod tests:\n{helper_target}"
    );
}

#[test]
fn t3_python_reexported_class_dotted_module_wildcard_and_unknown_root() {
    let fx = Fx::new("t3-py-reexport-wild");
    fx.write("src/pkg/__init__.py", "from .client import Client\n");
    fx.write(
        "src/pkg/client.py",
        "\
class Client:
    @staticmethod
    def fetch():
        return 1
",
    );
    fx.write(
        "src/pkg/other_client.py",
        "\
class Client:
    @staticmethod
    def fetch():
        return 2
",
    );
    fx.write("src/pkg/sub/__init__.py", "from .impl import compute\n");
    fx.write("src/pkg/sub/impl.py", "def compute():\n    return 10\n");
    fx.write(
        "src/pkg/wild/__init__.py",
        "from .hidden import compute\nfrom .more import *\n",
    );
    fx.write("src/pkg/wild/hidden.py", "def compute():\n    return 20\n");
    fx.write("src/pkg/wild/more.py", "def extra():\n    return 30\n");
    fx.write("src/pkg/wild/other_mod.py", "def extra():\n    return 40\n");
    fx.write(
        "src/app.py",
        "\
import pkg.sub
from pkg import Client
from pkg.wild import extra
import backend.custom


def run():
    a = Client.fetch()
    b = pkg.sub.compute()
    c = extra()
    d = backend.custom.extra()
    return (a, b, c, d)
",
    );

    let client_fetch = fx.trace(&["src/pkg/client.py#Client.fetch"]);
    assert!(!client_fetch.contains("? ["), "{client_fetch}");
    assert!(
        client_fetch.contains("a = Client.fetch()"),
        "{client_fetch}"
    );
    let other_fetch = fx.trace(&["src/pkg/other_client.py#Client.fetch"]);
    assert!(!other_fetch.contains("a = Client.fetch()"), "{other_fetch}");

    let sub_compute = fx.trace(&["src/pkg/sub/impl.py#compute"]);
    assert!(!sub_compute.contains("? ["), "{sub_compute}");
    assert!(
        sub_compute.contains("b = pkg.sub.compute()"),
        "{sub_compute}"
    );
    let wild_compute = fx.trace(&["src/pkg/wild/hidden.py#compute"]);
    assert!(
        !wild_compute.contains("b = pkg.sub.compute()"),
        "{wild_compute}"
    );

    let wild_extra = fx.trace(&["src/pkg/wild/more.py#extra"]);
    assert!(
        wild_extra.contains("c = extra()"),
        "wildcard `from .more import *` must not drop legitimate caller in more.py:\n{wild_extra}"
    );
    assert!(
        wild_extra.contains("d = backend.custom.extra()"),
        "unknown absolute package `backend.custom` must stay `?` (not dropped as External):\n{wild_extra}"
    );
}
