//! `trace`: how symbols connect — callers, callees, references and
//! implementations.
//!
//! Resolution is syntactic. A word search finds candidate lines; tree-sitter
//! classifies each occurrence (call, reference or import — comments and
//! strings are dropped); outlines attribute it to its enclosing function.
//! Definitions that share a name are told apart where syntax allows
//! (`Type::f`, `self.f`, Go packages, the enclosing class, the defining file)
//! and sites that stay ambiguous are marked `?`. There is no type inference:
//! `x.f()` on an unknown receiver matches every `f`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use rayon::prelude::*;
use tree_sitter::{Node, Tree};

use crate::engine::Engine;
use crate::lang::LangId;
use crate::outline::{Kind, Outline, Symbol};
use crate::source::Source;
use crate::util::plural;
use crate::walk;
use crate::workspace::{PathError, ResolvedMdTarget};

pub const DEFAULT_TRACE_BUDGET: usize = 4000;
/// Occurrence lines scanned per trace level.
const MAX_SITES: usize = 20_000;
/// Symbols expanded per level when depth > 1.
const MAX_EXPAND: usize = 24;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    Callers,
    Callees,
    Refs,
    Impls,
}

impl Direction {
    fn noun(self) -> &'static str {
        match self {
            Direction::Callers => "callers",
            Direction::Callees => "callees",
            Direction::Refs => "references",
            Direction::Impls => "implementations",
        }
    }
}

pub struct TraceRequest {
    pub target: String,
    pub direction: Direction,
    pub depth: usize,
    pub budget: Option<usize>,
}

#[derive(Clone)]
struct Def {
    src: Arc<Source>,
    o: Arc<Outline>,
    i: usize,
}

impl Def {
    fn sym(&self) -> &Symbol {
        &self.o.symbols[self.i]
    }
    fn key(&self) -> (PathBuf, u32) {
        (self.src.path.clone(), self.sym().start)
    }
    fn info(&self) -> Info {
        let s = self.sym();
        let (owner, owner_is_module) = match owner_type_with_kind(&self.o, self.i) {
            Some((name, is_mod)) => (Some(name), is_mod),
            None => (None, false),
        };
        Info {
            name: s.name.clone(),
            path: self.src.path.clone(),
            dir: self
                .src
                .path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            owner,
            owner_is_module,
            package: package_of(&self.src),
            lang: self.src.lang,
            kind: s.kind,
            accessor: is_accessor(&self.src, s),
        }
    }
}

/// A getter or property: `obj.name` reads it, so a mention without
/// parentheses is not the callable handed around.
fn is_accessor(src: &Source, s: &Symbol) -> bool {
    match src.lang {
        Some(LangId::JavaScript | LangId::TypeScript | LangId::Tsx) => s
            .label
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .take_while(|w| *w != s.name)
            .any(|w| matches!(w, "get" | "set")),
        Some(LangId::Python) => (s.start..s.def).any(|row| {
            let line = trim_ascii_start(src.line(row as usize));
            line.starts_with(b"@")
                && (line.windows(8).any(|w| w == b"property") || line.ends_with(b".setter"))
        }),
        _ => false,
    }
}

/// What attribution needs to know about a definition.
#[derive(Clone)]
struct Info {
    name: String,
    path: PathBuf,
    dir: PathBuf,
    owner: Option<String>,
    owner_is_module: bool,
    package: Option<String>,
    lang: Option<LangId>,
    kind: Kind,
    /// A getter/setter or `@property`.
    accessor: bool,
}

impl Info {
    fn is_method(&self) -> bool {
        self.owner.is_some() && !self.owner_is_module
    }
}

fn is_callable(k: Kind) -> bool {
    matches!(
        k,
        Kind::Function | Kind::Method | Kind::Constructor | Kind::Test | Kind::Macro
    )
}

fn last_segment(s: &str) -> &str {
    let s = s.rsplit("::").next().unwrap_or(s);
    s.rsplit('.').next().unwrap_or(s)
}

/// `io::Error` → `Error`, `&'a mut S` → `S`, `Box<dyn E>` → `Box`.
fn type_base_name(s: &str) -> String {
    let s = s.split('<').next().unwrap_or(s).trim();
    let s = s.rsplit(char::is_whitespace).next().unwrap_or(s);
    last_segment(s.trim_start_matches(['&', '*'])).to_string()
}

fn owner_type_with_kind(o: &Outline, i: usize) -> Option<(String, bool)> {
    let s = &o.symbols[i];
    if let Some(sc) = &s.scope {
        return Some((type_base_name(sc), false));
    }
    let mut p = s.parent;
    while let Some(j) = p {
        let t = &o.symbols[j as usize];
        if t.kind.is_type_like() {
            return Some((type_base_name(&t.name), t.kind == Kind::Module));
        }
        p = t.parent;
    }
    None
}

fn owner_type(o: &Outline, i: usize) -> Option<String> {
    owner_type_with_kind(o, i).map(|(name, _)| name)
}

/// Type enclosing a line (the type itself when the line is in its body).
fn type_at(o: &Outline, line0: u32) -> Option<String> {
    let i = o.innermost_at(line0)?;
    if o.symbols[i].kind.is_type_like() {
        return Some(type_base_name(&o.symbols[i].name));
    }
    owner_type(o, i)
}

/// Go package name (its directory), used to attribute `pkg.Func()` calls.
fn package_of(src: &Source) -> Option<String> {
    if src.lang != Some(LangId::Go) {
        return None;
    }
    let text = &src.data[..src.data.len().min(8192)];
    for line in text.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"package ") {
            let name = String::from_utf8_lossy(rest).trim().to_string();
            return Some(name);
        }
    }
    None
}

fn enclosing_callable(o: &Outline, line0: u32) -> Option<usize> {
    let i = o.innermost_at(line0)?;
    let mut cur = Some(i);
    while let Some(j) = cur {
        let k = o.symbols[j].kind;
        if is_callable(k) || k == Kind::Property {
            return Some(j);
        }
        cur = o.symbols[j].parent.map(|p| p as usize);
    }
    Some(i)
}

pub(crate) use crate::search::is_test_path;

fn is_test_site(path: &str, outline: Option<&Outline>, sym: Option<usize>) -> bool {
    if is_test_path(path) {
        return true;
    }
    match (outline, sym) {
        (Some(o), Some(i)) => crate::search::symbol_is_test(o, i) || crate::search::file_is_test(o),
        (Some(o), None) => crate::search::file_is_test(o),
        _ => false,
    }
}

fn def_is_test(e: &Engine, d: &Def) -> bool {
    is_test_site(&e.ws.display(&d.src.path), Some(&d.o), Some(d.i))
}

fn group_is_test(e: &Engine, g: &Group) -> bool {
    let disp = e.ws.display(&g.src.path);
    if is_test_site(&disp, g.o.as_deref(), g.sym) {
        return true;
    }
    if g.sym.is_none()
        && let Some(o) = g.o.as_deref()
        && !g.sites.is_empty()
    {
        return g.sites.iter().all(|s| {
            o.innermost_at(s.line0)
                .is_some_and(|i| crate::search::symbol_is_test(o, i))
        });
    }
    false
}

// ---------------------------------------------------------------------------
// Target resolution

fn load_outline(e: &Engine, p: &str) -> Result<(Arc<Source>, Arc<Outline>), String> {
    let path = match e.ws.resolve(p) {
        Ok(path) => path,
        Err(PathError::NotFound(_)) => {
            let sugg = crate::workspace::suggest(p, &e.file_list(), 3);
            return Err(if sugg.is_empty() {
                format!("Not found: {p}")
            } else {
                format!("Not found: {p}. Did you mean: {}", sugg.join(", "))
            });
        }
        Err(PathError::Outside(r)) => {
            return Err(format!(
                "Outside the workspace: {} ({})",
                r.display(),
                crate::workspace::FENCE_HINT
            ));
        }
        Err(PathError::NoBase(msg)) => return Err(format!("{p}: {msg}")),
    };
    let src = e.load_text(&path).map_err(|x| format!("{p}: {x}"))?;
    let o = e
        .outline(&src)
        .ok_or_else(|| format!("{p}: no symbols (unsupported language)"))?;
    Ok((src, o))
}

fn parse_line_target(raw: &str) -> Option<(&str, u32)> {
    let parts: Vec<&str> = raw.rsplitn(3, ':').collect();
    match parts.as_slice() {
        [col, line, p] if col.parse::<u32>().is_ok() && line.parse::<u32>().is_ok() => {
            Some((*p, line.parse::<u32>().unwrap_or(1)))
        }
        [line, _, ..] if line.parse::<u32>().is_ok() => Some((
            &raw[..raw.len() - line.len() - 1],
            line.parse().unwrap_or(1),
        )),
        _ => None,
    }
}

/// The traced definition plus other definitions matching the query.
fn resolve_target(e: &Engine, raw: &str) -> Result<(Def, Vec<Def>), String> {
    let raw = raw.trim().trim_matches('`');
    let raw = raw.strip_suffix("()").unwrap_or(raw);
    if let Some(h) = raw.rfind('#') {
        let (p, name) = (&raw[..h], &raw[h + 1..]);
        if name.is_empty() {
            return Err("Empty symbol name after #".into());
        }
        if p.is_empty() {
            return lookup(e, name);
        }
        let (src, o) = load_outline(e, p)?;
        let found = o.find(name);
        if found.is_empty() {
            let sugg = o.suggest(name, 5);
            return Err(if sugg.is_empty() {
                format!("No symbol `{name}` in {p}")
            } else {
                format!(
                    "No symbol `{name}` in {p}. Did you mean: {}",
                    sugg.join(", ")
                )
            });
        }
        let defs: Vec<Def> = found
            .iter()
            .map(|&i| Def {
                src: src.clone(),
                o: o.clone(),
                i,
            })
            .collect();
        return Ok((defs[0].clone(), defs[1..].to_vec()));
    }
    // path:LINE[:COL] → the function enclosing that line.
    if let Some((p, line)) = parse_line_target(raw)
        && !p.is_empty()
    {
        let (src, o) = load_outline(e, p)?;
        let i = enclosing_callable(&o, line.saturating_sub(1))
            .ok_or_else(|| format!("No symbol encloses {p}:{line}"))?;
        return Ok((Def { src, o, i }, Vec::new()));
    }
    lookup(e, raw)
}

fn lookup(e: &Engine, name: &str) -> Result<(Def, Vec<Def>), String> {
    // A bare name is looked up in the tree the base belongs to.
    let base = e.ws.require_base().map_err(|msg| format!("trace: {msg}"))?;
    let root = e.ws.lookup_root(&base);
    let (hits, _) = crate::search::find_definitions(e, &root, name, 60);
    let mut defs: Vec<Def> = hits
        .into_iter()
        .map(|(src, o, i)| Def { src, o, i })
        .collect();
    if defs.is_empty() && e.limits.stopped().is_some() {
        return Err(format!(
            "`{name}` is not defined in the files examined before discovery stopped (trace needs a definition; pass path#Name)"
        ));
    }
    if defs.is_empty() {
        return Err(format!(
            "No definition of `{name}` found in the workspace (trace needs a definition; try search)"
        ));
    }
    let first = defs.remove(0);
    Ok((first, defs))
}

/// All definitions whose name is exactly one of `names`, found with one scan
/// of the tree `near` belongs to. Keys are the names.
fn defs_named(e: &Engine, near: &Path, names: &[String]) -> HashMap<String, Vec<Def>> {
    let mut out: HashMap<String, Vec<Def>> = HashMap::new();
    if names.is_empty() {
        return out;
    }
    let want: HashSet<&str> = names.iter().map(String::as_str).collect();
    let root = e.ws.lookup_root(near);
    let candidates = crate::search::definition_candidates(e, &root, names);
    let found: Vec<Def> = candidates
        .par_iter()
        .filter_map(|p| {
            // Parsing is most of the work here, so the deadline is checked
            // per file, not only while walking.
            if e.limits.expired() {
                return None;
            }
            let src = e.load_text(p).ok()?;
            let o = e.outline(&src)?;
            let defs: Vec<Def> = o
                .symbols
                .iter()
                .enumerate()
                .filter(|(_, s)| want.contains(s.name.as_str()))
                .map(|(i, _)| Def {
                    src: src.clone(),
                    o: o.clone(),
                    i,
                })
                .collect();
            Some(defs)
        })
        .flatten()
        .collect();
    for d in found {
        out.entry(d.sym().name.clone()).or_default().push(d);
    }
    for v in out.values_mut() {
        v.sort_by_key(|a| a.key());
    }
    out
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn word_matcher(names: &[String]) -> Option<RegexMatcher> {
    let pat = crate::search::word_pattern(names);
    RegexMatcherBuilder::new()
        .line_terminator(Some(b'\n'))
        .build(&pat)
        .ok()
}

/// Byte columns where `name` occurs as a whole word in `line`.
fn word_positions(line: &[u8], name: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    if name.is_empty() {
        return out;
    }
    let first_word = is_word(name[0]);
    let last_word = is_word(name[name.len() - 1]);
    for pos in memchr::memmem::find_iter(line, name) {
        let before_ok = !first_word || pos == 0 || !is_word(line[pos - 1]);
        let end = pos + name.len();
        let after_ok = !last_word || end >= line.len() || !is_word(line[end]);
        if before_ok && after_ok {
            out.push(pos);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Occurrence classification

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OccKind {
    Call,
    Ref,
    Import,
}

const CALL_KINDS: &[&str] = &[
    "call_expression",
    "call",
    "method_invocation",
    "invocation_expression",
    "macro_invocation",
    "new_expression",
    "object_creation_expression",
    "message_expression",
    "function_call",
    "function_call_expression",
    "member_call_expression",
    "scoped_call_expression",
    "nullsafe_member_call_expression",
    "command",
    "method_call",
    "constructor_invocation",
    "explicit_constructor_invocation",
];

fn is_string_kind(k: &str) -> bool {
    k.contains("string")
        || matches!(
            k,
            "heredoc_body" | "char_literal" | "character_literal" | "rune_literal" | "regex"
        )
}

/// How a callable's name is used when it is not called: evidence that it
/// can run later, never that it does.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ValueUse {
    /// An argument of a call; the text is that call's callee.
    PassedTo(String),
    /// The value of an assignment, initializer or field.
    Assigned,
    Returned,
}

/// What an occurrence is, syntactically.
struct Class {
    kind: OccKind,
    /// Inside a closure nested in the enclosing named symbol.
    in_closure: bool,
    /// Set for non-call mentions in a value position.
    value: Option<ValueUse>,
}

/// Anonymous functions. Ruby's `block` is one too, but `block` means a plain
/// statement block in most other grammars.
fn is_closure_kind(k: &str, lang: Option<LangId>) -> bool {
    matches!(
        k,
        "closure_expression"
            | "arrow_function"
            | "function_expression"
            | "lambda"
            | "lambda_expression"
            | "lambda_literal"
            | "func_literal"
            | "anonymous_function"
            | "anonymous_function_creation_expression"
            | "anonymous_method_expression"
            | "do_block"
    ) || (k == "block" && lang == Some(LangId::Ruby))
}

/// Does `scope` (a parameter list or a declaration's binding side) introduce
/// `name`?
fn binds(scope: Node<'_>, data: &[u8], name: &[u8]) -> bool {
    let mut cur = scope.walk();
    let mut budget = 400;
    loop {
        let n = cur.node();
        if n.child_count() == 0
            && !n.kind().contains("type")
            && data.get(n.byte_range()) == Some(name)
        {
            return true;
        }
        budget -= 1;
        if budget == 0 {
            return false;
        }
        // `sizes: Set<name>` mentions a type, it does not bind `name`.
        let is_type = n != scope && n.kind().contains("type");
        if !is_type && cur.goto_first_child() {
            continue;
        }
        loop {
            if cur.node() == scope {
                return false;
            }
            if cur.goto_next_sibling() {
                break;
            }
            if !cur.goto_parent() {
                return false;
            }
        }
    }
}

/// A local declaration that binds `name` (not a function definition, whose
/// name is the thing being traced).
fn declares(stmt: Node<'_>, data: &[u8], name: &[u8]) -> bool {
    let mut stack = vec![(stmt, 0)];
    while let Some((n, depth)) = stack.pop() {
        let k = n.kind();
        // Functions define the name being traced; a type's fields and
        // members are not locals.
        if n.child_by_field_name("parameters").is_some()
            || [
                "function",
                "field",
                "struct",
                "class",
                "enum",
                "interface",
                "trait",
                "impl",
                "type",
            ]
            .iter()
            .any(|w| k.contains(w))
        {
            continue;
        }
        if k.contains("declarat")
            || k.contains("assignment")
            || k.starts_with("let")
            || k.contains("short_var")
            || k.contains("const")
        {
            for field in ["pattern", "name", "left", "declarator"] {
                if let Some(b) = n.child_by_field_name(field)
                    && b.child_by_field_name("parameters").is_none()
                    && binds(b, data, name)
                {
                    return true;
                }
            }
        }
        // `const a = …` wraps its declarators; an expression statement wraps
        // an assignment.
        if depth < 2 {
            let mut c = n.walk();
            for child in n.named_children(&mut c) {
                stack.push((child, depth + 1));
            }
        }
    }
    false
}

/// Is `name` at `node` a parameter or an earlier local of an enclosing
/// function, rather than the definition being traced?
fn bound_locally(node: Node<'_>, data: &[u8], name: &[u8]) -> bool {
    let mut child = node;
    let mut cur = node.parent();
    let mut depth = 0;
    while let Some(n) = cur {
        for field in ["parameters", "parameter"] {
            if let Some(p) = n.child_by_field_name(field)
                && p.id() != child.id()
                && binds(p, data, name)
            {
                return true;
            }
        }
        // Statements before this one in the same block.
        let mut c = n.walk();
        for (seen, sib) in n.named_children(&mut c).enumerate() {
            if sib.start_byte() >= child.start_byte() || seen > 400 {
                break;
            }
            if declares(sib, data, name) {
                return true;
            }
        }
        depth += 1;
        if depth > 48 {
            break;
        }
        child = n;
        cur = n.parent();
    }
    false
}

/// The callee of `call` as written, on one line, at most 40 bytes; a
/// method chain keeps its last link (`….map`).
fn callee_text(call: Node<'_>, data: &[u8]) -> String {
    let callee = ["function", "method", "name", "macro", "constructor", "type"]
        .iter()
        .find_map(|f| call.child_by_field_name(f))
        .or_else(|| call.named_child(0));
    let Some(callee) = callee else {
        return String::new();
    };
    // `obj.method(…)` grammars keep the receiver in a separate field.
    let start = ["object", "receiver"]
        .iter()
        .find_map(|f| call.child_by_field_name(f))
        .map_or(callee.start_byte(), |o| {
            o.start_byte().min(callee.start_byte())
        });
    let text = String::from_utf8_lossy(&data[start..callee.end_byte()]);
    let mut out = String::new();
    for word in text.split_whitespace() {
        out.push_str(word);
    }
    // `a.b(c).map`: the chain before the last call is noise.
    if let Some(i) = out.rfind(')') {
        out = format!("…{}", &out[i + 1..]);
    }
    if out.len() > 40 {
        let mut cut = 40;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push('…');
    }
    out
}

/// A non-call mention in a value position: argument, right-hand side, field
/// value or returned expression.
fn value_use(node: Node<'_>, data: &[u8], start: usize, end: usize) -> Option<ValueUse> {
    // `Set<number>`, `x as never`, `T = never`: a type that shares the name.
    let mut cur = Some(node);
    for _ in 0..4 {
        let Some(n) = cur else { break };
        let k = n.kind();
        if k.contains("type") {
            return None;
        }
        if k.contains("argument") || CALL_KINDS.contains(&k) {
            break;
        }
        cur = n.parent();
    }
    // Climb through wrappers and paths that end with the name (`&f`, `m::f`,
    // `self.f`).
    let mut v = node;
    for _ in 0..6 {
        let p = v.parent()?;
        let same = p.start_byte() == v.start_byte() && p.end_byte() == v.end_byte();
        let path = !CALL_KINDS.contains(&p.kind())
            && p.end_byte() == end
            && p.child_count() <= 3
            && last_ident(data, p.start_byte(), p.end_byte()) == Some((start, end))
            && !p.kind().contains("argument")
            && !p.kind().contains("return")
            && p.child_by_field_name("value")
                .is_none_or(|x| x.id() != v.id())
            && p.child_by_field_name("right")
                .is_none_or(|x| x.id() != v.id());
        if !(same || path) {
            break;
        }
        v = p;
    }
    let p = v.parent()?;
    let k = p.kind();
    if k.contains("argument") {
        let mut cur = Some(p);
        for _ in 0..3 {
            let n = cur?;
            if CALL_KINDS.contains(&n.kind()) {
                return Some(ValueUse::PassedTo(callee_text(n, data)));
            }
            cur = n.parent();
        }
        return None;
    }
    if matches!(k, "return_statement" | "return_expression") {
        return Some(ValueUse::Returned);
    }
    for field in ["value", "right"] {
        if p.child_by_field_name(field)
            .is_some_and(|x| x.id() == v.id())
        {
            return Some(ValueUse::Assigned);
        }
    }
    None
}

fn is_js_like(lang: Option<LangId>) -> bool {
    matches!(
        lang,
        Some(LangId::JavaScript | LangId::TypeScript | LangId::Tsx)
    )
}

fn is_require_call(n: Node<'_>, data: &[u8]) -> bool {
    n.kind() == "call_expression"
        && n.child_by_field_name("function")
            .is_some_and(|f| &data[f.start_byte()..f.end_byte()] == b"require")
}

fn require_call_in_value<'t>(mut n: Node<'t>, data: &[u8]) -> Option<Node<'t>> {
    while n.kind() == "member_expression" {
        n = n.child_by_field_name("object")?;
    }
    is_require_call(n, data).then_some(n)
}

fn is_exports_lhs(n: Node<'_>, data: &[u8]) -> bool {
    let text = &data[n.start_byte()..n.end_byte()];
    text == b"module.exports"
        || text.starts_with(b"module.exports.")
        || text.starts_with(b"exports.")
}

fn is_require_import_context(n: Node<'_>, data: &[u8], start: usize, end: usize) -> bool {
    let val = match n.kind() {
        "variable_declarator" => n.child_by_field_name("value"),
        "assignment_expression"
            if n.child_by_field_name("left")
                .is_some_and(|l| is_exports_lhs(l, data)) =>
        {
            n.child_by_field_name("right")
        }
        _ => None,
    };
    let Some(req_call) = val.and_then(|v| require_call_in_value(v, data)) else {
        return false;
    };
    end <= req_call.start_byte() || start >= req_call.end_byte()
}

/// `Some(class)` for code occurrences, `None` inside comments and strings.
/// `floor` is the definition row of the enclosing named symbol: a closure
/// starting at or before it is that symbol, not something nested in it.
fn classify(
    tree: &Tree,
    data: &[u8],
    start: usize,
    end: usize,
    lang: Option<LangId>,
    floor: Option<u32>,
) -> Option<Class> {
    let node = tree.root_node().descendant_for_byte_range(start, end)?;
    let js_like = is_js_like(lang);
    let mut import = false;
    let mut in_code = false;
    let mut in_closure = false;
    let mut cur = Some(node);
    let mut depth = 0;
    while let Some(n) = cur {
        let k = n.kind();
        if is_closure_kind(k, lang)
            && n.start_byte() < start
            && floor.is_none_or(|f| n.start_position().row as u32 > f)
        {
            in_closure = true;
        }
        if !in_code {
            if k.contains("comment") {
                return None;
            }
            if k.contains("substitution") || k.contains("interpolat") {
                in_code = true;
            } else if is_string_kind(k) {
                return None;
            }
        }
        if k.contains("import")
            || k.contains("use_declaration")
            || k == "using_directive"
            || (js_like
                && ((k == "export_statement" && n.child_by_field_name("source").is_some())
                    || is_require_import_context(n, data, start, end)))
        {
            import = true;
        }
        depth += 1;
        if depth > 48 {
            break;
        }
        cur = n.parent();
    }
    let class = |kind, value| Class {
        kind,
        in_closure,
        value,
    };
    if import {
        return Some(class(OccKind::Import, None));
    }
    let mut cur = node.parent();
    for _ in 0..4 {
        let Some(n) = cur else { break };
        if CALL_KINDS.contains(&n.kind()) {
            if callee_ident(n, data) == Some((start, end)) {
                return Some(class(OccKind::Call, None));
            }
            break;
        }
        cur = n.parent();
    }
    let value =
        value_use(node, data, start, end).filter(|_| !bound_locally(node, data, &data[start..end]));
    Some(class(OccKind::Ref, value))
}

/// Byte range of the called name: the last identifier of the callee.
fn callee_ident(call: Node<'_>, data: &[u8]) -> Option<(usize, usize)> {
    let callee = ["function", "method", "name", "macro", "constructor", "type"]
        .iter()
        .find_map(|f| call.child_by_field_name(f))
        .or_else(|| call.named_child(0))?;
    last_ident(data, callee.start_byte(), callee.end_byte())
}

fn last_ident(data: &[u8], s: usize, mut e: usize) -> Option<(usize, usize)> {
    let id = |b: u8| is_word(b) || b == b'$';
    for _ in 0..8 {
        while e > s && data[e - 1].is_ascii_whitespace() {
            e -= 1;
        }
        if e > s && matches!(data[e - 1], b'!' | b'?' | b':') {
            e -= 1;
            continue;
        }
        if e > s && data[e - 1] == b'>' {
            let mut depth = 0i32;
            let mut k = e;
            while k > s {
                k -= 1;
                match data[k] {
                    b'>' => depth += 1,
                    b'<' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if depth != 0 {
                return None;
            }
            e = k;
            if e >= s + 2 && &data[e - 2..e] == b"::" {
                e -= 2;
            }
            continue;
        }
        break;
    }
    let mut b = e;
    while b > s && id(data[b - 1]) {
        b -= 1;
    }
    (b < e).then_some((b, e))
}

/// Call syntax right after a name: `f(`, `f::<T>(`, `f<T>(`, `f!(`.
fn textual_call(line: &[u8], mut k: usize) -> bool {
    let skip_ws = |k: &mut usize| {
        while *k < line.len() && (line[*k] == b' ' || line[*k] == b'\t') {
            *k += 1;
        }
    };
    if line[k..].starts_with(b"::<") {
        k += 2;
    }
    if line.get(k) == Some(&b'<') {
        let mut depth = 0;
        let limit = (k + 120).min(line.len());
        let mut j = k;
        while j < limit {
            match line[j] {
                b'<' => depth += 1,
                b'>' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                b';' | b'{' | b'}' => return false,
                _ => {}
            }
            j += 1;
        }
        if depth != 0 || j >= limit {
            return false;
        }
        k = j + 1;
    }
    if line.get(k) == Some(&b'!') {
        k += 1;
    }
    skip_ws(&mut k);
    line.get(k) == Some(&b'(')
}

/// Receiver before a name: `None` (unqualified), `Some("")` (an expression
/// such as `f().x`), or `Some(ident)` for `ident.name` / `ident::name` /
/// `ident->name` / Lua's `ident:name`.
fn qualifier_before(line: &[u8], col: usize, lang: Option<LangId>) -> Option<String> {
    let lua = matches!(lang, Some(LangId::Lua | LangId::Luau));
    let mut k = col;
    if k >= 2 && matches!(&line[k - 2..k], b"::" | b"->" | b"?.") {
        k -= 2;
    } else if k >= 1 && (line[k - 1] == b'.' || (lua && line[k - 1] == b':')) {
        k -= 1;
    } else {
        return None;
    }
    if k > 0 && line[k - 1] == b'>' {
        let mut depth = 0;
        while k > 0 {
            k -= 1;
            match line[k] {
                b'>' => depth += 1,
                b'<' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let end = k;
    let mut b = k;
    while b > 0 && (is_word(line[b - 1]) || line[b - 1] == b'$') {
        b -= 1;
    }
    Some(
        String::from_utf8_lossy(&line[b..end])
            .trim_start_matches('$')
            .to_string(),
    )
}

struct Occ {
    name: usize,
    line0: u32,
    kind: OccKind,
    qualifier: Option<String>,
    /// The qualifier is a path segment (`m::name`), not a receiver.
    path: bool,
    in_closure: bool,
    value: Option<ValueUse>,
}

struct FileScan {
    src: Arc<Source>,
    o: Option<Arc<Outline>>,
    occs: Vec<Occ>,
    heritage: Vec<Def>,
}

/// Shared path components (a cheap "how close" measure).
fn proximity(a: &Path, b: &Path) -> usize {
    a.components()
        .zip(b.components())
        .take_while(|(x, y)| x == y)
        .count()
}

struct Scanned {
    files: Vec<FileScan>,
    stopped: bool,
    /// Matching files/lines left unexamined because of the budget.
    rest_files: usize,
    rest_lines: usize,
}

/// Line predicate applied to textual matches before parsing.
type LineFilter = dyn Fn(&[u8]) -> bool + Sync;

/// Occurrences of any of `names` (definitions, comments and strings
/// excluded). Candidate files are ordered non-test first, then by closeness
/// to `near`; only the first `max_files` are parsed and classified, so the
/// cost follows the output budget rather than the repository size.
fn scan_names(
    e: &Engine,
    names: &[String],
    near: &Path,
    max_files: usize,
    keep_line: Option<&LineFilter>,
    target_is_test: bool,
    collect_heritage: bool,
) -> Scanned {
    let Some(matcher) = word_matcher(names) else {
        return Scanned {
            files: Vec::new(),
            stopped: false,
            rest_files: 0,
            rest_lines: 0,
        };
    };
    let root = e.ws.lookup_root(near);
    // The definition lookup for these names has usually walked the tree
    // already; its complete list of files stands in for a second walk.
    let known = e
        .limits
        .mentions(&root, &crate::search::word_pattern(names))
        .filter(|m| m.complete && !m.code_only);
    let key = |p: &Path| {
        let disp = e.ws.display(p);
        (
            !target_is_test && is_test_path(&disp),
            std::cmp::Reverse(proximity(p, near)),
        )
    };
    let sc = match known {
        Some(m) => {
            // Nearest first, so a scan that reaches its line limit has kept
            // the files the answer would have shown anyway.
            let mut files: Vec<&PathBuf> = m.files.iter().collect();
            files.sort_by_cached_key(|p| (key(p), p.as_path()));
            let files: Vec<PathBuf> = files.into_iter().cloned().collect();
            crate::search::scan_files(e, &files, &matcher, 0, MAX_SITES)
        }
        None => crate::search::scan(e, &[root], &[], &matcher, 0, MAX_SITES),
    };
    let mut hits = sc.files;
    if let Some(keep) = keep_line {
        hits.retain(|f| f.hits.iter().any(|h| h.is_match && keep(&h.text)));
    }
    hits.sort_by(|a, b| {
        key(&a.path)
            .cmp(&key(&b.path))
            .then_with(|| a.path.cmp(&b.path))
    });
    let n = hits.len().min(max_files.max(1));
    let files: Vec<FileScan> = hits[..n]
        .par_iter()
        .filter_map(|f| classify_file(e, f, names, collect_heritage))
        .collect();
    Scanned {
        files,
        stopped: sc.stopped,
        rest_files: hits.len() - n,
        rest_lines: hits[n..].iter().map(|f| f.matches).sum(),
    }
}

fn classify_file(
    e: &Engine,
    f: &crate::search::FileHits,
    names: &[String],
    collect_heritage: bool,
) -> Option<FileScan> {
    if e.limits.expired() {
        return None;
    }
    let src = e.load_text(&f.path).ok()?;
    if src.binary {
        return None;
    }
    let (o, tree) = match e.outline_with_tree(&src) {
        Some((o, tree)) => (Some(o), tree),
        None => (None, None),
    };
    let mut occs = Vec::new();
    let mut heritage = Vec::new();
    let mut seen_heritage: HashSet<u32> = HashSet::new();
    for h in f.hits.iter().filter(|h| h.is_match) {
        let line0 = h.line.saturating_sub(1);
        let text = src.line(line0 as usize);
        let base = src.offset_of_line(line0 as usize);
        for (ni, n) in names.iter().enumerate() {
            for col in word_positions(text, n.as_bytes()) {
                if let Some(o) = &o
                    && o.symbols.iter().any(|s| s.def == line0 && s.name == *n)
                {
                    continue;
                }
                let (start, end) = (base + col, base + col + n.len());
                let floor = o
                    .as_deref()
                    .and_then(|o| enclosing_callable(o, line0).map(|i| o.symbols[i].def));
                let class = match &tree {
                    Some(t) => match classify(t, &src.data, start, end, src.lang, floor) {
                        Some(c) if c.kind == OccKind::Ref && textual_call(text, col + n.len()) => {
                            Class {
                                kind: OccKind::Call,
                                value: None,
                                ..c
                            }
                        }
                        Some(c) => c,
                        None => continue,
                    },
                    None => Class {
                        kind: if textual_call(text, col + n.len()) {
                            OccKind::Call
                        } else {
                            OccKind::Ref
                        },
                        in_closure: false,
                        value: None,
                    },
                };
                if collect_heritage
                    && class.kind != OccKind::Import
                    && let Some(t) = &tree
                    && let Some(owner) = heritage_owner(t, start, end)
                {
                    let row = owner.start_position().row as u32;
                    if seen_heritage.insert(row) {
                        let listed = o.as_ref().and_then(|o| {
                            o.symbols
                                .iter()
                                .position(|sy| sy.kind.is_type_like() && sy.def == row)
                                .map(|i| (o.clone(), i))
                        });
                        let def = match listed {
                            Some((o, i)) => Def {
                                src: src.clone(),
                                o,
                                i,
                            },
                            None => synth_type(&src, owner),
                        };
                        heritage.push(def);
                    }
                }
                occs.push(Occ {
                    name: ni,
                    line0,
                    kind: class.kind,
                    qualifier: qualifier_before(text, col, src.lang),
                    path: col >= 2 && &text[col - 2..col] == b"::",
                    in_closure: class.in_closure,
                    value: class.value,
                });
            }
        }
    }
    (!occs.is_empty()).then_some(FileScan {
        src,
        o,
        occs,
        heritage,
    })
}

// ---------------------------------------------------------------------------
// Attribution of a site to one of several same-named definitions

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Attr {
    Target,
    Other,
    Unknown,
}

/// Lua's standard libraries: `table.insert(...)` is not a workspace `insert`.
const LUA_LIBRARIES: &[&str] = &[
    "table",
    "string",
    "math",
    "os",
    "io",
    "coroutine",
    "debug",
    "utf8",
    "bit32",
];

/// Luau libraries and Roblox globals, in Luau files only.
const LUAU_GLOBALS: &[&str] = &[
    "buffer",
    "task",
    "vector",
    "game",
    "workspace",
    "Instance",
    "Vector3",
    "Vector2",
    "CFrame",
    "Color3",
    "UDim",
    "UDim2",
    "TweenInfo",
    "Enum",
    "BrickColor",
    "NumberRange",
    "NumberSequence",
    "NumberSequenceKeypoint",
    "ColorSequence",
    "ColorSequenceKeypoint",
    "Ray",
    "Rect",
    "Region3",
    "Random",
    "DateTime",
    "Font",
    "RaycastParams",
    "OverlapParams",
    "PhysicalProperties",
    "SharedTable",
];

/// A call through a Lua global library such as `table.insert(...)` or
/// `task.spawn(...)` (Luau's and Roblox's globals in files parsed as Luau),
/// unless the file declares a local of that name, as in
/// `local vector = require("vector")`. Workspace modules of the same name
/// are matched by owner before this applies.
fn lua_global(src: &Source, o: Option<&Outline>, qualifier: &str) -> bool {
    let luau = src.lang == Some(LangId::Luau) || o.is_some_and(|o| o.luau);
    let known = matches!(src.lang, Some(LangId::Lua | LangId::Luau))
        && (LUA_LIBRARIES.contains(&qualifier) || (luau && LUAU_GLOBALS.contains(&qualifier)));
    known && !binds_locally(&src.data, qualifier)
}

/// `local name`, `local a, name` or `local function name` in a Lua file (not
/// a type annotation such as `local p: name`).
fn binds_locally(data: &[u8], name: &str) -> bool {
    let n = name.as_bytes();
    memchr::memmem::find_iter(data, n).any(|i| {
        let after = data.get(i + n.len()).copied().unwrap_or(b' ');
        if is_word(after) || (i > 0 && is_word(data[i - 1])) {
            return false;
        }
        let line_start = data[..i]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1);
        let Some(rest) = data[line_start..i]
            .trim_ascii_start()
            .strip_prefix(b"local")
        else {
            return false;
        };
        if !rest.first().is_some_and(u8::is_ascii_whitespace) {
            return false;
        }
        let names = rest.trim_ascii();
        names.is_empty()
            || names == b"function"
            || (names.ends_with(b",")
                && names
                    .iter()
                    .all(|&b| is_word(b) || b == b',' || b.is_ascii_whitespace()))
    })
}

fn implicit_self(lang: Option<LangId>) -> bool {
    matches!(
        lang,
        Some(
            LangId::Java
                | LangId::Cpp
                | LangId::CSharp
                | LangId::Swift
                | LangId::Kotlin
                | LangId::Scala
                | LangId::Ruby
                | LangId::ObjC
        )
    )
}

fn attribute_raw(occ: &Occ, f: &FileScan, t: &Info, others: &[Info]) -> Attr {
    let go = t.lang == Some(LangId::Go) && f.src.lang == Some(LangId::Go);
    let lua = matches!(f.src.lang, Some(LangId::Lua | LangId::Luau));
    // Lua modules are mostly all `M` (or `module`): in a file that defines
    // its own `M.f`, `M.f()` calls that one.
    let own = |owner: &str| -> Attr {
        if lua
            && f.src.path != t.path
            && others
                .iter()
                .any(|o| o.path == f.src.path && o.owner.as_deref() == Some(owner))
        {
            Attr::Other
        } else {
            Attr::Target
        }
    };
    let here = f.o.as_deref().and_then(|o| type_at(o, occ.line0));
    let owner_is = |ow: &Option<String>| -> Attr {
        match ow {
            Some(w) if t.owner.as_deref() == Some(w.as_str()) => own(w),
            Some(w)
                if others
                    .iter()
                    .any(|o| o.owner.as_deref() == Some(w.as_str())) =>
            {
                Attr::Other
            }
            _ => Attr::Unknown,
        }
    };
    let file_dir = f.src.path.parent().unwrap_or(Path::new(""));
    match occ.qualifier.as_deref() {
        Some("self" | "this" | "Self" | "cls" | "static" | "$this") => owner_is(&here),
        Some("super") => Attr::Unknown,
        Some(q) if !q.is_empty() => {
            if t.owner.as_deref() == Some(q) {
                own(q)
            } else if go && t.package.as_deref() == Some(q) {
                Attr::Target
            } else if others
                .iter()
                .any(|o| o.owner.as_deref() == Some(q) || (go && o.package.as_deref() == Some(q)))
            {
                Attr::Other
            } else if go && !t.is_method() {
                // `x.F()` is a method call or another package's F.
                Attr::Other
            } else if lua && lua_global(&f.src, f.o.as_deref(), q) {
                Attr::Other
            } else {
                Attr::Unknown
            }
        }
        Some(_) => {
            if !t.is_method() && (go || t.lang == Some(LangId::Rust)) {
                Attr::Other
            } else {
                Attr::Unknown
            }
        }
        None => {
            if go {
                if !t.is_method() && file_dir == t.dir {
                    Attr::Target
                } else {
                    Attr::Other
                }
            } else if t.is_method() {
                if implicit_self(t.lang) {
                    owner_is(&here)
                } else if matches!(
                    t.lang,
                    Some(
                        LangId::Python
                            | LangId::Rust
                            | LangId::JavaScript
                            | LangId::TypeScript
                            | LangId::Tsx
                            | LangId::Php
                            | LangId::Lua
                            | LangId::Luau
                    )
                ) && !matches!(t.kind, Kind::Class | Kind::Struct | Kind::Enum)
                {
                    // Methods need an explicit receiver in these languages.
                    Attr::Other
                } else {
                    Attr::Unknown
                }
            } else if f.src.path == t.path {
                if t.owner != here
                    && others
                        .iter()
                        .any(|o| o.path == f.src.path && !o.is_method() && o.owner == here)
                {
                    Attr::Other
                } else {
                    Attr::Target
                }
            } else if others
                .iter()
                .any(|o| o.path == f.src.path && !o.is_method())
            {
                Attr::Other
            } else {
                Attr::Unknown
            }
        }
    }
}

/// Is a non-call mention of `t`'s name here a reference to the callable
/// itself? `x.name` is a field far more often than a method value, so a
/// member access counts only when its receiver is known to be the target's
/// owner, and only where methods and fields share a namespace.
fn names_callable(occ: &Occ, raw: Attr, f: &FileScan, t: &Info) -> bool {
    use LangId::*;
    let Some(lang) = f.src.lang else {
        return false;
    };
    // A bare name is a call (Ruby, Scala, Bash) or a constant (PHP) there.
    if !is_callable(t.kind) || t.accessor || matches!(lang, Ruby | Scala | Bash | Php) {
        return false;
    }
    match occ.qualifier {
        // `m::f`, `Type::method`, `this::method`: a path, never a field.
        Some(_) if occ.path => true,
        Some(_) => {
            raw == Attr::Target
                && matches!(
                    lang,
                    Python | JavaScript | TypeScript | Tsx | Go | CSharp | Swift | Lua | Luau
                )
        }
        // Java and Kotlin need `::` to name a function.
        None if matches!(lang, Java | Kotlin) => false,
        // A bare method name is a value only where `this` is implicit and
        // the enclosing type is the owner.
        None => !t.is_method() || raw == Attr::Target,
    }
}

// ---------------------------------------------------------------------------
// Callers and references

struct Site {
    line0: u32,
    kind: OccKind,
    attr: Attr,
    /// Inside a closure nested in the enclosing symbol (`λ`).
    in_closure: bool,
    /// The target's name used as a value, not called (`→ …`).
    value: Option<ValueUse>,
}

/// Sites inside one enclosing symbol (or at a file's top level).
struct Group {
    src: Arc<Source>,
    o: Option<Arc<Outline>>,
    sym: Option<usize>,
    sites: Vec<Site>,
    children: Vec<Group>,
}

impl Group {
    fn key(&self) -> (PathBuf, Option<u32>) {
        (
            self.src.path.clone(),
            self.sym
                .and_then(|i| self.o.as_ref().map(|o| o.symbols[i].start)),
        )
    }
    fn def(&self) -> Option<Def> {
        let (o, i) = (self.o.clone()?, self.sym?);
        is_callable(o.symbols[i].kind).then(|| Def {
            src: self.src.clone(),
            o,
            i,
        })
    }
    fn uncertain(&self) -> bool {
        self.sites.iter().all(|s| s.attr == Attr::Unknown)
    }
}

struct SiteStats {
    excluded: usize,
    stopped: bool,
    rest_files: usize,
    rest_lines: usize,
}

/// Group sites of each target (callers or all references) by enclosing
/// symbol. `targets[k]` gets `result[k]`.
fn sites_for(
    e: &Engine,
    targets: &[(Info, Vec<Info>)],
    refs: bool,
    near: &Path,
    max_files: usize,
    target_is_test: bool,
    stats: &mut SiteStats,
) -> Vec<Vec<Group>> {
    let names: Vec<String> = {
        let mut v: Vec<String> = targets.iter().map(|t| t.0.name.clone()).collect();
        v.sort();
        v.dedup();
        v
    };
    let sc = scan_names(e, &names, near, max_files, None, target_is_test, false);
    stats.stopped |= sc.stopped;
    stats.rest_files += sc.rest_files;
    stats.rest_lines += sc.rest_lines;
    let files = sc.files;
    let mut out: Vec<Vec<Group>> = (0..targets.len()).map(|_| Vec::new()).collect();
    for f in &files {
        for (k, (t, others)) in targets.iter().enumerate() {
            let mut by_sym: Vec<Group> = Vec::new();
            let code = f
                .src
                .lang
                .is_some_and(|l| !l.is_structured_data() && l.grammar().is_some());
            for occ in f.occs.iter().filter(|o| names[o.name] == t.name) {
                // A callable's name passed, stored or returned: it can run
                // later.
                let raw = attribute_raw(occ, f, t, others);
                let value = occ.value.clone().filter(|_| names_callable(occ, raw, f, t));
                if !refs && !(code && (occ.kind == OccKind::Call || value.is_some())) {
                    continue;
                }
                // Nothing else has the name: an unknown receiver is the target's.
                let attr = if others.is_empty() && raw == Attr::Unknown {
                    Attr::Target
                } else {
                    raw
                };
                if attr == Attr::Other {
                    stats.excluded += 1;
                    continue;
                }
                let sym = if occ.kind == OccKind::Import {
                    None
                } else {
                    f.o.as_deref()
                        .and_then(|o| enclosing_callable(o, occ.line0))
                };
                // A symbol's own body is not a caller of itself unless it recurses.
                let site = Site {
                    line0: occ.line0,
                    kind: occ.kind,
                    attr,
                    in_closure: occ.in_closure,
                    value,
                };
                match by_sym.iter_mut().find(|g| g.sym == sym) {
                    Some(g) => {
                        if g.sites.last().is_none_or(|s| s.line0 != occ.line0) {
                            g.sites.push(site);
                        }
                    }
                    None => by_sym.push(Group {
                        src: f.src.clone(),
                        o: f.o.clone(),
                        sym,
                        sites: vec![site],
                        children: Vec::new(),
                    }),
                }
            }
            if !refs {
                // Calls first, then value uses (stable: by line within each).
                for g in &mut by_sym {
                    g.sites.sort_by_key(|s| s.kind != OccKind::Call);
                }
            }
            out[k].extend(by_sym);
        }
    }
    for groups in &mut out {
        groups.sort_by(|a, b| {
            let k = |g: &Group| {
                (
                    !target_is_test && group_is_test(e, g),
                    std::cmp::Reverse(proximity(&g.src.path, near)),
                    g.src.path.clone(),
                    g.uncertain(),
                    g.key().1,
                )
            };
            k(a).cmp(&k(b))
        });
    }
    out
}

fn with_others(d: &Def, all: &HashMap<String, Vec<Def>>) -> (Info, Vec<Info>) {
    let me = d.key();
    let others = all
        .get(&d.sym().name)
        .map(|v| v.iter().filter(|x| x.key() != me).map(Def::info).collect())
        .unwrap_or_default();
    (d.info(), others)
}

/// Expand callers breadth-first to `depth` levels.
fn caller_tree(
    e: &Engine,
    root: &Def,
    root_others: Vec<Info>,
    depth: usize,
    refs: bool,
    max_files: usize,
    stats: &mut SiteStats,
) -> Vec<Group> {
    let near = root.src.path.clone();
    let target_is_test = is_test_site(&e.ws.display(&root.src.path), Some(&root.o), Some(root.i));
    let mut top = sites_for(
        e,
        &[(root.info(), root_others)],
        refs,
        &near,
        max_files,
        target_is_test,
        stats,
    )
    .pop()
    .unwrap_or_default();
    let mut visited: HashSet<(PathBuf, u32)> = HashSet::new();
    visited.insert(root.key());
    // Level by level: paths into the tree of groups to expand next.
    let mut frontier: Vec<Vec<usize>> = (0..top.len()).map(|i| vec![i]).collect();
    for _level in 1..depth.max(1) {
        let mut defs: Vec<(Vec<usize>, Def)> = Vec::new();
        for path in &frontier {
            let g = group_at(&top, path);
            if let Some(d) = g.def()
                && visited.insert(d.key())
            {
                defs.push((path.clone(), d));
            }
            if defs.len() >= MAX_EXPAND {
                break;
            }
        }
        if defs.is_empty() {
            break;
        }
        let names: Vec<String> = defs.iter().map(|(_, d)| d.sym().name.clone()).collect();
        let all = defs_named(e, &near, &names);
        let targets: Vec<(Info, Vec<Info>)> =
            defs.iter().map(|(_, d)| with_others(d, &all)).collect();
        let results = sites_for(e, &targets, false, &near, max_files, target_is_test, stats);
        let mut next = Vec::new();
        for ((path, d), mut kids) in defs.into_iter().zip(results) {
            // Recursion shows up as the symbol calling itself; drop it.
            kids.retain(|g| g.def().is_none_or(|k| k.key() != d.key()));
            let g = group_at_mut(&mut top, &path);
            for (j, _) in kids.iter().enumerate() {
                let mut p = path.clone();
                p.push(j);
                next.push(p);
            }
            g.children = kids;
        }
        frontier = next;
    }
    top
}

fn group_at<'a>(groups: &'a [Group], path: &[usize]) -> &'a Group {
    let mut g = &groups[path[0]];
    for &i in &path[1..] {
        g = &g.children[i];
    }
    g
}

fn group_at_mut<'a>(groups: &'a mut [Group], path: &[usize]) -> &'a mut Group {
    let mut g = &mut groups[path[0]];
    for &i in &path[1..] {
        g = &mut g.children[i];
    }
    g
}

// ---------------------------------------------------------------------------
// Callees

struct Callee {
    line0: u32,
    name: String,
    qualifier: Option<String>,
    count: usize,
}

/// Calls made inside a definition's body, in order of first appearance.
fn calls_in(d: &Def) -> Vec<Callee> {
    let src = &d.src;
    let Some(lang) = src.lang else {
        return Vec::new();
    };
    let Some(tree) = crate::outline::parse_tree(lang, &src.data) else {
        return Vec::new();
    };
    let s = d.sym();
    let (a, b) = (
        src.offset_of_line(s.def as usize),
        src.offset_of_line(s.end as usize + 1),
    );
    let mut out: Vec<Callee> = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        if n.end_byte() <= a || n.start_byte() >= b {
            continue;
        }
        if CALL_KINDS.contains(&n.kind())
            && n.start_byte() >= a
            && let Some((cs, ce)) = callee_ident(n, &src.data)
        {
            let name = String::from_utf8_lossy(&src.data[cs..ce]).into_owned();
            let line0 = n.start_position().row as u32;
            let line_start = src.offset_of_line(line0 as usize);
            let q = if cs >= line_start {
                qualifier_before(src.line(line0 as usize), cs - line_start, Some(lang))
            } else {
                None
            };
            let is_def_name = line0 == s.def && name == s.name;
            if !name.is_empty() && !is_def_name {
                match out.iter_mut().find(|c| c.name == name && c.qualifier == q) {
                    Some(c) => c.count += 1,
                    None => out.push(Callee {
                        line0,
                        name,
                        qualifier: q,
                        count: 1,
                    }),
                }
            }
        }
        let mut cursor = n.walk();
        let kids: Vec<Node<'_>> = n.children(&mut cursor).collect();
        stack.extend(kids.into_iter().rev());
    }
    out.sort_by_key(|c| c.line0);
    out
}

/// Pick the definitions a call most likely refers to.
fn resolve_callee<'a>(c: &Callee, caller: &Def, cands: &'a [Def]) -> Vec<&'a Def> {
    let callable: Vec<&Def> = cands
        .iter()
        .filter(|d| {
            let k = d.sym().kind;
            is_callable(k) || k.is_type_like() || k == Kind::Property || k == Kind::Const
        })
        .collect();
    if let Some(q) = c.qualifier.as_deref()
        && lua_global(&caller.src, Some(&caller.o), q)
    {
        return callable
            .into_iter()
            .filter(|d| d.info().owner.as_deref() == Some(q))
            .collect();
    }
    if callable.len() <= 1 {
        return callable;
    }
    let me = caller.info();
    let score = |d: &Def| -> i32 {
        let info = d.info();
        let mut s = 0;
        match c.qualifier.as_deref() {
            Some("self" | "this" | "Self" | "cls" | "$this") => {
                if info.owner.is_some() && info.owner == me.owner {
                    s += 8;
                }
            }
            Some(q) if !q.is_empty() => {
                if info.owner.as_deref() == Some(q) || info.package.as_deref() == Some(q) {
                    s += 8;
                }
            }
            Some(_) => {}
            None => {
                if !info.is_method() {
                    s += 2;
                }
                if (implicit_self(me.lang) || info.owner_is_module)
                    && info.owner.is_some()
                    && info.owner == me.owner
                {
                    s += 6;
                }
            }
        }
        if info.path == me.path {
            s += 3;
        } else if info.dir == me.dir {
            s += 2;
        }
        if info.lang == me.lang {
            s += 1;
        }
        if d.sym().collapse.is_some() || d.sym().end > d.sym().def {
            s += 1;
        }
        s
    };
    let best = callable.iter().map(|d| score(d)).max().unwrap_or(0);
    callable.into_iter().filter(|d| score(d) == best).collect()
}

struct CalleeNode {
    callee: Callee,
    defs: Vec<Def>,
    children: Vec<CalleeNode>,
}

fn callee_tree(e: &Engine, root: &Def, depth: usize) -> (Vec<CalleeNode>, Vec<String>) {
    let mut visited: HashSet<(PathBuf, u32)> = HashSet::new();
    visited.insert(root.key());
    let mut external: Vec<String> = Vec::new();
    let mut level: Vec<(Vec<usize>, Def)> = vec![(Vec::new(), root.clone())];
    let mut top: Vec<CalleeNode> = Vec::new();
    for lvl in 0..depth.max(1) {
        let calls: Vec<(Vec<usize>, Def, Vec<Callee>)> = level
            .iter()
            .map(|(p, d)| (p.clone(), d.clone(), calls_in(d)))
            .collect();
        let mut names: Vec<String> = calls
            .iter()
            .flat_map(|(_, _, cs)| cs.iter().map(|c| c.name.clone()))
            .collect();
        names.sort();
        names.dedup();
        let all = defs_named(e, &root.src.path, &names);
        let mut next = Vec::new();
        for (path, caller, cs) in calls {
            let mut nodes = Vec::new();
            for c in cs {
                let defs: Vec<Def> = all
                    .get(&c.name)
                    .map(|v| {
                        resolve_callee(&c, &caller, v)
                            .into_iter()
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if defs.is_empty() && lvl == 0 {
                    let q = match c.qualifier.as_deref() {
                        Some(q) if !q.is_empty() => format!("{q}.{}", c.name),
                        _ => c.name.clone(),
                    };
                    if !external.contains(&q) {
                        external.push(q);
                    }
                    continue;
                }
                if defs.is_empty() {
                    continue;
                }
                nodes.push(CalleeNode {
                    callee: c,
                    defs,
                    children: Vec::new(),
                });
            }
            for (j, n) in nodes.iter().enumerate() {
                if n.defs.len() == 1
                    && is_callable(n.defs[0].sym().kind)
                    && visited.insert(n.defs[0].key())
                    && next.len() < MAX_EXPAND
                {
                    let mut p = path.clone();
                    p.push(j);
                    next.push((p, n.defs[0].clone()));
                }
            }
            if path.is_empty() {
                top = nodes;
            } else {
                let mut cur = &mut top[path[0]];
                for &i in &path[1..] {
                    cur = &mut cur.children[i];
                }
                cur.children = nodes;
            }
        }
        level = next;
        if level.is_empty() {
            break;
        }
    }
    (top, external)
}

// ---------------------------------------------------------------------------
// Implementations

struct ImplHit {
    ty: Def,
    /// The implementing method when a method was traced.
    method: Option<Def>,
    children: Vec<ImplHit>,
}

/// Type declarations whose heritage clause can name a base type.
const TYPE_DECLS: &[&str] = &[
    "class_definition",
    "class_declaration",
    "class_specifier",
    "struct_specifier",
    "struct_declaration",
    "interface_declaration",
    "protocol_declaration",
    "extension_declaration",
    "impl_item",
    "trait_item",
    "object_declaration",
    "object_definition",
    "trait_definition",
    "enum_declaration",
    "enum_definition",
    "record_declaration",
    "abstract_class_declaration",
    "class_interface",
    "class",
];

fn body_start(n: Node<'_>) -> usize {
    if let Some(b) = n.child_by_field_name("body") {
        return b.start_byte();
    }
    let mut cursor = n.walk();
    for c in n.children(&mut cursor) {
        let k = c.kind();
        if k.contains("body") || k.contains("declaration_list") || k == "block" {
            return c.start_byte();
        }
    }
    n.end_byte()
}

/// The type declaration whose heritage clause (`class X(Base)`, `extends`,
/// `implements`, `: Base`, `impl Base for X`) contains the byte range.
fn heritage_owner(tree: &Tree, s: usize, e: usize) -> Option<Node<'_>> {
    let node = tree.root_node().descendant_for_byte_range(s, e)?;
    let mut cur = node.parent();
    for _ in 0..6 {
        let n = cur?;
        if TYPE_DECLS.contains(&n.kind()) {
            if n.kind() == "impl_item" {
                let tr = n.child_by_field_name("trait")?;
                return (tr.start_byte() <= s && e <= tr.end_byte()).then_some(n);
            }
            let name_end = n
                .child_by_field_name("name")
                .map(|x| x.end_byte())
                .unwrap_or(n.start_byte());
            return (s >= name_end && e <= body_start(n)).then_some(n);
        }
        cur = n.parent();
    }
    None
}

fn node_text(src: &Source, n: Node<'_>) -> String {
    String::from_utf8_lossy(&src.data[n.start_byte()..n.end_byte()]).into_owned()
}

fn first_line_label(src: &Source, n: Node<'_>) -> String {
    let row = n.start_position().row;
    let line = String::from_utf8_lossy(src.line(row)).trim().to_string();
    let line = line.trim_end_matches('{').trim_end().to_string();
    crate::outline::clip(&line, 160)
}

/// A symbol for a type the outline does not list (e.g. a class defined
/// inside a test function), with its direct methods.
fn synth_type(src: &Arc<Source>, t: Node<'_>) -> Def {
    let name_node = if t.kind() == "impl_item" {
        t.child_by_field_name("type")
    } else {
        t.child_by_field_name("name")
    };
    let name = name_node
        .map(|n| type_base_name(&node_text(src, n)))
        .unwrap_or_else(|| "?".into());
    let start = t.start_position().row as u32;
    let mut symbols = vec![Symbol {
        kind: if t.kind() == "impl_item" {
            Kind::Impl
        } else {
            Kind::Class
        },
        name,
        scope: None,
        label: first_line_label(src, t),
        start,
        def: start,
        end: crate::outline::end_row(t) as u32,
        collapse: None,
        parent: None,
        depth: 0,
        visibility: crate::outline::Visibility::Unknown,
        is_test: false,
        attrs: Vec::new(),
        container_sig: None,
        value_shape: None,
    }];
    let body = t.child_by_field_name("body").or_else(|| {
        let mut cursor = t.walk();
        t.children(&mut cursor)
            .find(|c| c.kind().contains("body") || c.kind().contains("declaration_list"))
    });
    if let Some(body) = body {
        let mut cursor = body.walk();
        for c in body.named_children(&mut cursor) {
            let f = if c.kind() == "decorated_definition" {
                c.child_by_field_name("definition").unwrap_or(c)
            } else {
                c
            };
            let k = f.kind();
            if !(k.contains("function") || k.contains("method")) {
                continue;
            }
            let Some(nm) = f.child_by_field_name("name") else {
                continue;
            };
            let row = f.start_position().row as u32;
            symbols.push(Symbol {
                kind: Kind::Method,
                name: node_text(src, nm),
                scope: None,
                label: first_line_label(src, f),
                start: c.start_position().row as u32,
                def: row,
                end: crate::outline::end_row(f) as u32,
                collapse: None,
                parent: Some(0),
                depth: 1,
                visibility: crate::outline::Visibility::Unknown,
                is_test: false,
                attrs: Vec::new(),
                container_sig: None,
                value_shape: None,
            });
        }
    }
    Def {
        src: src.clone(),
        o: Arc::new(Outline {
            symbols,
            ..Default::default()
        }),
        i: 0,
    }
}

const HERITAGE_WORDS: &[&[u8]] = &[
    b"class",
    b"interface",
    b"struct",
    b"impl",
    b"extends",
    b"implements",
    b"extension",
    b"protocol",
    b"object",
    b"trait",
    b"enum",
    b"record",
    b"actor",
];

fn impl_candidates(
    e: &Engine,
    base: &str,
    exclude: &(PathBuf, u32),
    max_files: usize,
    target_is_test: bool,
    rest: &mut usize,
) -> Vec<Def> {
    let names = vec![base.to_string()];
    let keep = |line: &[u8]| {
        HERITAGE_WORDS
            .iter()
            .any(|w| !word_positions(line, w).is_empty())
    };
    let sc = scan_names(
        e,
        &names,
        &exclude.0,
        max_files,
        Some(&keep),
        target_is_test,
        true,
    );
    *rest += sc.rest_files;
    let mut out = Vec::new();
    let mut seen: HashSet<(PathBuf, u32)> = HashSet::new();
    for f in sc.files {
        for def in f.heritage {
            let key = def.key();
            if key != *exclude && seen.insert(key) {
                out.push(def);
            }
        }
    }
    out
}

/// Go interfaces are satisfied structurally: find types whose method set
/// covers the interface's methods.
fn go_implementers(e: &Engine, iface: &Def) -> Vec<Def> {
    let o = &iface.o;
    let methods: Vec<String> = o
        .symbols
        .iter()
        .filter(|s| s.parent == Some(iface.i as u32) && s.kind == Kind::Method)
        .map(|s| s.name.clone())
        .collect();
    if methods.is_empty() {
        return Vec::new();
    }
    let defs = defs_named(e, &iface.src.path, &methods);
    // receiver type (dir, name) → method names it defines
    let mut sets: HashMap<(PathBuf, String), HashSet<String>> = HashMap::new();
    for (name, ds) in &defs {
        for d in ds {
            if d.src.lang != Some(LangId::Go) {
                continue;
            }
            if let Some(recv) = &d.sym().scope {
                let dir = d
                    .src
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                sets.entry((dir, type_base_name(recv)))
                    .or_default()
                    .insert(name.clone());
            }
        }
    }
    let mut types: Vec<(PathBuf, String)> = sets
        .into_iter()
        .filter(|(_, have)| methods.iter().all(|m| have.contains(m)))
        .map(|(k, _)| k)
        .collect();
    types.sort();
    let type_names: Vec<String> = types.iter().map(|(_, n)| n.clone()).collect();
    let tdefs = defs_named(e, &iface.src.path, &type_names);
    let mut out = Vec::new();
    for (dir, name) in types {
        if let Some(d) = tdefs.get(&name).and_then(|v| {
            v.iter().find(|d| {
                d.sym().kind.is_type_like()
                    && d.src
                        .path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_default()
                        == dir
            })
        }) {
            out.push(d.clone());
        }
    }
    out
}

fn method_in(e: &Engine, ty: &Def, name: &str) -> Option<Def> {
    let o = &ty.o;
    if let Some(i) = o
        .symbols
        .iter()
        .position(|s| s.parent == Some(ty.i as u32) && s.name == name)
    {
        return Some(Def {
            src: ty.src.clone(),
            o: o.clone(),
            i,
        });
    }
    // Go methods live outside the type; match on receiver within the package.
    if ty.src.lang == Some(LangId::Go) {
        let tname = type_base_name(&ty.sym().name);
        let dir = ty.src.path.parent()?.to_path_buf();
        let defs = defs_named(e, &ty.src.path, &[name.to_string()]);
        return defs
            .get(name)?
            .iter()
            .find(|d| {
                d.src.path.parent() == Some(dir.as_path())
                    && d.sym().scope.as_deref().map(type_base_name).as_deref()
                        == Some(tname.as_str())
            })
            .cloned();
    }
    None
}

fn impl_tree(
    e: &Engine,
    target: &Def,
    depth: usize,
    max_files: usize,
    rest: &mut usize,
) -> (Def, Vec<ImplHit>) {
    // Tracing `Iface.method` means implementations of Iface, then the method.
    let (base, method) = if is_callable(target.sym().kind) {
        match target.sym().parent {
            Some(p) => (
                Def {
                    src: target.src.clone(),
                    o: target.o.clone(),
                    i: p as usize,
                },
                Some(target.sym().name.clone()),
            ),
            None => (target.clone(), None),
        }
    } else {
        (target.clone(), None)
    };
    let mut visited: HashSet<(PathBuf, u32)> = HashSet::new();
    visited.insert(base.key());
    let target_is_test = is_test_site(&e.ws.display(&base.src.path), Some(&base.o), Some(base.i));
    let find = |d: &Def, visited: &mut HashSet<(PathBuf, u32)>, rest: &mut usize| -> Vec<ImplHit> {
        let name = type_base_name(&d.sym().name);
        let mut tys = impl_candidates(e, &name, &d.key(), max_files, target_is_test, rest);
        if d.src.lang == Some(LangId::Go) && d.sym().kind == Kind::Interface {
            tys.extend(go_implementers(e, d));
        }
        let mut hits = Vec::new();
        for ty in tys {
            if !visited.insert(ty.key()) {
                continue;
            }
            let m = method.as_deref().and_then(|m| method_in(e, &ty, m));
            hits.push(ImplHit {
                ty,
                method: m,
                children: Vec::new(),
            });
        }
        let near = d.src.path.clone();
        hits.sort_by(|a, b| {
            let k = |h: &ImplHit| {
                let disp = e.ws.display(&h.ty.src.path);
                (
                    !target_is_test && is_test_site(&disp, Some(&h.ty.o), Some(h.ty.i)),
                    std::cmp::Reverse(proximity(&h.ty.src.path, &near)),
                    h.ty.key(),
                )
            };
            k(a).cmp(&k(b))
        });
        hits
    };
    let mut top = find(&base, &mut visited, rest);
    if depth > 1 {
        for h in top.iter_mut().take(MAX_EXPAND) {
            h.children = find(&h.ty, &mut visited, rest);
            if depth > 2 {
                for c in h.children.iter_mut() {
                    c.children = find(&c.ty, &mut visited, rest);
                }
            }
        }
    }
    (base, top)
}

// ---------------------------------------------------------------------------
// Rendering

struct Out<'a> {
    e: &'a Engine,
    text: String,
    max: usize,
    omitted: usize,
    omitted_tests: usize,
    omitted_files: Vec<String>,
}

impl Out<'_> {
    fn full(&self) -> bool {
        self.text.len() >= self.max
    }

    fn omit(&mut self, path: &Path, is_test: bool) {
        self.omitted += 1;
        let disp = self.e.ws.display(path);
        if is_test {
            self.omitted_tests += 1;
        }
        if !self.omitted_files.contains(&disp) {
            self.omitted_files.push(disp);
        }
    }

    fn push_block(&mut self, block: &str, path: &Path, is_test: bool) -> bool {
        if self.text.len() + block.len() > self.max && !self.text.is_empty() {
            self.omit(path, is_test);
            return false;
        }
        self.text.push_str(block);
        true
    }
}

fn sym_header(o: &Outline, i: usize) -> String {
    let s = &o.symbols[i];
    let mut t = format!("[{}-{}] {}", s.start + 1, s.end + 1, s.label);
    if let Some(p) = s.parent {
        t.push_str(&format!(" (in {})", o.qualified_name(p as usize)));
    }
    t
}

fn site_line(src: &Source, s: &Site, indent: &str) -> String {
    let mut t = String::new();
    t.push_str(indent);
    t.push_str(&(s.line0 + 1).to_string());
    t.push('\t');
    let line = src.line(s.line0 as usize);
    crate::render::push_text(&mut t, trim_ascii_start(line), 200);
    if s.in_closure {
        t.push_str("  λ");
    }
    match &s.value {
        Some(ValueUse::PassedTo(callee)) if callee.is_empty() => t.push_str("  → passed"),
        Some(ValueUse::PassedTo(callee)) => t.push_str(&format!("  → passed to {callee}")),
        Some(ValueUse::Assigned) => t.push_str("  → assigned"),
        Some(ValueUse::Returned) => t.push_str("  → returned"),
        None => {}
    }
    t.push('\n');
    t
}

fn trim_ascii_start(b: &[u8]) -> &[u8] {
    let k = b
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .unwrap_or(b.len());
    &b[k..]
}

fn render_group(out: &mut Out<'_>, g: &Group, depth: usize, parent: Option<&Path>) {
    let pad = "  ".repeat(depth * 2 + 1);
    let mut block = String::new();
    block.push_str(&pad);
    if depth > 0 {
        block.push_str("← ");
        if parent != Some(g.src.path.as_path()) {
            block.push_str(&out.e.ws.display(&g.src.path));
            block.push(' ');
        }
    }
    if g.uncertain() {
        block.push_str("? ");
    }
    match (g.sym, &g.o) {
        (Some(i), Some(o)) => block.push_str(&sym_header(o, i)),
        _ if g.sites.iter().all(|s| s.kind == OccKind::Import) => block.push_str("(imports)"),
        _ => block.push_str("(top level)"),
    }
    block.push('\n');
    let site_pad = format!("{pad}  ");
    for s in g.sites.iter().take(6) {
        block.push_str(&site_line(&g.src, s, &site_pad));
    }
    if g.sites.len() > 6 {
        block.push_str(&format!("{site_pad}… {} more\n", g.sites.len() - 6));
    }
    if !out.push_block(&block, &g.src.path, group_is_test(out.e, g)) {
        return;
    }
    for c in &g.children {
        render_group(out, c, depth + 1, Some(&g.src.path));
    }
}

fn render_groups(out: &mut Out<'_>, groups: &[Group]) {
    let mut last: Option<&Path> = None;
    for g in groups {
        let is_test = group_is_test(out.e, g);
        if out.full() {
            out.omit(&g.src.path, is_test);
            continue;
        }
        if last != Some(g.src.path.as_path()) {
            let head = format!("{}\n", out.e.ws.display(&g.src.path));
            if !out.push_block(&head, &g.src.path, is_test) {
                continue;
            }
            last = Some(g.src.path.as_path());
        }
        render_group(out, g, 0, None);
    }
}

/// The sites `count_groups` counts: those of the target itself (first
/// level), not of its callers' callers.
fn all_sites(gs: &[Group]) -> impl Iterator<Item = &Site> {
    gs.iter().flat_map(|g| g.sites.iter())
}

fn count_groups(gs: &[Group]) -> (usize, usize) {
    let sites = gs.iter().map(|g| g.sites.len()).sum();
    (sites, gs.len())
}

fn def_line(e: &Engine, d: &Def) -> String {
    let s = d.sym();
    format!(
        "{}:{}-{} {}",
        e.ws.display(&d.src.path),
        s.start + 1,
        s.end + 1,
        s.label
    )
}

fn render_callee(out: &mut Out<'_>, caller: &Def, n: &CalleeNode, depth: usize) {
    let pad = "  ".repeat(depth * 2 + 1);
    let mut block = String::new();
    let line = caller.src.line(n.callee.line0 as usize);
    block.push_str(&format!("{pad}{}\t", n.callee.line0 + 1));
    crate::render::push_text(&mut block, trim_ascii_start(line), 160);
    if n.callee.count > 1 {
        block.push_str(&format!("  (×{})", n.callee.count));
    }
    block.push('\n');
    let first = &n.defs[0];
    block.push_str(&format!("{pad}  → {}", def_line(out.e, first)));
    if n.defs.len() > 1 {
        let rest: Vec<String> = n.defs[1..]
            .iter()
            .take(3)
            .map(|d| format!("{}:{}", out.e.ws.display(&d.src.path), d.sym().start + 1))
            .collect();
        block.push_str(&format!(
            "  (? {} candidates; also {}{})",
            n.defs.len(),
            rest.join(", "),
            if n.defs.len() > 4 { ", …" } else { "" }
        ));
    }
    block.push('\n');
    if !out.push_block(&block, &first.src.path, def_is_test(out.e, first)) {
        return;
    }
    for c in &n.children {
        render_callee(out, first, c, depth + 1);
    }
}

fn render_impl(out: &mut Out<'_>, h: &ImplHit, depth: usize, parent: Option<&Path>) {
    let pad = "  ".repeat(depth + 1);
    let mut block = String::new();
    block.push_str(&pad);
    if depth > 0 {
        block.push_str("← ");
    }
    let path = &h.ty.src.path;
    if parent != Some(path.as_path()) {
        block.push_str(&out.e.ws.display(path));
        block.push(' ');
    }
    block.push_str(&sym_header(&h.ty.o, h.ty.i));
    block.push('\n');
    if let Some(m) = &h.method {
        block.push_str(&format!(
            "{pad}  {}\n",
            sym_header(&m.o, m.i).replace(&format!(" (in {})", m.o.qualified_name(h.ty.i)), "")
        ));
    }
    if !out.push_block(&block, path, def_is_test(out.e, &h.ty)) {
        return;
    }
    for c in &h.children {
        render_impl(out, c, depth + 1, Some(path));
    }
}

fn finish(out: &mut Out<'_>, hint: &str) {
    if out.omitted > 0 {
        let files = out
            .omitted_files
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let tests = if out.omitted_tests > 0 {
            format!(", {} in tests", out.omitted_tests)
        } else {
            String::new()
        };
        out.text.push_str(&format!(
            "… {} more{tests} in: {files}{}. {hint}\n",
            out.omitted,
            if out.omitted_files.len() > 8 {
                ", …"
            } else {
                ""
            }
        ));
    }
}

struct MdTarget {
    src: Arc<Source>,
    o: Arc<Outline>,
    heading: Option<usize>,
}

enum MdResolve {
    Hit(MdTarget),
    Err(String),
    NotMarkdown,
}

struct MdCallee {
    line0: u32,
    heading: Option<String>,
    count: usize,
    dest: ResolvedMdTarget,
    anchor: Option<String>,
    children: Vec<MdCallee>,
}

fn is_markdown_path(p: &str) -> bool {
    !p.is_empty() && crate::lang::detect(Path::new(p), &[]) == Some(LangId::Markdown)
}

fn suggest_headings(o: &Outline, query: &str, limit: usize) -> Vec<String> {
    let q = crate::outline::heading_slug(query);
    if q.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(usize, String)> = o
        .symbols
        .iter()
        .filter(|s| s.kind == Kind::Heading)
        .map(|s| {
            let slug = crate::outline::heading_slug(&s.name);
            let d = if slug.contains(&q) || q.contains(&slug) {
                0
            } else {
                crate::util::levenshtein(&slug, &q)
            };
            (d, s.name.clone())
        })
        .filter(|(d, _)| *d <= (q.len() / 3).max(2))
        .collect();
    scored.sort();
    scored.dedup_by(|a, b| a.1 == b.1);
    scored.into_iter().take(limit).map(|(_, n)| n).collect()
}

fn try_resolve_markdown_target(e: &Engine, raw: &str) -> MdResolve {
    let raw = crate::workspace::Workspace::clean(raw);
    if let Some(h) = raw.rfind('#') {
        let (p, frag) = (&raw[..h], &raw[h + 1..]);
        if !is_markdown_path(p) {
            return MdResolve::NotMarkdown;
        }
        if frag.is_empty() {
            return MdResolve::Err("Empty symbol name after #".into());
        }
        let (src, o) = match load_outline(e, p) {
            Ok(v) => v,
            Err(msg) => return MdResolve::Err(msg),
        };
        if src.lang != Some(LangId::Markdown) {
            return MdResolve::NotMarkdown;
        }
        let found = o.find(frag);
        if found.is_empty() {
            let sugg = suggest_headings(&o, frag, 5);
            return MdResolve::Err(if sugg.is_empty() {
                format!("No heading `{frag}` in {p}")
            } else {
                format!(
                    "No heading `{frag}` in {p}. Did you mean: {}",
                    sugg.join(", ")
                )
            });
        }
        return MdResolve::Hit(MdTarget {
            src,
            o,
            heading: Some(found[0]),
        });
    }
    if let Some((p, line)) = parse_line_target(&raw)
        && is_markdown_path(p)
    {
        let (src, o) = match load_outline(e, p) {
            Ok(v) => v,
            Err(msg) => return MdResolve::Err(msg),
        };
        if src.lang != Some(LangId::Markdown) {
            return MdResolve::NotMarkdown;
        }
        let heading = o.innermost_at(line.saturating_sub(1));
        return MdResolve::Hit(MdTarget { src, o, heading });
    }
    if is_markdown_path(&raw) {
        let (src, o) = match load_outline(e, &raw) {
            Ok(v) => v,
            Err(msg) => return MdResolve::Err(msg),
        };
        if src.lang != Some(LangId::Markdown) {
            return MdResolve::NotMarkdown;
        }
        return MdResolve::Hit(MdTarget {
            src,
            o,
            heading: None,
        });
    }
    MdResolve::NotMarkdown
}

fn md_callees(
    e: &Engine,
    src: &Source,
    o: &Outline,
    start0: u32,
    end0: u32,
    depth: usize,
    visited: &mut HashSet<(PathBuf, Option<usize>)>,
) -> Vec<MdCallee> {
    let mut nodes: Vec<MdCallee> = Vec::new();
    let mut idx_by_key: HashMap<(ResolvedMdTarget, Option<String>), usize> = HashMap::new();
    for link in &o.links {
        if e.limits.expired() {
            break;
        }
        if link.line < start0 || link.line > end0 {
            continue;
        }
        let Some(dest) = e.ws.resolve_markdown_target(&src.path, &link.target) else {
            continue;
        };
        let anchor = if dest.is_dir() {
            None
        } else {
            link.anchor.clone()
        };
        let key = (dest, anchor);
        if let Some(&i) = idx_by_key.get(&key) {
            nodes[i].count += 1;
        } else {
            let heading = o
                .innermost_at(link.line)
                .map(|i| crate::outline::clip(&o.symbols[i].name, 60));
            idx_by_key.insert(key.clone(), nodes.len());
            nodes.push(MdCallee {
                line0: link.line,
                heading,
                count: 1,
                dest: key.0,
                anchor: key.1,
                children: Vec::new(),
            });
        }
    }
    if depth > 1 {
        let mut expanded = 0usize;
        for n in &mut nodes {
            if expanded >= MAX_EXPAND || e.limits.expired() {
                break;
            }
            let ResolvedMdTarget::File(dest_path) = &n.dest else {
                continue;
            };
            let Ok(child_src) = e.load_text(dest_path) else {
                continue;
            };
            if child_src.lang != Some(LangId::Markdown) {
                continue;
            }
            let Some(child_o) = e.outline(&child_src) else {
                continue;
            };
            let child_heading = n
                .anchor
                .as_deref()
                .and_then(|a| child_o.find(a).into_iter().next());
            if !visited.insert((dest_path.clone(), child_heading)) {
                continue;
            }
            expanded += 1;
            let (cs, ce) = match child_heading {
                Some(i) => (child_o.symbols[i].start, child_o.symbols[i].end),
                None => (0, child_src.line_count().saturating_sub(1) as u32),
            };
            n.children = md_callees(e, &child_src, &child_o, cs, ce, depth - 1, visited);
        }
    }
    nodes
}

fn render_md_callee(out: &mut Out<'_>, n: &MdCallee, depth: usize) {
    let pad = "  ".repeat(depth + 1);
    let dest_disp = out.e.ws.display_md_target(&n.dest, n.anchor.as_deref());
    let mut block = String::new();
    match &n.heading {
        Some(h) => block.push_str(&format!("{pad}L{} [{h}] → {dest_disp}", n.line0 + 1)),
        None => block.push_str(&format!("{pad}L{} → {dest_disp}", n.line0 + 1)),
    }
    if n.count > 1 {
        block.push_str(&format!(" (×{})", n.count));
    }
    block.push('\n');
    if !out.push_block(
        &block,
        n.dest.path(),
        is_test_path(&out.e.ws.display(n.dest.path())),
    ) {
        return;
    }
    for c in &n.children {
        render_md_callee(out, c, depth + 1);
    }
}

fn walk_markdown_files(e: &Engine, root: &Path, near: &Path) -> Vec<PathBuf> {
    let mut opts = e.walk_opts();
    opts.globs = vec![
        "*.md".into(),
        "*.MD".into(),
        "*.markdown".into(),
        "*.mdx".into(),
        "*.mdc".into(),
    ];
    let paths = parking_lot::Mutex::new(Vec::<PathBuf>::new());
    let _ = walk::walk(root, &opts, |entry| {
        if e.limits.expired() {
            return false;
        }
        if !entry.is_dir
            && !entry.dataless
            && entry.size <= crate::source::MAX_PARSE as u64
            && e.ws.allowed(&entry.path)
        {
            paths.lock().push(entry.path);
        }
        true
    });
    let mut files = paths.into_inner();
    files.sort_by(|a, b| {
        let k = |p: &Path| {
            let disp = e.ws.display(p);
            (
                is_test_path(&disp),
                std::cmp::Reverse(proximity(p, near)),
                p.to_path_buf(),
            )
        };
        k(a).cmp(&k(b))
    });
    files
}

fn find_md_incoming(
    e: &Engine,
    md_files: &[PathBuf],
    target_path: &Path,
    target_heading: Option<(&Outline, usize)>,
    target_range: (u32, u32),
) -> Vec<Group> {
    let mut groups: Vec<Group> = md_files
        .par_iter()
        .flat_map(|p| {
            if e.limits.expired() {
                return Vec::new();
            }
            let Ok(src) = e.load_text(p) else {
                return Vec::new();
            };
            if src.lang != Some(LangId::Markdown) {
                return Vec::new();
            }
            let Some(o) = e.outline(&src) else {
                return Vec::new();
            };
            if o.links.is_empty() {
                return Vec::new();
            }
            let mut by_sym: HashMap<Option<usize>, Vec<u32>> = HashMap::new();
            for link in &o.links {
                let Some(ResolvedMdTarget::File(resolved)) =
                    e.ws.resolve_markdown_target(&src.path, &link.target)
                else {
                    continue;
                };
                if resolved != target_path {
                    continue;
                }
                match target_heading {
                    Some((to, tidx)) => {
                        let Some(anchor) = &link.anchor else {
                            continue;
                        };
                        if to.find(anchor).first() != Some(&tidx) {
                            continue;
                        }
                        if src.path == target_path
                            && link.line >= target_range.0
                            && link.line <= target_range.1
                        {
                            continue;
                        }
                    }
                    None => {
                        if src.path == target_path {
                            continue;
                        }
                    }
                }
                let sym = o.innermost_at(link.line);
                let lines = by_sym.entry(sym).or_default();
                if !lines.contains(&link.line) {
                    lines.push(link.line);
                }
            }
            let mut file_groups: Vec<Group> = by_sym
                .into_iter()
                .map(|(sym, mut lines)| {
                    lines.sort_unstable();
                    Group {
                        src: src.clone(),
                        o: Some(o.clone()),
                        sym,
                        sites: lines
                            .into_iter()
                            .map(|line0| Site {
                                line0,
                                kind: OccKind::Ref,
                                attr: Attr::Target,
                                in_closure: false,
                                value: None,
                            })
                            .collect(),
                        children: Vec::new(),
                    }
                })
                .collect();
            file_groups
                .sort_by_key(|g| g.sym.and_then(|i| g.o.as_ref().map(|o| o.symbols[i].start)));
            file_groups
        })
        .collect();
    groups.sort_by(|a, b| {
        let k = |g: &Group| {
            let disp = e.ws.display(&g.src.path);
            (
                is_test_path(&disp),
                std::cmp::Reverse(proximity(&g.src.path, target_path)),
                g.src.path.clone(),
                g.sym.and_then(|i| g.o.as_ref().map(|o| o.symbols[i].start)),
            )
        };
        k(a).cmp(&k(b))
    });
    groups
}

fn expand_md_incoming(
    e: &Engine,
    md_files: &[PathBuf],
    groups: &mut [Group],
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) {
    if depth <= 1 {
        return;
    }
    for g in groups.iter_mut().take(MAX_EXPAND) {
        if e.limits.expired() || !visited.insert(g.src.path.clone()) {
            continue;
        }
        let end0 = g.src.line_count().saturating_sub(1) as u32;
        g.children = find_md_incoming(e, md_files, &g.src.path, None, (0, end0));
        expand_md_incoming(e, md_files, &mut g.children, depth - 1, visited);
    }
}

fn trace_markdown(
    e: &Engine,
    req: &TraceRequest,
    target: MdTarget,
    max: usize,
    depth: usize,
) -> String {
    let disp = e.ws.display(&target.src.path);
    let (start0, end0) = match target.heading {
        Some(i) => (target.o.symbols[i].start, target.o.symbols[i].end),
        None => (0, target.src.line_count().saturating_sub(1) as u32),
    };
    let mut out = Out {
        e,
        text: String::new(),
        max,
        omitted: 0,
        omitted_tests: 0,
        omitted_files: Vec::new(),
    };
    match target.heading {
        Some(i) => {
            let s = &target.o.symbols[i];
            out.text.push_str(&format!(
                "==> {} of {} ({}:{}-{})\n{}\n",
                req.direction.noun(),
                target.o.qualified_name(i),
                disp,
                s.start + 1,
                s.end + 1,
                s.label
            ));
        }
        None => {
            out.text.push_str(&format!(
                "==> {} of {} ({}-{})\n",
                req.direction.noun(),
                disp,
                start0 + 1,
                end0 + 1
            ));
        }
    }
    match req.direction {
        Direction::Callees => {
            let mut visited = HashSet::new();
            visited.insert((target.src.path.clone(), target.heading));
            let nodes = md_callees(e, &target.src, &target.o, start0, end0, depth, &mut visited);
            out.text.push_str(&format!(
                "{} resolved in the workspace · markdown links\n",
                plural(nodes.len(), "link")
            ));
            if nodes.is_empty() {
                out.text.push_str("No outgoing links found.\n");
                return out.text;
            }
            for n in &nodes {
                if out.full() {
                    out.omit(
                        n.dest.path(),
                        is_test_path(&out.e.ws.display(n.dest.path())),
                    );
                    continue;
                }
                render_md_callee(&mut out, n, 0);
            }
            finish(&mut out, "Raise budget or lower depth.");
        }
        Direction::Refs | Direction::Callers => {
            let searched = e.ws.lookup_root(&target.src.path);
            if e.ws.base().as_deref() != Some(searched.as_path()) {
                out.text
                    .push_str(&format!("(searched {})\n", e.ws.display(&searched)));
            }
            let md_files = walk_markdown_files(e, &searched, &target.src.path);
            let target_heading = target.heading.map(|i| (target.o.as_ref(), i));
            let mut groups = find_md_incoming(
                e,
                &md_files,
                &target.src.path,
                target_heading,
                (start0, end0),
            );
            if depth > 1 {
                let mut visited = HashSet::new();
                visited.insert(target.src.path.clone());
                expand_md_incoming(e, &md_files, &mut groups, depth, &mut visited);
            }
            let (n_sites, n_groups) = count_groups(&groups);
            let files_count: HashSet<&Path> = groups.iter().map(|g| g.src.path.as_path()).collect();
            out.text.push_str(&format!(
                "{} in {} ({}) · markdown links\n",
                plural(n_sites, "link"),
                plural(n_groups, "section"),
                plural(files_count.len(), "file")
            ));
            if groups.is_empty() {
                out.text.push_str(
                    if matches!(
                        e.limits.stopped(),
                        Some(walk::Stop::Deadline | walk::Stop::Cancelled)
                    ) {
                        "None found in the files examined before the trace stopped.\n"
                    } else {
                        "No incoming links found.\n"
                    },
                );
                return out.text;
            }
            render_groups(&mut out, &groups);
            finish(&mut out, "Raise budget or trace a narrower target.");
        }
        Direction::Impls => {
            out.text.push_str(
                "Not applicable to Markdown documents (try direction=callees or direction=refs).\n",
            );
        }
    }
    out.text
}

// ---------------------------------------------------------------------------

pub fn trace(e: &Engine, req: &TraceRequest) -> String {
    let mut out = trace_request(e, req);
    e.note_incomplete(&mut out);
    out
}

fn trace_request(e: &Engine, req: &TraceRequest) -> String {
    // Everything but a callee tree goes on to read occurrences from the
    // files that mention the name.
    if req.direction != Direction::Callees {
        e.limits.want_all_mentions();
    }
    let budget = e.budget(Some(
        req.budget
            .unwrap_or(DEFAULT_TRACE_BUDGET.min(e.cfg.default_budget)),
    ));
    let max = e.bytes_for(budget);
    let depth = req.depth.clamp(1, 3);
    match try_resolve_markdown_target(e, &req.target) {
        MdResolve::Hit(md) => return trace_markdown(e, req, md, max, depth),
        MdResolve::Err(msg) => return format!("{msg}\n"),
        MdResolve::NotMarkdown => {}
    }
    // Files parsed per level: enough to fill the budget, not the whole repo.
    let max_files = (max / 90).clamp(24, 800);
    let (target, alts) = match resolve_target(e, &req.target) {
        Ok(t) => t,
        Err(msg) => return format!("{msg}\n"),
    };
    let category = |k: Kind| -> u8 {
        if is_callable(k) {
            0
        } else if k.is_type_like() {
            1
        } else {
            2
        }
    };
    let alts: Vec<Def> = alts
        .into_iter()
        .filter(|d| category(d.sym().kind) == category(target.sym().kind))
        .collect();
    let s = target.sym();
    let mut out = Out {
        e,
        text: String::new(),
        max,
        omitted: 0,
        omitted_tests: 0,
        omitted_files: Vec::new(),
    };
    out.text.push_str(&format!(
        "==> {} of {} ({}:{}-{})\n{}\n",
        req.direction.noun(),
        target.o.qualified_name(target.i),
        e.ws.display(&target.src.path),
        s.start + 1,
        s.end + 1,
        s.label
    ));
    // Usages are searched in the tree the target belongs to, which is not
    // necessarily where relative paths resolve.
    let searched = e.ws.lookup_root(&target.src.path);
    if e.ws.base().as_deref() != Some(searched.as_path()) {
        out.text
            .push_str(&format!("(searched {})\n", e.ws.display(&searched)));
    }
    let alt_note = |alts: &[Def]| -> String {
        if alts.is_empty() {
            return String::new();
        }
        let list: Vec<String> = alts
            .iter()
            .take(4)
            .map(|d| {
                format!(
                    "{}:{} {}",
                    e.ws.display(&d.src.path),
                    d.sym().start + 1,
                    d.o.qualified_name(d.i)
                )
            })
            .collect();
        format!(
            "(also matched: {}{}; pass path#Name or Type.name to pick one)\n",
            list.join(", "),
            if alts.len() > 4 { ", …" } else { "" }
        )
    };
    match req.direction {
        Direction::Callers | Direction::Refs => {
            let refs = req.direction == Direction::Refs;
            let all = defs_named(e, &target.src.path, std::slice::from_ref(&s.name));
            let (_, others) = with_others(&target, &all);
            let mut stats = SiteStats {
                excluded: 0,
                stopped: false,
                rest_files: 0,
                rest_lines: 0,
            };
            let groups = caller_tree(
                e,
                &target,
                others.clone(),
                if refs { 1 } else { depth },
                refs,
                max_files,
                &mut stats,
            );
            let (sites, n) = count_groups(&groups);
            let what = if refs {
                let imports = groups
                    .iter()
                    .flat_map(|g| &g.sites)
                    .filter(|x| x.kind == OccKind::Import)
                    .count();
                let calls = groups
                    .iter()
                    .flat_map(|g| &g.sites)
                    .filter(|x| x.kind == OccKind::Call)
                    .count();
                format!(
                    "{} ({}, {}, {} other) in {}",
                    plural(sites, "reference"),
                    plural(calls, "call"),
                    plural(imports, "import"),
                    sites - calls - imports,
                    plural(n, "scope")
                )
            } else {
                let values = all_sites(&groups)
                    .filter(|x| x.value.is_some() && x.kind != OccKind::Call)
                    .count();
                let mut t = plural(sites - values, "call site");
                if values > 0 {
                    t.push_str(&format!(" + {values} passed as value"));
                }
                t.push_str(&format!(" in {}", plural(n, "function")));
                t
            };
            let closures = all_sites(&groups).filter(|x| x.in_closure).count();
            let values = all_sites(&groups).any(|x| x.value.is_some());
            out.text.push_str(&what);
            if closures > 0 && !refs {
                out.text.push_str(&format!(
                    ", {closures} inside {}",
                    if closures == 1 {
                        "a closure"
                    } else {
                        "closures"
                    }
                ));
            }
            out.text
                .push_str(" · syntactic: comments, strings and the definition excluded");
            if closures > 0 {
                out.text
                    .push_str("; λ = inside a closure (may run later or never)");
            }
            if values {
                out.text
                    .push_str("; → = passed, stored or returned, not called here");
            }
            if !others.is_empty() {
                out.text.push_str(&format!(
                    "; {} other definition{} named `{}`",
                    others.len(),
                    if others.len() == 1 { "" } else { "s" },
                    s.name
                ));
                if stats.excluded > 0 {
                    out.text.push_str(&format!(
                        " ({} attributed to them left out)",
                        plural(stats.excluded, "site")
                    ));
                }
                out.text.push_str("; ? = receiver unknown");
            }
            if stats.rest_files > 0 {
                out.text.push_str(&format!(
                    "; +{} textual matches in {} farther away not examined (raise budget)",
                    stats.rest_lines,
                    plural(stats.rest_files, "file")
                ));
            }
            if stats.stopped {
                out.text
                    .push_str(&format!("; stopped after {MAX_SITES} lines"));
            }
            out.text.push('\n');
            out.text.push_str(&alt_note(&alts));
            if groups.is_empty() {
                out.text.push_str(if matches!(
                    e.limits.stopped(),
                    Some(walk::Stop::Deadline | walk::Stop::Cancelled)
                ) {
                    // Not evidence of absence: the trace ran out of time.
                    "None found in the files examined before the trace stopped.\n"
                } else if refs {
                    "No references found outside the definition.\n"
                } else {
                    "No call sites found (it may be unused, an entry point, or called dynamically/via an interface; try direction=refs).\n"
                });
                return out.text;
            }
            render_groups(&mut out, &groups);
            finish(&mut out, "Raise budget or trace a narrower target.");
        }
        Direction::Callees => {
            let (nodes, external) = callee_tree(e, &target, depth);
            let resolved = nodes.len();
            out.text.push_str(&format!(
                "{} resolved in the workspace{} · syntactic: best match by receiver, file and package\n",
                plural(resolved, "call"),
                if external.is_empty() {
                    String::new()
                } else {
                    format!(", {} not", external.len())
                }
            ));
            out.text.push_str(&alt_note(&alts));
            for n in &nodes {
                if out.full() {
                    out.omit(&n.defs[0].src.path, def_is_test(out.e, &n.defs[0]));
                    continue;
                }
                render_callee(&mut out, &target, n, 0);
            }
            if !external.is_empty() {
                let mut line = String::from("not in workspace (stdlib/dependencies): ");
                for (k, x) in external.iter().enumerate() {
                    if line.len() > 400 {
                        line.push_str(&format!("… +{}", external.len() - k));
                        break;
                    }
                    if k > 0 {
                        line.push_str(", ");
                    }
                    line.push_str(x);
                }
                line.push('\n');
                if out.text.len() + line.len() <= out.max + 400 {
                    out.text.push_str(&line);
                }
            }
            finish(&mut out, "Raise budget or lower depth.");
        }
        Direction::Impls => {
            let mut rest = 0;
            let (base, hits) = impl_tree(e, &target, depth, max_files, &mut rest);
            let go_iface = base.src.lang == Some(LangId::Go) && base.sym().kind == Kind::Interface;
            out.text.push_str(&format!(
                "{} of {} · syntactic: {}\n",
                plural(hits.len(), "implementation"),
                base.o.qualified_name(base.i),
                if go_iface {
                    "types whose method sets cover the interface"
                } else {
                    "inheritance, conformance and impl clauses"
                }
            ));
            if rest > 0 {
                out.text.push_str(&format!(
                    "(+{} more candidate files farther away not examined; raise budget)\n",
                    rest
                ));
            }
            out.text.push_str(&alt_note(&alts));
            if hits.is_empty() {
                out.text.push_str("None found.\n");
                return out.text;
            }
            for h in &hits {
                if out.full() {
                    out.omit(&h.ty.src.path, def_is_test(out.e, &h.ty));
                    continue;
                }
                render_impl(&mut out, h, 0, None);
            }
            finish(&mut out, "Raise budget.");
        }
    }
    e.enforce_budget(&mut out.text, budget);
    out.text
}
