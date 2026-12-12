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
