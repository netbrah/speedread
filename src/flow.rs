//! Additive AST call-flow extraction for `search` (`flow:`) and collapsed
//! `read` views (`-> helper1, helper2`).
//!
//! Stateless and zero-I/O: operates solely on already-loaded `Source` and
//! `Outline` values using iterative tree-sitter walks.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use rayon::prelude::*;
use tree_sitter::{Node, Tree};

use crate::engine::Engine;
use crate::lang::LangId;
use crate::outline::{Kind, Outline, Symbol};
use crate::source::Source;
use crate::walk::Limits;

const MAX_FLOW_BYTES: usize = 240;
const MAX_FLOW_TOKENS: usize = 60;
const MAX_FLOW_SEGMENTS: usize = 6;
const MAX_CHAIN_LEN: usize = 6;
const MAX_FANIN_CALLERS: usize = 4;
const MAX_FANOUT_LEAVES: usize = 4;
const MAX_FLOW_PARSE_BYTES: usize = 16 << 20;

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

const GENERIC_MEMBER_NAMES: &[&str] = &[
    "add",
    "all",
    "and_then",
    "any",
    "append",
    "as_bytes",
    "as_mut",
    "as_ref",
    "as_str",
    "bytes",
    "catch",
    "chars",
    "clear",
    "clone",
    "close",
    "cmp",
    "collect",
    "concat",
    "contains",
    "copy",
    "default",
    "drain",
    "drop",
    "ends_with",
    "endswith",
    "entry",
    "eq",
    "equals",
    "err",
    "every",
    "exec",
    "expect",
    "extend",
    "filter",
    "finally",
    "find",
    "flat",
    "flatmap",
    "flush",
    "fmt",
    "foreach",
    "from",
    "get",
    "hash",
    "hashcode",
    "includes",
    "indexof",
    "init",
    "insert",
    "into",
    "into_iter",
    "is_empty",
    "is_err",
    "is_none",
    "is_ok",
    "is_some",
    "isempty",
    "items",
    "iter",
    "join",
    "keys",
    "len",
    "lines",
    "lower",
    "lstrip",
    "map",
    "map_err",
    "match",
    "max",
    "min",
    "new",
    "next",
    "ok",
    "ok_or",
    "open",
    "or_default",
    "or_else",
    "or_insert",
    "pop",
    "push",
    "put",
    "read",
    "reduce",
    "remove",
    "replace",
    "reset",
    "retain",
    "reverse",
    "rstrip",
    "set",
    "shift",
    "size",
    "slice",
    "some",
    "sort",
    "splice",
    "split",
    "starts_with",
    "startswith",
    "strip",
    "test",
    "then",
    "to_owned",
    "to_string",
    "to_vec",
    "tolowercase",
    "tostring",
    "touppercase",
    "trim",
    "unshift",
    "unwrap",
    "unwrap_or",
    "unwrap_or_else",
    "update",
    "upper",
    "value",
    "valueof",
    "values",
    "write",
];

const JS_STDLIB_QUALS: &[&str] = &[
    "Array",
    "BigInt",
    "Boolean",
    "Buffer",
    "Date",
    "Error",
    "JSON",
    "Map",
    "Math",
    "Number",
    "Object",
    "Promise",
    "Proxy",
    "Reflect",
    "RegExp",
    "Set",
    "String",
    "Symbol",
    "URL",
    "WeakMap",
    "WeakSet",
    "console",
    "document",
    "globalThis",
    "process",
    "window",
];

const GO_STDLIB_QUALS: &[&str] = &[
    "bufio", "bytes", "context", "crypto", "encoding", "errors", "filepath", "flag", "fmt", "http",
    "io", "json", "log", "math", "net", "os", "path", "reflect", "regexp", "runtime", "slices",
    "sort", "strconv", "strings", "sync", "syscall", "testing", "time", "unicode", "url",
];

const PY_STDLIB_QUALS: &[&str] = &[
    "asyncio",
    "collections",
    "datetime",
    "functools",
    "hashlib",
    "inspect",
    "itertools",
    "json",
    "logging",
    "math",
    "os",
    "pathlib",
    "pickle",
    "re",
    "shutil",
    "socket",
    "subprocess",
    "sys",
    "tempfile",
    "threading",
    "time",
    "typing",
    "unittest",
    "urllib",
    "uuid",
    "warnings",
    "weakref",
];

const JAVA_STDLIB_QUALS: &[&str] = &[
    "Arrays",
    "Boolean",
    "Character",
    "Collections",
    "Double",
    "Files",
    "Float",
    "Integer",
    "Long",
    "Math",
    "Objects",
    "Optional",
    "Paths",
    "Short",
    "Stream",
    "String",
    "System",
    "Thread",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LangFamily {
    Rust,
    Python,
    JsTs,
    Go,
    Java,
    CFamily,
    CSharp,
    Ruby,
    Php,
    Bash,
    Swift,
    Kotlin,
    Scala,
    Lua,
}

pub(crate) fn lang_family(lang: LangId) -> Option<LangFamily> {
    match lang {
        LangId::Rust => Some(LangFamily::Rust),
        LangId::Python => Some(LangFamily::Python),
        LangId::JavaScript | LangId::TypeScript | LangId::Tsx => Some(LangFamily::JsTs),
        LangId::Go => Some(LangFamily::Go),
        LangId::Java => Some(LangFamily::Java),
        LangId::C | LangId::Cpp | LangId::ObjC => Some(LangFamily::CFamily),
        LangId::CSharp => Some(LangFamily::CSharp),
        LangId::Ruby => Some(LangFamily::Ruby),
        LangId::Php => Some(LangFamily::Php),
        LangId::Bash => Some(LangFamily::Bash),
        LangId::Swift => Some(LangFamily::Swift),
        LangId::Kotlin => Some(LangFamily::Kotlin),
        LangId::Scala => Some(LangFamily::Scala),
        LangId::Lua | LangId::Luau => Some(LangFamily::Lua),
        LangId::Markdown | LangId::AsciiDoc | LangId::Json | LangId::Yaml | LangId::Toml => None,
    }
}

pub fn is_code_lang(lang: Option<LangId>) -> bool {
    lang.and_then(lang_family).is_some()
}

/// Already-loaded search entry passed into [`build_search_flow`] (zero disk I/O).
pub struct FlowFile<'a> {
    pub path: &'a Path,
    pub src: &'a Source,
    pub outline: &'a Outline,
    pub def_syms: Vec<usize>,
    /// True when this file is estimated to fall beyond the rendered search body.
    pub likely_overflow: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CallQual {
    None,
    Scope(String),
    Member(String),
    /// Swift leading-dot implicit member expression (`.request(x)`), never a receiver call.
    ImplicitMember,
}

struct NodeInfo {
    id: usize,
    sym_idx: usize,
    lang: LangId,
    family: LangFamily,
    name: String,
    type_owner: Option<String>,
    mod_owner: Option<String>,
    receiver_var: Option<String>,
    is_target: bool,
    is_test: bool,
    likely_overflow: bool,
    sym_start: u32,
    rel_path: String,
    dir_path: String,
}

struct RawCall {
    line0: u32,
    name: String,
    qual: CallQual,
}

fn is_flow_callable(k: Kind) -> bool {
    matches!(
        k,
        Kind::Function | Kind::Method | Kind::Constructor | Kind::Macro | Kind::Test
    )
}

fn is_hint_caller(k: Kind) -> bool {
    is_flow_callable(k) || k == Kind::Property
}

fn is_type_container(k: Kind) -> bool {
    matches!(
        k,
        Kind::Class | Kind::Struct | Kind::Enum | Kind::Interface | Kind::Trait | Kind::Impl
    )
}

fn implicit_self(lang: LangId) -> bool {
    matches!(
        lang,
        LangId::Java
            | LangId::Cpp
            | LangId::CSharp
            | LangId::Swift
            | LangId::Kotlin
            | LangId::Scala
            | LangId::Ruby
            | LangId::ObjC
    )
}

fn is_type_stub_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".d.ts")
        || lower.ends_with(".d.mts")
        || lower.ends_with(".d.cts")
        || lower.ends_with(".pyi")
}

fn is_forward_decl(src: &Source, sym: &Symbol, lang: LangId) -> bool {
    if !matches!(lang, LangId::C | LangId::Cpp | LangId::ObjC) {
        return false;
    }
    if sym.collapse.is_some() || !is_flow_callable(sym.kind) {
        return false;
    }
    let end_line = src.line(sym.end as usize);
    let trimmed = end_line.trim_ascii_end();
    trimmed.ends_with(b";") && !trimmed.contains(&b'{')
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn type_base_name(s: &str) -> String {
    let s = s.split('<').next().unwrap_or(s).trim();
    let s = s.rsplit(char::is_whitespace).next().unwrap_or(s);
    let s = s.trim_start_matches(['&', '*']);
    let s = s.rsplit("::").next().unwrap_or(s);
    s.rsplit('.').next().unwrap_or(s).to_string()
}

fn type_owner(o: &Outline, i: usize) -> Option<String> {
    let s = &o.symbols[i];
    if let Some(sc) = &s.scope {
        let base = type_base_name(sc);
        if !base.is_empty() {
            return Some(base);
        }
    }
    let mut p = s.parent;
    while let Some(j) = p {
        let t = &o.symbols[j as usize];
        if is_type_container(t.kind) {
            let base = type_base_name(&t.name);
            if !base.is_empty() {
                return Some(base);
            }
        }
        p = t.parent;
    }
    None
}

fn package_of_go(src: &Source) -> Option<String> {
    if src.lang != Some(LangId::Go) {
        return None;
    }
    let head = &src.data[..src.data.len().min(8192)];
    for line in head.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(b"package ") {
            let name = std::str::from_utf8(rest).ok()?.split_whitespace().next()?;
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn module_name_of(src: &Source, o: &Outline, i: usize, path: &Path) -> Option<String> {
    let mut p = o.symbols[i].parent;
    while let Some(j) = p {
        let t = &o.symbols[j as usize];
        if t.kind == Kind::Module && !t.name.is_empty() {
            return Some(t.name.clone());
        }
        p = t.parent;
    }
    if let Some(pkg) = package_of_go(src) {
        return Some(pkg);
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn go_receiver_var(src: &Source, sym: &Symbol, lang: LangId) -> Option<String> {
    if lang != LangId::Go || sym.scope.is_none() {
        return None;
    }
    let line = src.line(sym.def as usize);
    let func_pos = memchr::memmem::find(line, b"func")?;
    let rest = &line[func_pos + 4..];
    let open = rest.iter().position(|&b| b == b'(')?;
    let inside = &rest[open + 1..];
    let close = inside.iter().position(|&b| b == b')')?;
    let recv = std::str::from_utf8(&inside[..close]).ok()?.trim();
    let mut parts = recv.split_whitespace();
    let first = parts.next()?;
    let _receiver_type = parts.next()?;
    if first.bytes().all(is_word) && !first.is_empty() {
        Some(first.to_string())
    } else {
        None
    }
}

fn symbol_is_test_chain(o: &Outline, mut i: usize) -> bool {
    loop {
        let s = &o.symbols[i];
        if s.is_test || s.kind == Kind::Test {
            return true;
        }
        match s.parent {
            Some(p) => i = p as usize,
            None => return false,
        }
    }
}

fn dir_of_rel(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((d, _)) => d.to_string(),
        None => String::new(),
    }
}

fn innermost_callable_at(o: &Outline, line0: u32, include_property: bool) -> Option<usize> {
    let mut cur = o.innermost_at(line0);
    while let Some(i) = cur {
        let s = &o.symbols[i];
        let ok = if include_property {
            is_hint_caller(s.kind)
        } else {
            is_flow_callable(s.kind)
        };
        if ok {
            return (line0 >= s.def).then_some(i);
        }
        if is_type_container(s.kind) || s.kind == Kind::Module {
            return None;
        }
        cur = s.parent.map(|p| p as usize);
    }
    None
}

fn last_ident(data: &[u8], s: usize, mut e: usize, lang: LangId) -> Option<(usize, usize)> {
    let id = |b: u8| is_word(b) || b == b'$';
    if lang == LangId::Ruby {
        while e > s && (data[e - 1].is_ascii_whitespace() || data[e - 1] == b':') {
            e -= 1;
        }
        let has_suffix = e > s && matches!(data[e - 1], b'?' | b'!');
        let mut b = if has_suffix { e - 1 } else { e };
        while b > s && id(data[b - 1]) {
            b -= 1;
        }
        let body_end = if has_suffix { e - 1 } else { e };
        return (b < body_end).then_some((b, e));
    }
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
                    b'>' if k > s && data[k - 1] == b'-' => k -= 1,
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

fn callee_ident(call: Node<'_>, data: &[u8], lang: LangId) -> Option<(usize, usize)> {
    let callee = ["function", "method", "name", "macro", "constructor", "type"]
        .iter()
        .find_map(|f| call.child_by_field_name(f))
        .or_else(|| call.named_child(0))?;
    last_ident(data, callee.start_byte(), callee.end_byte(), lang)
}

fn line0_at_byte(src: &Source, offset: usize) -> u32 {
    src.lines
        .partition_point(|&start| (start as usize) <= offset)
        .saturating_sub(1) as u32
}

fn is_expr_end_byte(b: u8) -> bool {
    is_word(b)
        || matches!(
            b,
            b'$' | b')' | b']' | b'}' | b'"' | b'\'' | b'!' | b'?' | b'>'
        )
}

fn qualifier_at(data: &[u8], cs: usize, lang: LangId) -> CallQual {
    let lua = matches!(lang, LangId::Lua | LangId::Luau);
    let mut k = cs;
    while k > 0 && matches!(data[k - 1], b' ' | b'\t') {
        k -= 1;
    }
    let is_scope;
    let is_dot;
    if k >= 3 && &data[k - 3..k] == b"?->" {
        k -= 3;
        is_scope = false;
        is_dot = false;
    } else if k >= 2 && &data[k - 2..k] == b"::" {
        k -= 2;
        is_scope = true;
        is_dot = false;
    } else if k >= 2 && matches!(&data[k - 2..k], b"->" | b"?.") {
        k -= 2;
        is_scope = false;
        is_dot = false;
    } else if k >= 1 && (data[k - 1] == b'.' || (lua && data[k - 1] == b':')) {
        is_dot = data[k - 1] == b'.';
        k -= 1;
        is_scope = false;
    } else {
        return CallQual::None;
    }
    while k > 0 && data[k - 1].is_ascii_whitespace() {
        k -= 1;
    }
    if lang == LangId::Swift && is_dot && (k == 0 || !is_expr_end_byte(data[k - 1])) {
        return CallQual::ImplicitMember;
    }
    if k > 0 && data[k - 1] == b'>' {
        let mut depth = 0i32;
        let mut j = k;
        let floor = k.saturating_sub(256);
        while j > floor {
            j -= 1;
            match data[j] {
                b'>' if j > floor && data[j - 1] == b'-' => j -= 1,
                b'>' => depth += 1,
                b'<' => {
                    depth -= 1;
                    if depth == 0 {
                        k = j;
                        if k >= 2 && &data[k - 2..k] == b"::" {
                            k -= 2;
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let end = k;
    let mut b = k;
    while b > 0 && (is_word(data[b - 1]) || data[b - 1] == b'$') {
        b -= 1;
    }
    let ident = String::from_utf8_lossy(&data[b..end])
        .trim_start_matches('$')
        .to_string();
    if is_scope {
        CallQual::Scope(ident)
    } else {
        CallQual::Member(ident)
    }
}

fn extract_objc_message(n: Node<'_>, data: &[u8]) -> Option<(String, CallQual, usize)> {
    let recv = n
        .child_by_field_name("receiver")
        .or_else(|| n.named_child(0))?;
    let recv_ident = last_ident(data, recv.start_byte(), recv.end_byte(), LangId::ObjC)
        .and_then(|(s, e)| std::str::from_utf8(&data[s..e]).ok())
        .unwrap_or("")
        .to_string();
    let qual = CallQual::Member(recv_ident);

    let mut selector = String::new();
    let mut anchor = None;
    let mut cursor = n.walk();
    if cursor.goto_first_child() {
        loop {
            let ch = cursor.node();
            if cursor.field_name() == Some("method") {
                if let Ok(t) = std::str::from_utf8(&data[ch.start_byte()..ch.end_byte()]) {
                    anchor.get_or_insert(ch.start_byte());
                    selector.push_str(t);
                }
            } else if ch.kind() == ":" && !selector.is_empty() {
                selector.push(':');
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    if selector.is_empty() {
        return None;
    }
    Some((selector, qual, anchor.unwrap_or(n.start_byte())))
}

fn extract_bash_command(n: Node<'_>, data: &[u8]) -> Option<(usize, usize)> {
    let name_node = n.child_by_field_name("name")?;
    if name_node.kind() != "command_name" {
        return None;
    }
    let mut s = name_node.start_byte();
    let mut e = name_node.end_byte().min(data.len());
    while s < e && data[s].is_ascii_whitespace() {
        s += 1;
    }
    while e > s && data[e - 1].is_ascii_whitespace() {
        e -= 1;
    }
    if s >= e {
        return None;
    }
    let slice = &data[s..e];
    if slice.iter().any(|&b| {
        b.is_ascii_whitespace()
            || matches!(
                b,
                b'/' | b'$' | b'"' | b'\'' | b'`' | b'\\' | b'(' | b')' | b'{' | b'}' | b';' | b','
            )
    }) {
        return None;
    }
    Some((s, e))
}

fn parse_tree_safe(lang: LangId, data: &[u8], limits: Option<&Limits>) -> Option<Tree> {
    if limits.is_some_and(Limits::expired) {
        return None;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::outline::parse_tree_bounded(lang, data, limits)
    }))
    .ok()
    .flatten()
}

fn extract_code_calls(
    src: &Source,
    outline: &Outline,
    tree: &Tree,
    lang: LangId,
    wanted_names: &HashSet<&str>,
    byte_range: Option<(usize, usize)>,
) -> Vec<RawCall> {
    let data = &src.data;
    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];
    let mut kids: Vec<Node<'_>> = Vec::new();

    while let Some(n) = stack.pop() {
        if let Some((a, b)) = byte_range
            && (n.end_byte() <= a || n.start_byte() >= b)
        {
            continue;
        }
        let k = n.kind();
        if k.contains("comment") {
            continue;
        }
        if k == "message_expression" && lang == LangId::ObjC {
            if let Some((name, qual, anchor)) = extract_objc_message(n, data)
                && anchor < data.len()
                && outline
                    .span_kind_at(anchor.min(u32::MAX as usize) as u32)
                    .is_none()
                && wanted_names.contains(name.as_str())
            {
                let line0 = line0_at_byte(src, anchor);
                out.push(RawCall { line0, name, qual });
            }
        } else if k == "command" && lang == LangId::Bash {
            if let Some((cs, ce)) = extract_bash_command(n, data)
                && outline
                    .span_kind_at(cs.min(u32::MAX as usize) as u32)
                    .is_none()
                && outline
                    .span_kind_at((ce - 1).min(u32::MAX as usize) as u32)
                    .is_none()
                && let Ok(name) = std::str::from_utf8(&data[cs..ce])
                && wanted_names.contains(name)
            {
                let line0 = line0_at_byte(src, cs);
                out.push(RawCall {
                    line0,
                    name: name.to_string(),
                    qual: CallQual::None,
                });
            }
        } else if lang == LangId::Ruby && k == "identifier" {
            let cs = n.start_byte();
            let ce = n.end_byte().min(data.len());
            let parent_blocks = n.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    "method"
                        | "singleton_method"
                        | "call"
                        | "method_call"
                        | "alias"
                        | "undef"
                        | "symbol"
                        | "simple_symbol"
                        | "hash_key_symbol"
                )
            });
            // Ruby identifiers ending in `?`/`!` are strictly method invocations (never local vars).
            if !parent_blocks
                && cs + 1 < ce
                && matches!(data[ce - 1], b'?' | b'!')
                && outline
                    .span_kind_at(cs.min(u32::MAX as usize) as u32)
                    .is_none()
                && outline
                    .span_kind_at((ce - 1).min(u32::MAX as usize) as u32)
                    .is_none()
                && let Ok(name) = std::str::from_utf8(&data[cs..ce])
                && wanted_names.contains(name)
            {
                let line0 = line0_at_byte(src, cs);
                let qual = qualifier_at(data, cs, lang);
                out.push(RawCall {
                    line0,
                    name: name.to_string(),
                    qual,
                });
            }
        } else if CALL_KINDS.contains(&k)
            && let Some((cs, ce)) = callee_ident(n, data, lang)
            && cs < ce
            && ce <= data.len()
            && outline
                .span_kind_at(cs.min(u32::MAX as usize) as u32)
                .is_none()
            && outline
                .span_kind_at((ce - 1).min(u32::MAX as usize) as u32)
                .is_none()
            && let Ok(name) = std::str::from_utf8(&data[cs..ce])
            && wanted_names.contains(name)
        {
            let line0 = line0_at_byte(src, cs);
            let qual = qualifier_at(data, cs, lang);
            out.push(RawCall {
                line0,
                name: name.to_string(),
                qual,
            });
        }
        if n.named_child_count() > 0 {
            let mut cursor = n.walk();
            kids.clear();
            kids.extend(n.named_children(&mut cursor));
            for &ch in kids.iter().rev() {
                stack.push(ch);
            }
        }
    }
    out
}

fn is_self_qualifier(q: &str, caller: &NodeInfo) -> bool {
    matches!(q, "self" | "this" | "cls" | "super" | "Self")
        || caller.receiver_var.as_deref() == Some(q)
}

fn is_generic_member(name: &str) -> bool {
    if name.len() > 24 || !name.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 24];
    for (dst, &b) in buf.iter_mut().zip(name.as_bytes()) {
        *dst = b.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..name.len()]).unwrap_or("");
    GENERIC_MEMBER_NAMES.binary_search(&lower).is_ok()
}

fn is_stdlib_qualifier(q: &str, lang: LangId) -> bool {
    if q.is_empty() {
        return false;
    }
    match lang_family(lang) {
        Some(LangFamily::JsTs) => JS_STDLIB_QUALS.binary_search(&q).is_ok(),
        Some(LangFamily::Go) => GO_STDLIB_QUALS.binary_search(&q).is_ok(),
        Some(LangFamily::Python) => PY_STDLIB_QUALS.binary_search(&q).is_ok(),
        Some(LangFamily::Java) => JAVA_STDLIB_QUALS.binary_search(&q).is_ok(),
        Some(LangFamily::Rust | LangFamily::CFamily) => matches!(q, "std" | "core" | "alloc"),
        _ => false,
    }
}

fn is_same_scope_overload(caller: &NodeInfo, target: &NodeInfo) -> bool {
    target.rel_path == caller.rel_path
        && target.type_owner == caller.type_owner
        && (target.type_owner.is_some() || target.mod_owner == caller.mod_owner)
        && target.name == caller.name
}

fn resolve_call_target(
    caller: &NodeInfo,
    call_name: &str,
    qual: &CallQual,
    cands: &[usize],
    nodes: &[NodeInfo],
    skip_same_name: bool,
) -> Option<usize> {
    let base_ok = |v: &NodeInfo| -> bool {
        if v.id == caller.id || v.family != caller.family {
            return false;
        }
        if skip_same_name && v.name == caller.name {
            return false;
        }
        if is_same_scope_overload(caller, v) {
            return false;
        }
        true
    };

    let filtered: Vec<usize> = match qual {
        CallQual::ImplicitMember => return None,
        CallQual::None => {
            if implicit_self(caller.lang) && caller.type_owner.is_some() {
                let same_owner: Vec<usize> = cands
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let v = &nodes[id];
                        base_ok(v) && v.type_owner == caller.type_owner
                    })
                    .collect();
                if !same_owner.is_empty() {
                    same_owner
                } else {
                    cands
                        .iter()
                        .copied()
                        .filter(|&id| {
                            let v = &nodes[id];
                            base_ok(v) && v.type_owner.is_none()
                        })
                        .collect()
                }
            } else {
                cands
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let v = &nodes[id];
                        base_ok(v) && v.type_owner.is_none()
                    })
                    .collect()
            }
        }
        CallQual::Scope(q) => {
            let php_self_scope = caller.lang == LangId::Php
                && caller.type_owner.is_some()
                && matches!(q.as_str(), "self" | "static");
            if (q == "Self" && caller.type_owner.is_some())
                || php_self_scope
                || caller.type_owner.as_deref() == Some(q.as_str())
            {
                cands
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let v = &nodes[id];
                        base_ok(v) && v.type_owner == caller.type_owner
                    })
                    .collect()
            } else if matches!(q.as_str(), "crate" | "super" | "self" | "") {
                cands
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let v = &nodes[id];
                        base_ok(v) && v.type_owner.is_none()
                    })
                    .collect()
            } else {
                let by_type: Vec<usize> = cands
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let v = &nodes[id];
                        base_ok(v) && v.type_owner.as_deref() == Some(q.as_str())
                    })
                    .collect();
                if !by_type.is_empty() {
                    by_type
                } else {
                    let by_mod: Vec<usize> = cands
                        .iter()
                        .copied()
                        .filter(|&id| {
                            let v = &nodes[id];
                            base_ok(v)
                                && v.type_owner.is_none()
                                && v.mod_owner.as_deref() == Some(q.as_str())
                        })
                        .collect();
                    if !by_mod.is_empty() {
                        by_mod
                    } else if caller.lang == LangId::Cpp && !is_stdlib_qualifier(q, caller.lang) {
                        cands
                            .iter()
                            .copied()
                            .filter(|&id| {
                                let v = &nodes[id];
                                base_ok(v) && v.type_owner.is_none()
                            })
                            .collect()
                    } else {
                        Vec::new()
                    }
                }
            }
        }
        CallQual::Member(q) => {
            if !q.is_empty() && is_self_qualifier(q, caller) {
                if caller.type_owner.is_some() {
                    cands
                        .iter()
                        .copied()
                        .filter(|&id| {
                            let v = &nodes[id];
                            base_ok(v) && v.type_owner == caller.type_owner
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                let by_type: Vec<usize> = if !q.is_empty() {
                    cands
                        .iter()
                        .copied()
                        .filter(|&id| {
                            let v = &nodes[id];
                            base_ok(v) && v.type_owner.as_deref() == Some(q.as_str())
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                if !by_type.is_empty() {
                    by_type
                } else {
                    let by_mod: Vec<usize> = if !q.is_empty() {
                        cands
                            .iter()
                            .copied()
                            .filter(|&id| {
                                let v = &nodes[id];
                                base_ok(v)
                                    && v.type_owner.is_none()
                                    && v.mod_owner.as_deref() == Some(q.as_str())
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    if !by_mod.is_empty() {
                        by_mod
                    } else if is_stdlib_qualifier(q, caller.lang) {
                        Vec::new()
                    } else {
                        let by_type_ci: Vec<usize> = if q.len() >= 3 {
                            cands
                                .iter()
                                .copied()
                                .filter(|&id| {
                                    let v = &nodes[id];
                                    base_ok(v)
                                        && v.type_owner
                                            .as_deref()
                                            .is_some_and(|o| o.eq_ignore_ascii_case(q))
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        if !by_type_ci.is_empty() {
                            by_type_ci
                        } else if is_generic_member(call_name) {
                            Vec::new()
                        } else {
                            cands
                                .iter()
                                .copied()
                                .filter(|&id| {
                                    let v = &nodes[id];
                                    base_ok(v)
                                        && v.type_owner.is_some()
                                        && (caller.type_owner.is_none()
                                            || v.type_owner != caller.type_owner)
                                })
                                .collect()
                        }
                    }
                }
            }
        }
    };

    if filtered.len() == 1 {
        return Some(filtered[0]);
    }
    if filtered.is_empty() {
        return None;
    }
    let canon_min = |ids: &[usize]| -> usize {
        *ids.iter()
            .min_by_key(|&&id| {
                (
                    nodes[id].rel_path.as_str(),
                    nodes[id].sym_start,
                    nodes[id].sym_idx,
                )
            })
            .unwrap()
    };
    let first = &nodes[filtered[0]];
    if filtered.iter().all(|&id| {
        let n = &nodes[id];
        n.rel_path == first.rel_path && n.type_owner == first.type_owner && n.name == first.name
    }) {
        return Some(canon_min(&filtered));
    }
    let same_file: Vec<usize> = filtered
        .iter()
        .copied()
        .filter(|&id| nodes[id].rel_path == caller.rel_path)
        .collect();
    if same_file.len() == 1 {
        return Some(same_file[0]);
    }
    if !same_file.is_empty() {
        let sf0 = &nodes[same_file[0]];
        if same_file
            .iter()
            .all(|&id| nodes[id].type_owner == sf0.type_owner && nodes[id].name == sf0.name)
        {
            return Some(canon_min(&same_file));
        }
    }
    let same_dir: Vec<usize> = filtered
        .iter()
        .copied()
        .filter(|&id| nodes[id].dir_path == caller.dir_path)
        .collect();
    if same_dir.len() == 1 {
        return Some(same_dir[0]);
    }
    None
}

fn short_path_suffix(rel: &str, segments: usize) -> &str {
    let mut found = 0usize;
    for (idx, b) in rel.bytes().enumerate().rev() {
        if b == b'/' {
            found += 1;
            if found == segments {
                return &rel[idx + 1..];
            }
        }
    }
    rel
}

type OwnerKey<'a> = (&'a str, Option<&'a str>, Option<&'a str>);

fn owner_key(n: &NodeInfo) -> OwnerKey<'_> {
    let m = if n.type_owner.is_none() {
        n.mod_owner.as_deref()
    } else {
        None
    };
    (n.rel_path.as_str(), n.type_owner.as_deref(), m)
}

fn sanitize_flow_label(raw: &str) -> String {
    let needs_clean = raw.is_empty()
        || raw != raw.trim()
        || raw.contains("->")
        || raw.contains(" (")
        || raw.contains("  ")
        || raw.chars().any(|c| {
            matches!(c, '{' | '}' | ',' | ';') || c.is_control() || (c.is_whitespace() && c != ' ')
        });
    if !needs_clean {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = match ch {
            '{' => '[',
            '}' => ']',
            ',' | ';' => '_',
            c if c.is_whitespace() => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(mapped);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    while out.contains("->") {
        out = out.replace("->", "~>");
    }
    while out.contains(" (") {
        out = out.replace(" (", "(");
    }
    if out.is_empty() { "_".to_string() } else { out }
}

fn build_labels(nodes: &[NodeInfo], eligible: &[bool]) -> Vec<String> {
    let mut labels = vec![String::new(); nodes.len()];
    let mut groups: HashMap<(LangFamily, &str), Vec<usize>> = HashMap::new();
    for (i, n) in nodes.iter().enumerate() {
        if eligible[i] {
            groups
                .entry((n.family, n.name.as_str()))
                .or_default()
                .push(i);
        }
    }
    for ((_, name), ids) in groups {
        let mut distinct_owners: Vec<OwnerKey<'_>> = Vec::new();
        for &id in &ids {
            let key = owner_key(&nodes[id]);
            if !distinct_owners.contains(&key) {
                distinct_owners.push(key);
            }
        }
        if distinct_owners.len() <= 1 {
            let clean = sanitize_flow_label(name);
            for &id in &ids {
                labels[id] = clean.clone();
            }
            continue;
        }
        let mut free_mods_per_file: HashMap<&str, usize> = HashMap::new();
        for &(rel, to, _) in &distinct_owners {
            if to.is_none() {
                *free_mods_per_file.entry(rel).or_insert(0) += 1;
            }
        }
        let propose_for = |key: &OwnerKey<'_>, depth: usize| -> String {
            let rel = key.0;
            let multi_mod_file =
                key.1.is_none() && free_mods_per_file.get(rel).copied().unwrap_or(0) > 1;
            let raw = match (key.1, key.2, multi_mod_file, depth) {
                (Some(owner), _, _, 0) => format!("{owner}.{name}"),
                (None, Some(m), true, 0) => format!("{m}.{name}"),
                (None, _, _, 0) => format!("{}#{name}", short_path_suffix(rel, 1)),
                (Some(owner), _, _, 1) => {
                    format!("{}#{owner}.{name}", short_path_suffix(rel, 2))
                }
                (None, Some(m), true, 1) => {
                    format!("{}#{m}.{name}", short_path_suffix(rel, 2))
                }
                (None, _, _, 1) => format!("{}#{name}", short_path_suffix(rel, 2)),
                (Some(owner), _, _, 2) => format!("{rel}#{owner}.{name}"),
                (None, Some(m), true, 2) => format!("{rel}#{m}.{name}"),
                (None, _, _, 2) => format!("{rel}#{name}"),
                (None, Some(m), true, _) => format!("{rel}#mod:{m}.{name}"),
                (Some(owner), _, _, _) => format!("{rel}#{owner}.{name}"),
                (None, _, _, _) => format!("{rel}#{name}"),
            };
            sanitize_flow_label(&raw)
        };
        let mut owner_label: HashMap<OwnerKey<'_>, String> = distinct_owners
            .iter()
            .map(|k| (*k, propose_for(k, 0)))
            .collect();
        for depth in [1usize, 2, 3] {
            let mut counts: HashMap<String, usize> = HashMap::new();
            for lbl in owner_label.values() {
                *counts.entry(lbl.clone()).or_insert(0) += 1;
            }
            let colliding: Vec<OwnerKey<'_>> = owner_label
                .iter()
                .filter(|(_, lbl)| counts[*lbl] > 1)
                .map(|(k, _)| *k)
                .collect();
            if colliding.is_empty() {
                break;
            }
            for k in colliding {
                owner_label.insert(k, propose_for(&k, depth));
            }
        }
        for &id in &ids {
            let key = owner_key(&nodes[id]);
            labels[id] = owner_label[&key].clone();
        }
    }
    let mut by_family_lbl: HashMap<LangFamily, HashMap<String, Vec<usize>>> = HashMap::new();
    for (id, lbl) in labels.iter().enumerate() {
        if !lbl.is_empty() {
            by_family_lbl
                .entry(nodes[id].family)
                .or_default()
                .entry(lbl.clone())
                .or_default()
                .push(id);
        }
    }
    for map in by_family_lbl.into_values() {
        let mut used: HashSet<String> = map.keys().cloned().collect();
        let mut colliding: Vec<(String, Vec<usize>)> = map
            .into_iter()
            .filter(|(_, ids)| {
                let first = (owner_key(&nodes[ids[0]]), nodes[ids[0]].name.as_str());
                ids.iter()
                    .skip(1)
                    .any(|&id| (owner_key(&nodes[id]), nodes[id].name.as_str()) != first)
            })
            .collect();
        colliding.sort_by(|a, b| a.0.cmp(&b.0));
        for (lbl, ids) in colliding {
            let mut distinct: Vec<(OwnerKey<'_>, &str)> = Vec::new();
            for &id in &ids {
                let key = (owner_key(&nodes[id]), nodes[id].name.as_str());
                if !distinct.contains(&key) {
                    distinct.push(key);
                }
            }
            distinct.sort_unstable();
            let mut assigned: HashMap<(OwnerKey<'_>, &str), String> = HashMap::new();
            let mut seq = 1usize;
            for key in distinct {
                loop {
                    let cand = format!("{lbl}~{seq}");
                    seq += 1;
                    if used.insert(cand.clone()) {
                        assigned.insert(key, cand);
                        break;
                    }
                }
            }
            for id in ids {
                let key = (owner_key(&nodes[id]), nodes[id].name.as_str());
                labels[id] = assigned[&key].clone();
            }
        }
    }
    labels
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FlowStage {
    Single(usize),
    Group(Vec<usize>),
}

impl FlowStage {
    fn first(&self) -> usize {
        match self {
            FlowStage::Single(u) => *u,
            FlowStage::Group(v) => v[0],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FlowSegment {
    family: LangFamily,
    lang_tag: &'static str,
    stage_labels: Vec<Vec<String>>,
    body: String,
    edge_count: usize,
    depth_hops: usize,
    file_count: usize,
    touches_overflow: bool,
    any_test: bool,
    canonical_key: (String, u32, String),
}

fn render_stage_labels(stages: &[Vec<String>]) -> (String, usize) {
    let mut body = String::new();
    for (idx, group) in stages.iter().enumerate() {
        if idx > 0 {
            body.push_str(" -> ");
        }
        if group.len() == 1 {
            body.push_str(&group[0]);
        } else {
            let is_terminal = idx + 1 == stages.len();
            if !is_terminal {
                body.push('{');
            }
            for (pos, lbl) in group.iter().enumerate() {
                if pos > 0 {
                    body.push_str(", ");
                }
                body.push_str(lbl);
            }
            if !is_terminal {
                body.push('}');
            }
        }
    }
    let edge_count: usize = stages.windows(2).map(|w| w[0].len() * w[1].len()).sum();
    (body, edge_count)
}

fn segment_lang_tag(family: LangFamily, langs: &[LangId]) -> &'static str {
    match family {
        LangFamily::Rust => "rs",
        LangFamily::Python => "py",
        LangFamily::JsTs => {
            if !langs.is_empty() && langs.iter().all(|&l| l == LangId::JavaScript) {
                "js"
            } else {
                "ts"
            }
        }
        LangFamily::Go => "go",
        LangFamily::Java => "java",
        LangFamily::CFamily => {
            if !langs.is_empty() && langs.iter().all(|&l| l == LangId::C) {
                "c"
            } else if !langs.is_empty() && langs.iter().all(|&l| l == LangId::ObjC) {
                "objc"
            } else {
                "cpp"
            }
        }
        LangFamily::CSharp => "cs",
        LangFamily::Ruby => "rb",
        LangFamily::Php => "php",
        LangFamily::Bash => "sh",
        LangFamily::Swift => "swift",
        LangFamily::Kotlin => "kt",
        LangFamily::Scala => "scala",
        LangFamily::Lua => {
            if !langs.is_empty() && langs.iter().all(|&l| l == LangId::Luau) {
                "luau"
            } else {
                "lua"
            }
        }
    }
}

fn node_canon_key<'a>(
    nodes: &'a [NodeInfo],
    labels: &'a [String],
    u: usize,
) -> (&'a str, u32, &'a str) {
    (
        nodes[u].rel_path.as_str(),
        nodes[u].sym_start,
        labels[u].as_str(),
    )
}

fn compress_flow_segments(
    nodes: &[NodeInfo],
    edges: &[(usize, usize, u32)],
    eligible: &[bool],
) -> Vec<FlowSegment> {
    if edges.is_empty() {
        return Vec::new();
    }
    let labels = build_labels(nodes, eligible);

    let n = nodes.len();
    let mut best_for_label: HashMap<(LangFamily, &str), usize> = HashMap::new();
    for i in 0..n {
        if labels[i].is_empty() {
            continue;
        }
        let key = (nodes[i].family, labels[i].as_str());
        let cand_ord = (
            nodes[i].rel_path.as_str(),
            nodes[i].sym_start,
            nodes[i].sym_idx,
        );
        best_for_label
            .entry(key)
            .and_modify(|rep| {
                let cur_ord = (
                    nodes[*rep].rel_path.as_str(),
                    nodes[*rep].sym_start,
                    nodes[*rep].sym_idx,
                );
                if cand_ord < cur_ord {
                    *rep = i;
                }
            })
            .or_insert(i);
    }

    let mut canonical: Vec<usize> = (0..n).collect();
    let mut canon_test: Vec<bool> = nodes.iter().map(|n| n.is_test).collect();
    let mut canon_overflow: Vec<bool> = nodes.iter().map(|n| n.likely_overflow).collect();
    let mut canon_langs: Vec<Vec<LangId>> = nodes.iter().map(|n| vec![n.lang]).collect();

    for i in 0..n {
        if let Some(&rep) = best_for_label.get(&(nodes[i].family, labels[i].as_str())) {
            canonical[i] = rep;
            if i != rep {
                canon_test[rep] &= nodes[i].is_test;
                canon_overflow[rep] |= nodes[i].likely_overflow;
                if !canon_langs[rep].contains(&nodes[i].lang) {
                    canon_langs[rep].push(nodes[i].lang);
                }
            }
        }
    }

    let mut dedup: HashMap<(usize, usize), u32> = HashMap::new();
    for &(u, v, line) in edges {
        let cu = canonical[u];
        let cv = canonical[v];
        if cu == cv || labels[cu].is_empty() || labels[cv].is_empty() {
            continue;
        }
        dedup
            .entry((cu, cv))
            .and_modify(|ln| *ln = (*ln).min(line))
            .or_insert(line);
    }
    if dedup.is_empty() {
        return Vec::new();
    }

    let mut adj: Vec<Vec<(usize, u32)>> = vec![Vec::new(); n];
    let mut rev_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_deg = vec![0usize; n];
    let mut out_deg = vec![0usize; n];

    for ((u, v), line) in dedup {
        adj[u].push((v, line));
        rev_adj[v].push(u);
        out_deg[u] += 1;
        in_deg[v] += 1;
    }
    for list in &mut adj {
        list.sort_by_key(|&(v, line)| (canon_test[v], line, node_canon_key(nodes, &labels, v)));
    }
    for list in &mut rev_adj {
        list.sort_by_key(|&u| (canon_test[u], node_canon_key(nodes, &labels, u)));
    }

    let mut edge_pos: HashMap<(usize, usize), usize> = HashMap::new();
    for (u, list) in adj.iter().enumerate() {
        for (k, &(v, _)) in list.iter().enumerate() {
            edge_pos.insert((u, v), k);
        }
    }

    let mut est_depth = vec![0usize; n];
    for _ in 0..MAX_CHAIN_LEN {
        let prev = est_depth.clone();
        for u in 0..n {
            let mut best = 0usize;
            for &(v, _) in &adj[u] {
                if !canon_test[u] && canon_test[v] {
                    continue;
                }
                best = best.max(1 + prev[v].min(MAX_CHAIN_LEN - 1));
            }
            est_depth[u] = best;
        }
    }

    let mut consumed: Vec<Vec<bool>> = adj.iter().map(|l| vec![false; l.len()]).collect();
    let mut remaining_out = out_deg.clone();
    let mut remaining_in = in_deg.clone();

    let mut order: Vec<usize> = (0..n).filter(|&i| out_deg[i] > 0).collect();
    order.sort_by_key(|&i| {
        (
            canon_test[i],
            in_deg[i] > 0,
            Reverse(est_depth[i]),
            Reverse(canon_overflow[i]),
            node_canon_key(nodes, &labels, i),
        )
    });

    let is_unconsumed = |consumed: &[Vec<bool>], u: usize, v: usize| -> bool {
        edge_pos.get(&(u, v)).is_some_and(|&k| !consumed[u][k])
    };

    let consume_edge = |consumed: &mut [Vec<bool>],
                        remaining_out: &mut [usize],
                        remaining_in: &mut [usize],
                        u: usize,
                        v: usize| {
        let k = edge_pos[&(u, v)];
        debug_assert!(!consumed[u][k]);
        consumed[u][k] = true;
        remaining_out[u] -= 1;
        remaining_in[v] -= 1;
    };

    let pick_diamond = |cur: usize,
                        on_path: &HashSet<usize>,
                        consumed: &[Vec<bool>],
                        remaining_out: &[usize]|
     -> Option<(Vec<usize>, usize)> {
        let mut by_target: HashMap<usize, Vec<(u32, usize)>> = HashMap::new();
        for (k, &(m, line)) in adj[cur].iter().enumerate() {
            if consumed[cur][k]
                || on_path.contains(&m)
                || canon_test[m] != canon_test[cur]
                || remaining_out[m] != 1
            {
                continue;
            }
            let Some(&(w, _)) = adj[m]
                .iter()
                .enumerate()
                .find(|&(mk, _)| !consumed[m][mk])
                .map(|(_, pair)| pair)
            else {
                continue;
            };
            if w == cur || w == m || on_path.contains(&w) {
                continue;
            }
            by_target.entry(w).or_default().push((line, m));
        }

        let mut best: Option<(usize, Vec<(u32, usize)>)> = None;
        for (w, mut mids) in by_target {
            if mids.len() < 2 {
                continue;
            }
            mids.sort_by_key(|&(line, m)| (line, node_canon_key(nodes, &labels, m)));
            mids.truncate(MAX_FANOUT_LEAVES);
            let better = best.as_ref().is_none_or(|(bw, bmids)| {
                (
                    mids.len(),
                    est_depth[w],
                    Reverse(node_canon_key(nodes, &labels, w)),
                ) > (
                    bmids.len(),
                    est_depth[*bw],
                    Reverse(node_canon_key(nodes, &labels, *bw)),
                )
            });
            if better {
                best = Some((w, mids));
            }
        }
        best.map(|(w, mids)| (mids.into_iter().map(|(_, m)| m).collect(), w))
    };

    let pick_next_hop = |cur: usize,
                         on_path: &HashSet<usize>,
                         consumed: &[Vec<bool>],
                         remaining_out: &[usize]|
     -> Option<usize> {
        adj[cur]
            .iter()
            .enumerate()
            .filter(|&(k, _)| !consumed[cur][k])
            .min_by_key(|&(_, &(v, line))| {
                (
                    on_path.contains(&v),
                    remaining_out[v] == 0,
                    Reverse(est_depth[v]),
                    canon_test[v],
                    line,
                    node_canon_key(nodes, &labels, v),
                )
            })
            .map(|(_, &(v, _))| v)
    };

    let extend_chain = |stages: &mut Vec<FlowStage>,
                        mut cur: usize,
                        on_path: &mut HashSet<usize>,
                        consumed: &mut [Vec<bool>],
                        remaining_out: &mut [usize],
                        remaining_in: &mut [usize]| {
        while stages.len() < MAX_CHAIN_LEN && remaining_out[cur] > 0 {
            if stages.len() + 2 <= MAX_CHAIN_LEN
                && let Some((mids, w)) = pick_diamond(cur, on_path, consumed, remaining_out)
            {
                for &m in &mids {
                    consume_edge(consumed, remaining_out, remaining_in, cur, m);
                    consume_edge(consumed, remaining_out, remaining_in, m, w);
                    on_path.insert(m);
                }
                on_path.insert(w);
                stages.push(FlowStage::Group(mids));
                stages.push(FlowStage::Single(w));
                cur = w;
                continue;
            }

            let unconsumed: Vec<(u32, usize)> = adj[cur]
                .iter()
                .enumerate()
                .filter(|&(k, _)| !consumed[cur][k])
                .map(|(_, &(v, line))| (line, v))
                .collect();
            let all_acyclic_leaves = unconsumed.len() >= 2
                && unconsumed
                    .iter()
                    .all(|&(_, v)| remaining_out[v] == 0 && !on_path.contains(&v));
            if all_acyclic_leaves {
                let take = unconsumed.len().min(MAX_FANOUT_LEAVES);
                let mut leaves = Vec::with_capacity(take);
                for &(_, v) in &unconsumed[..take] {
                    consume_edge(consumed, remaining_out, remaining_in, cur, v);
                    leaves.push(v);
                }
                stages.push(FlowStage::Group(leaves));
                break;
            }

            let Some(nxt) = pick_next_hop(cur, on_path, consumed, remaining_out) else {
                break;
            };
            consume_edge(consumed, remaining_out, remaining_in, cur, nxt);
            stages.push(FlowStage::Single(nxt));
            if !on_path.insert(nxt) {
                break;
            }
            cur = nxt;
        }
    };

    let build_segment = |stages: Vec<FlowStage>| -> FlowSegment {
        let stage_labels: Vec<Vec<String>> = stages
            .iter()
            .map(|stage| match stage {
                FlowStage::Single(u) => vec![labels[*u].clone()],
                FlowStage::Group(vs) => vs.iter().map(|&u| labels[u].clone()).collect(),
            })
            .collect();
        let (body, edge_count) = render_stage_labels(&stage_labels);
        let depth_hops = stages.len().saturating_sub(1);
        let anchor = stages[0].first();
        let family = nodes[anchor].family;

        let mut files: HashSet<&str> = HashSet::new();
        let mut langs: Vec<LangId> = Vec::new();
        let mut touches_overflow = false;
        let mut any_test = false;

        for stage in &stages {
            match stage {
                FlowStage::Single(u) => {
                    files.insert(nodes[*u].rel_path.as_str());
                    touches_overflow |= canon_overflow[*u];
                    any_test |= canon_test[*u];
                    for &l in &canon_langs[*u] {
                        if !langs.contains(&l) {
                            langs.push(l);
                        }
                    }
                }
                FlowStage::Group(vs) => {
                    for &u in vs {
                        files.insert(nodes[u].rel_path.as_str());
                        touches_overflow |= canon_overflow[u];
                        any_test |= canon_test[u];
                        for &l in &canon_langs[u] {
                            if !langs.contains(&l) {
                                langs.push(l);
                            }
                        }
                    }
                }
            }
        }

        FlowSegment {
            family,
            lang_tag: segment_lang_tag(family, &langs),
            stage_labels,
            canonical_key: (
                nodes[anchor].rel_path.clone(),
                nodes[anchor].sym_start,
                body.clone(),
            ),
            body,
            edge_count,
            depth_hops,
            file_count: files.len(),
            touches_overflow,
            any_test,
        }
    };

    let mut segments: Vec<FlowSegment> = Vec::new();
    for &start in &order {
        while remaining_out[start] > 0 {
            let mut on_path: HashSet<usize> = HashSet::new();
            on_path.insert(start);

            if let Some((mids, w)) = pick_diamond(start, &on_path, &consumed, &remaining_out) {
                for &m in &mids {
                    consume_edge(
                        &mut consumed,
                        &mut remaining_out,
                        &mut remaining_in,
                        start,
                        m,
                    );
                    consume_edge(&mut consumed, &mut remaining_out, &mut remaining_in, m, w);
                    on_path.insert(m);
                }
                on_path.insert(w);
                let mut stages = vec![
                    FlowStage::Single(start),
                    FlowStage::Group(mids),
                    FlowStage::Single(w),
                ];
                extend_chain(
                    &mut stages,
                    w,
                    &mut on_path,
                    &mut consumed,
                    &mut remaining_out,
                    &mut remaining_in,
                );
                segments.push(build_segment(stages));
                continue;
            }

            let unconsumed_targets: Vec<usize> = adj[start]
                .iter()
                .enumerate()
                .filter(|&(k, _)| !consumed[start][k])
                .map(|(_, &(v, _))| v)
                .collect();
            let all_leaves = unconsumed_targets.len() >= 2
                && unconsumed_targets.iter().all(|&v| remaining_out[v] == 0);
            if all_leaves {
                let take = unconsumed_targets.len().min(MAX_FANOUT_LEAVES);
                let leaves: Vec<usize> = unconsumed_targets[..take].to_vec();
                for &v in &leaves {
                    consume_edge(
                        &mut consumed,
                        &mut remaining_out,
                        &mut remaining_in,
                        start,
                        v,
                    );
                }
                segments.push(build_segment(vec![
                    FlowStage::Single(start),
                    FlowStage::Group(leaves),
                ]));
                continue;
            }

            if remaining_in[start] == 0
                && let Some(h) = pick_next_hop(start, &on_path, &consumed, &remaining_out)
                && (remaining_out[start] == 1 || remaining_out[h] > 0)
            {
                let mut callers: Vec<usize> = rev_adj[h]
                    .iter()
                    .copied()
                    .filter(|&r| {
                        r != h
                            && is_unconsumed(&consumed, r, h)
                            && remaining_in[r] == 0
                            && canon_test[r] == canon_test[start]
                            && (remaining_out[r] == 1 || remaining_out[h] > 0)
                    })
                    .collect();
                if callers.len() >= 2 {
                    callers.sort_by_key(|&r| {
                        (
                            Reverse(canon_overflow[r]),
                            node_canon_key(nodes, &labels, r),
                        )
                    });
                    if callers.len() > MAX_FANIN_CALLERS {
                        if let Some(pos) = callers.iter().position(|&r| r == start)
                            && pos >= MAX_FANIN_CALLERS
                        {
                            callers.swap(MAX_FANIN_CALLERS - 1, pos);
                        }
                        callers.truncate(MAX_FANIN_CALLERS);
                    }
                    callers.sort_by_key(|&r| node_canon_key(nodes, &labels, r));
                    let mut fanin_path: HashSet<usize> = HashSet::new();
                    for &r in &callers {
                        consume_edge(&mut consumed, &mut remaining_out, &mut remaining_in, r, h);
                        fanin_path.insert(r);
                    }
                    fanin_path.insert(h);
                    let mut stages = vec![FlowStage::Group(callers), FlowStage::Single(h)];
                    extend_chain(
                        &mut stages,
                        h,
                        &mut fanin_path,
                        &mut consumed,
                        &mut remaining_out,
                        &mut remaining_in,
                    );
                    segments.push(build_segment(stages));
                    continue;
                }
            }

            let mut stages = vec![FlowStage::Single(start)];
            extend_chain(
                &mut stages,
                start,
                &mut on_path,
                &mut consumed,
                &mut remaining_out,
                &mut remaining_in,
            );
            if stages.len() >= 2 {
                segments.push(build_segment(stages));
            }
        }
    }

    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct SegRankKey<'a> {
        any_test: bool,
        priority_bucket: Reverse<bool>,
        depth_hops: Reverse<usize>,
        touches_overflow: Reverse<bool>,
        file_count: Reverse<usize>,
        edge_count: Reverse<usize>,
        canonical: &'a (String, u32, String),
    }

    fn rank_key(s: &FlowSegment) -> SegRankKey<'_> {
        SegRankKey {
            any_test: s.any_test,
            priority_bucket: Reverse(s.depth_hops >= 2 || s.file_count >= 2 || s.touches_overflow),
            depth_hops: Reverse(s.depth_hops),
            touches_overflow: Reverse(s.touches_overflow),
            file_count: Reverse(s.file_count),
            edge_count: Reverse(s.edge_count),
            canonical: &s.canonical_key,
        }
    }

    segments.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
    segments
}

fn body_has_any_wanted(
    body_slice: &[u8],
    wanted: &HashSet<&str>,
    skip_only_name: Option<&str>,
    lang: LangId,
) -> bool {
    if wanted.len() <= 8 || matches!(lang, LangId::ObjC | LangId::Bash) {
        return wanted.iter().any(|&name| {
            if skip_only_name == Some(name) {
                return false;
            }
            let needle = if lang == LangId::ObjC {
                name.split(':').next().unwrap_or(name)
            } else {
                name
            };
            !needle.is_empty() && memchr::memmem::find(body_slice, needle.as_bytes()).is_some()
        });
    }
    for &name in wanted {
        if skip_only_name == Some(name) {
            continue;
        }
        if name.bytes().any(|b| !is_word(b) && b != b'$')
            && memchr::memmem::find(body_slice, name.as_bytes()).is_some()
        {
            return true;
        }
    }
    let mut i = 0usize;
    while i < body_slice.len() {
        let b = body_slice[i];
        if is_word(b) || b == b'$' {
            let start = i;
            i += 1;
            while i < body_slice.len() && (is_word(body_slice[i]) || body_slice[i] == b'$') {
                i += 1;
            }
            if let Ok(tok) = std::str::from_utf8(&body_slice[start..i])
                && skip_only_name != Some(tok)
                && wanted.contains(tok)
            {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn estimate_line_tokens(e: &Engine, line: &mut String) -> usize {
    line.push('\n');
    let est = e.estimate(line.as_bytes());
    line.pop();
    est
}

fn trim_preserving_order(
    initial: &[Vec<String>],
    try_render: &impl Fn(&[Vec<String>]) -> Option<(String, usize)>,
) -> Option<(String, usize)> {
    let mut stages = initial.to_vec();
    while let Some((idx, _)) = stages
        .iter()
        .enumerate()
        .filter(|(_, g)| g.len() > 1)
        .max_by_key(|(idx, g)| (g.len(), *idx))
    {
        stages[idx].pop();
        if let Some(fit) = try_render(&stages) {
            return Some(fit);
        }
    }
    while stages.len() > 2 {
        stages.pop();
        if let Some(fit) = try_render(&stages) {
            return Some(fit);
        }
    }
    None
}

fn trim_dropping_longest(
    initial: &[Vec<String>],
    try_render: &impl Fn(&[Vec<String>]) -> Option<(String, usize)>,
) -> Option<(String, usize)> {
    let mut stages = initial.to_vec();
    while let Some((idx, _)) = stages
        .iter()
        .enumerate()
        .filter(|(_, g)| g.len() > 1)
        .max_by_key(|(idx, g)| (g.len(), *idx))
    {
        if let Some((drop_pos, _)) = stages[idx]
            .iter()
            .enumerate()
            .max_by_key(|(pos, lbl)| (lbl.len(), *pos))
        {
            stages[idx].remove(drop_pos);
        }
        if let Some(fit) = try_render(&stages) {
            return Some(fit);
        }
    }
    while stages.len() > 2 {
        let first_len = stages
            .first()
            .and_then(|g| g.first())
            .map_or(0, String::len);
        let last_len = stages.last().and_then(|g| g.first()).map_or(0, String::len);
        if first_len > last_len {
            stages.remove(0);
        } else {
            stages.pop();
        }
        if let Some(fit) = try_render(&stages) {
            return Some(fit);
        }
    }
    None
}

fn fit_first_segment(
    e: &Engine,
    seg: &FlowSegment,
    use_tags: bool,
    byte_cap: usize,
    token_cap: usize,
) -> Option<(String, usize)> {
    let tag_extra = if use_tags { seg.lang_tag.len() + 3 } else { 0 };
    let try_render = |st: &[Vec<String>]| -> Option<(String, usize)> {
        if st.len() < 2 {
            return None;
        }
        let (body, edges) = render_stage_labels(st);
        let mut line = String::with_capacity(6 + body.len() + tag_extra + 1);
        line.push_str("flow: ");
        line.push_str(&body);
        if use_tags {
            line.push_str(" (");
            line.push_str(seg.lang_tag);
            line.push(')');
        }
        if line.len() < byte_cap && estimate_line_tokens(e, &mut line) <= token_cap {
            Some((body, edges))
        } else {
            None
        }
    };
    trim_preserving_order(&seg.stage_labels, &try_render)
        .or_else(|| trim_dropping_longest(&seg.stage_labels, &try_render))
}

fn pack_flow_line(
    e: &Engine,
    segments: &[FlowSegment],
    total_edges: usize,
    use_tags: bool,
    byte_cap: usize,
    token_cap: usize,
) -> Option<(String, usize)> {
    let mut line = String::from("flow: ");
    let mut shown_segments = 0usize;
    let mut shown_edges = 0usize;
    let mut first_family: Option<LangFamily> = None;
    let mut shown_families: HashSet<LangFamily> = HashSet::new();

    for seg in segments {
        if shown_segments >= MAX_FLOW_SEGMENTS {
            break;
        }
        if !use_tags
            && let Some(first_fam) = first_family
            && seg.family != first_fam
        {
            continue;
        }
        let sep_len = if shown_segments > 0 { 2 } else { 0 };
        let tag_extra = if use_tags { seg.lang_tag.len() + 3 } else { 0 };
        let fits_bytes = line.len() + sep_len + seg.body.len() + tag_extra < byte_cap;
        if fits_bytes {
            let prev_len = line.len();
            if shown_segments > 0 {
                line.push_str("; ");
            }
            line.push_str(&seg.body);
            if use_tags {
                line.push_str(" (");
                line.push_str(seg.lang_tag);
                line.push(')');
            }
            if estimate_line_tokens(e, &mut line) <= token_cap {
                shown_segments += 1;
                shown_edges += seg.edge_count;
                first_family.get_or_insert(seg.family);
                shown_families.insert(seg.family);
                continue;
            }
            line.truncate(prev_len);
        }
        if shown_segments == 0 {
            if let Some((shrunk_body, shrunk_edges)) =
                fit_first_segment(e, seg, use_tags, byte_cap, token_cap)
            {
                line.push_str(&shrunk_body);
                if use_tags {
                    line.push_str(" (");
                    line.push_str(seg.lang_tag);
                    line.push(')');
                }
                shown_segments = 1;
                shown_edges = shrunk_edges;
                first_family.get_or_insert(seg.family);
                shown_families.insert(seg.family);
            }
            continue;
        }
    }

    if shown_segments == 0 {
        return None;
    }

    let hidden_edges = total_edges.saturating_sub(shown_edges);
    if hidden_edges > 0 {
        let suffix = format!("; +{hidden_edges}");
        if line.len() + suffix.len() < byte_cap {
            let prev_len = line.len();
            line.push_str(&suffix);
            if estimate_line_tokens(e, &mut line) > token_cap {
                line.truncate(prev_len);
            }
        }
    }
    line.push('\n');
    Some((line, shown_families.len()))
}

struct FileCallers {
    file_idx: usize,
    rel_path: String,
    all_test: bool,
    likely_overflow: bool,
    caller_ids: Vec<usize>,
}

struct ParseWork {
    file_idx: usize,
    lang: LangId,
    family: LangFamily,
    min_byte: usize,
    max_byte: usize,
    sym_to_node: HashMap<usize, usize>,
}

fn select_canonical_parse_work(
    parsed_files: &[FlowFile<'_>],
    nodes: &[NodeInfo],
    eligible: &[bool],
    targets_by_family: &HashMap<(LangFamily, &str), Vec<usize>>,
    names_by_family: &HashMap<LangFamily, HashSet<&str>>,
    mut file_callers: Vec<FileCallers>,
) -> Vec<ParseWork> {
    file_callers.sort_by(|a, b| {
        (a.all_test, Reverse(a.likely_overflow), a.rel_path.as_str()).cmp(&(
            b.all_test,
            Reverse(b.likely_overflow),
            b.rel_path.as_str(),
        ))
    });

    let mut work: Vec<ParseWork> = Vec::new();
    let mut parse_bytes = 0usize;

    for fc in file_callers {
        let active_callers: Vec<usize> = fc
            .caller_ids
            .into_iter()
            .filter(|&cid| eligible[cid])
            .collect();
        if active_callers.is_empty() {
            continue;
        }
        let ff = &parsed_files[fc.file_idx];
        let lang = nodes[active_callers[0]].lang;
        let family = nodes[active_callers[0]].family;
        let Some(wanted) = names_by_family.get(&family) else {
            continue;
        };

        let mut sym_to_node: HashMap<usize, usize> = HashMap::with_capacity(active_callers.len());
        let mut min_byte = usize::MAX;
        let mut max_byte = 0usize;
        for &cid in &active_callers {
            let sym_idx = nodes[cid].sym_idx;
            sym_to_node.insert(sym_idx, cid);
            let sym = &ff.outline.symbols[sym_idx];
            let a = ff.src.offset_of_line(sym.def as usize);
            let b = ff
                .src
                .offset_of_line(sym.end as usize + 1)
                .min(ff.src.data.len());
            min_byte = min_byte.min(a);
            max_byte = max_byte.max(b);
        }
        if min_byte >= max_byte {
            continue;
        }
        let skip_only_name = if active_callers.len() == 1 {
            let cname = nodes[active_callers[0]].name.as_str();
            let cands = targets_by_family.get(&(family, cname));
            (cands.is_some_and(|c| c.len() == 1 && c[0] == active_callers[0])).then_some(cname)
        } else {
            None
        };
        let body_slice = &ff.src.data[min_byte..max_byte];
        if !body_has_any_wanted(body_slice, wanted, skip_only_name, lang) {
            continue;
        }
        if parse_bytes.saturating_add(ff.src.data.len()) > MAX_FLOW_PARSE_BYTES {
            continue;
        }
        parse_bytes = parse_bytes.saturating_add(ff.src.data.len());
        work.push(ParseWork {
            file_idx: fc.file_idx,
            lang,
            family,
            min_byte,
            max_byte,
            sym_to_node,
        });
    }
    work
}

/// Build the additive `flow: ...` line for `search` using ONLY already-parsed
/// files (`SearchEntry::Parsed`). Returns `None` when silent (`F1`).
pub fn build_search_flow(
    e: &Engine,
    parsed_files: &[FlowFile<'_>],
    budget_tokens: usize,
    max_bytes: usize,
) -> Option<String> {
    if e.limits.expired() {
        return None;
    }
    let byte_cap = MAX_FLOW_BYTES.min(max_bytes / 6);
    let token_cap = MAX_FLOW_TOKENS.min(budget_tokens / 5);
    if byte_cap < 10 || token_cap == 0 {
        return None;
    }

    let mut nodes: Vec<NodeInfo> = Vec::new();
    let mut file_callers: Vec<FileCallers> = Vec::new();

    for (file_idx, ff) in parsed_files.iter().enumerate() {
        let Some(lang) = ff.src.lang else {
            continue;
        };
        let Some(family) = lang_family(lang) else {
            continue;
        };
        if ff.def_syms.is_empty() || is_type_stub_path(ff.path) {
            continue;
        }
        let rel_path = e.ws.display(ff.path);
        let dir_path = dir_of_rel(&rel_path);
        let mut sym_ids: Vec<usize> = ff.def_syms.clone();
        sym_ids.sort_unstable();
        sym_ids.dedup();
        let mut callers_here = Vec::new();

        for sym_idx in sym_ids {
            if sym_idx >= ff.outline.symbols.len() {
                continue;
            }
            let sym = &ff.outline.symbols[sym_idx];
            if !is_flow_callable(sym.kind)
                || sym.name.is_empty()
                || is_forward_decl(ff.src, sym, lang)
            {
                continue;
            }
            let id = nodes.len();
            let is_test =
                symbol_is_test_chain(ff.outline, sym_idx) || crate::trace::is_test_path(&rel_path);
            nodes.push(NodeInfo {
                id,
                sym_idx,
                lang,
                family,
                name: sym.name.clone(),
                type_owner: type_owner(ff.outline, sym_idx),
                mod_owner: module_name_of(ff.src, ff.outline, sym_idx, ff.path),
                receiver_var: go_receiver_var(ff.src, sym, lang),
                is_target: true,
                is_test,
                likely_overflow: ff.likely_overflow,
                sym_start: sym.start,
                rel_path: rel_path.clone(),
                dir_path: dir_path.clone(),
            });
            callers_here.push(id);
        }
        if !callers_here.is_empty() {
            let all_test = callers_here.iter().all(|&id| nodes[id].is_test);
            file_callers.push(FileCallers {
                file_idx,
                rel_path,
                all_test,
                likely_overflow: ff.likely_overflow,
                caller_ids: callers_here,
            });
        }
    }

    if nodes.len() < 2 || file_callers.is_empty() {
        return None;
    }

    let mut family_has_prod: HashMap<LangFamily, bool> = HashMap::new();
    for n in &nodes {
        if !n.is_test {
            family_has_prod.insert(n.family, true);
        }
    }
    let eligible: Vec<bool> = nodes
        .iter()
        .map(|n| !family_has_prod.get(&n.family).copied().unwrap_or(false) || !n.is_test)
        .collect();

    let mut family_counts: HashMap<LangFamily, usize> = HashMap::new();
    for (i, n) in nodes.iter().enumerate() {
        if eligible[i] {
            *family_counts.entry(n.family).or_insert(0) += 1;
        }
    }
    if !family_counts.values().any(|&c| c >= 2) {
        return None;
    }

    let mut targets_by_family: HashMap<(LangFamily, &str), Vec<usize>> = HashMap::new();
    let mut names_by_family: HashMap<LangFamily, HashSet<&str>> = HashMap::new();
    for n in &nodes {
        if eligible[n.id] && n.is_target && family_counts.get(&n.family).copied().unwrap_or(0) >= 2
        {
            targets_by_family
                .entry((n.family, n.name.as_str()))
                .or_default()
                .push(n.id);
            names_by_family
                .entry(n.family)
                .or_default()
                .insert(n.name.as_str());
        }
    }

    let work = select_canonical_parse_work(
        parsed_files,
        &nodes,
        &eligible,
        &targets_by_family,
        &names_by_family,
        file_callers,
    );
    if work.is_empty() {
        return None;
    }

    let extract_work = |w: &ParseWork| -> Vec<(usize, usize, u32)> {
        if e.limits.expired() {
            return Vec::new();
        }
        let ff = &parsed_files[w.file_idx];
        let Some(wanted) = names_by_family.get(&w.family) else {
            return Vec::new();
        };
        let Some(tree) = parse_tree_safe(w.lang, &ff.src.data, Some(&e.limits)) else {
            return Vec::new();
        };
        let raw_calls = extract_code_calls(
            ff.src,
            ff.outline,
            &tree,
            w.lang,
            wanted,
            Some((w.min_byte, w.max_byte)),
        );
        let mut local_edges = Vec::new();
        for call in raw_calls {
            let Some(caller_sym) = innermost_callable_at(ff.outline, call.line0, false) else {
                continue;
            };
            let Some(&caller_id) = w.sym_to_node.get(&caller_sym) else {
                continue;
            };
            let caller = &nodes[caller_id];
            let Some(cands) = targets_by_family.get(&(w.family, call.name.as_str())) else {
                continue;
            };
            if let Some(target_id) =
                resolve_call_target(caller, &call.name, &call.qual, cands, &nodes, false)
            {
                local_edges.push((caller_id, target_id, call.line0));
            }
        }
        local_edges
    };

    let raw_edges: Vec<(usize, usize, u32)> = if work.len() >= 4 {
        work.par_iter().flat_map(extract_work).collect()
    } else {
        work.iter().flat_map(extract_work).collect()
    };
    if e.limits.expired() {
        return None;
    }

    let mut edge_map: HashMap<(usize, usize), u32> = HashMap::new();
    for (u, v, ln) in raw_edges {
        edge_map
            .entry((u, v))
            .and_modify(|cur| *cur = (*cur).min(ln))
            .or_insert(ln);
    }

    if edge_map.is_empty() {
        return None;
    }

    let mut edges: Vec<(usize, usize, u32)> = edge_map
        .into_iter()
        .map(|((u, v), ln)| (u, v, ln))
        .collect();
    edges.sort_by_key(|&(u, v, ln)| (u, v, ln));

    let segments = compress_flow_segments(&nodes, &edges, &eligible);
    if segments.is_empty() {
        return None;
    }
    let total_edges: usize = segments.iter().map(|s| s.edge_count).sum();
    let distinct_families: HashSet<LangFamily> = segments.iter().map(|s| s.family).collect();
    if distinct_families.len() >= 2
        && let Some((line, shown_fams)) =
            pack_flow_line(e, &segments, total_edges, true, byte_cap, token_cap)
        && shown_fams >= 2
    {
        return Some(line);
    }
    pack_flow_line(e, &segments, total_edges, false, byte_cap, token_cap).map(|(line, _)| line)
}

/// Extract same-file `(line0, callee_display)` call hints for collapsed code
/// views (`[skeleton]` and `[outline]`). Zero disk reads.
pub fn same_file_call_hints(
    src: &Source,
    outline: &Outline,
    tree: Option<&Tree>,
) -> Vec<(u32, String)> {
    same_file_call_hints_bounded(src, outline, tree, None)
}

/// Like [`same_file_call_hints`], respecting wall-clock deadline and cancellation.
pub fn same_file_call_hints_bounded(
    src: &Source,
    outline: &Outline,
    tree: Option<&Tree>,
    limits: Option<&Limits>,
) -> Vec<(u32, String)> {
    if limits.is_some_and(Limits::expired) {
        return Vec::new();
    }
    if tree.is_none() && src.data.len() > MAX_FLOW_PARSE_BYTES {
        return Vec::new();
    }
    let Some(lang) = src.lang else {
        return Vec::new();
    };
    let Some(family) = lang_family(lang) else {
        return Vec::new();
    };
    if outline.symbols.len() < 2 {
        return Vec::new();
    }

    let rel_path = src.path.to_string_lossy().into_owned();
    let dir_path = dir_of_rel(&rel_path);
    let mut nodes: Vec<NodeInfo> = Vec::with_capacity(outline.symbols.len());
    let mut sym_to_node: HashMap<usize, usize> = HashMap::new();

    for (sym_idx, sym) in outline.symbols.iter().enumerate() {
        if !is_hint_caller(sym.kind) || sym.name.is_empty() {
            continue;
        }
        let id = nodes.len();
        sym_to_node.insert(sym_idx, id);
        nodes.push(NodeInfo {
            id,
            sym_idx,
            lang,
            family,
            name: sym.name.clone(),
            type_owner: type_owner(outline, sym_idx),
            mod_owner: module_name_of(src, outline, sym_idx, &src.path),
            receiver_var: go_receiver_var(src, sym, lang),
            is_target: is_flow_callable(sym.kind),
            is_test: symbol_is_test_chain(outline, sym_idx),
            likely_overflow: false,
            sym_start: sym.start,
            rel_path: rel_path.clone(),
            dir_path: dir_path.clone(),
        });
    }

    if nodes.len() < 2 {
        return Vec::new();
    }

    let mut targets_by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut wanted: HashSet<&str> = HashSet::new();
    for n in &nodes {
        if n.is_target {
            targets_by_name
                .entry(n.name.as_str())
                .or_default()
                .push(n.id);
            wanted.insert(n.name.as_str());
        }
    }
    if wanted.is_empty() {
        return Vec::new();
    }

    let owned_tree;
    let tree_ref = match tree {
        Some(t) => t,
        None => {
            let Some(t) = parse_tree_safe(lang, &src.data, limits) else {
                return Vec::new();
            };
            owned_tree = t;
            &owned_tree
        }
    };

    let raw_calls = extract_code_calls(src, outline, tree_ref, lang, &wanted, None);
    let mut hints: Vec<(u32, String)> = Vec::new();

    for call in raw_calls {
        let Some(caller_sym) = innermost_callable_at(outline, call.line0, true) else {
            continue;
        };
        let Some(&caller_id) = sym_to_node.get(&caller_sym) else {
            continue;
        };
        let caller = &nodes[caller_id];
        let Some(cands) = targets_by_name.get(call.name.as_str()) else {
            continue;
        };
        if let Some(target_id) =
            resolve_call_target(caller, &call.name, &call.qual, cands, &nodes, true)
        {
            let target = &nodes[target_id];
            let label = if cands.len() > 1
                && let Some(owner) = target.type_owner.as_deref()
                && target.type_owner != caller.type_owner
            {
                format!("{owner}.{}", target.name)
            } else {
                target.name.clone()
            };
            hints.push((call.line0, label));
        }
    }

    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_node(
        id: usize,
        name: &str,
        file_idx: usize,
        owner: Option<&str>,
        is_test: bool,
    ) -> NodeInfo {
        NodeInfo {
            id,
            sym_idx: id,
            lang: LangId::Rust,
            family: LangFamily::Rust,
            name: name.to_string(),
            type_owner: owner.map(String::from),
            mod_owner: Some(format!("f{file_idx}")),
            receiver_var: None,
            is_target: true,
            is_test,
            likely_overflow: false,
            sym_start: (id as u32) * 10,
            rel_path: format!("src/f{file_idx}.rs"),
            dir_path: "src".to_string(),
        }
    }

    fn parse_segment_edges(raw: &str) -> Result<Vec<(String, String)>, String> {
        const VALID_TAGS: &[&str] = &[
            "rs", "py", "ts", "js", "go", "java", "c", "cpp", "objc", "cs", "rb", "php", "sh",
            "swift", "kt", "scala", "lua", "luau",
        ];
        let mut s = raw.trim();
        if let Some(open) = s.rfind(" (")
            && s.ends_with(')')
        {
            let tag = &s[open + 2..s.len() - 1];
            if VALID_TAGS.contains(&tag) {
                s = &s[..open];
            } else {
                return Err(format!("invalid language tag ({tag}) in `{raw}`"));
            }
        }
        let stage_strs: Vec<&str> = s.split(" -> ").collect();
        if stage_strs.len() < 2 {
            return Err(format!("segment lacks arrow: `{raw}`"));
        }
        let mut stages: Vec<Vec<String>> = Vec::with_capacity(stage_strs.len());
        for (idx, st) in stage_strs.iter().enumerate() {
            let is_last = idx + 1 == stage_strs.len();
            if st.starts_with('{') || st.ends_with('}') {
                if !(st.starts_with('{') && st.ends_with('}')) {
                    return Err(format!("unbalanced braces in stage `{st}` of `{raw}`"));
                }
                let inner = &st[1..st.len() - 1];
                if inner.contains('{') || inner.contains('}') || inner.contains("->") {
                    return Err(format!("nested syntax inside braces `{st}` of `{raw}`"));
                }
                let items: Vec<String> = inner.split(", ").map(|t| t.trim().to_string()).collect();
                if items.len() < 2 || items.iter().any(String::is_empty) {
                    return Err(format!("brace group must have >= 2 labels: `{st}`"));
                }
                stages.push(items);
            } else if st.contains(", ") {
                if !is_last {
                    return Err(format!(
                        "unbraced comma list in non-final stage `{st}` of `{raw}`"
                    ));
                }
                if st.contains('{') || st.contains('}') {
                    return Err(format!("stray brace in terminal fan-out `{st}` of `{raw}`"));
                }
                let items: Vec<String> = st.split(", ").map(|t| t.trim().to_string()).collect();
                if items.len() < 2 || items.iter().any(String::is_empty) {
                    return Err(format!("fan-out must have >= 2 labels: `{st}`"));
                }
                stages.push(items);
            } else {
                if st.is_empty() || st.contains('{') || st.contains('}') || st.contains(',') {
                    return Err(format!("invalid singleton label `{st}` in `{raw}`"));
                }
                stages.push(vec![(*st).to_string()]);
            }
        }
        let mut out = Vec::new();
        for w in stages.windows(2) {
            if w[0].len() > 1 && w[1].len() > 1 {
                return Err(format!("ambiguous Group -> Group transition in `{raw}`"));
            }
            for u in &w[0] {
                for v in &w[1] {
                    out.push((u.clone(), v.clone()));
                }
            }
        }
        Ok(out)
    }

    fn parse_flow_line_edges(line: &str) -> Result<Vec<(String, String)>, String> {
        let body = line
            .strip_prefix("flow: ")
            .ok_or_else(|| format!("missing `flow: ` prefix: `{line}`"))?
            .trim_end_matches('\n');
        let mut out = Vec::new();
        let parts: Vec<&str> = body.split("; ").collect();
        for (idx, part) in parts.iter().enumerate() {
            if idx + 1 == parts.len() && part.starts_with('+') && !part.contains(" -> ") {
                part[1..]
                    .parse::<usize>()
                    .map_err(|_| format!("invalid overflow suffix `{part}`"))?;
                continue;
            }
            out.extend(parse_segment_edges(part)?);
        }
        Ok(out)
    }

    fn verify_round_trip(nodes: &[NodeInfo], edges: &[(usize, usize, u32)], segs: &[FlowSegment]) {
        let mut expected: HashSet<(String, String)> = HashSet::new();
        for &(u, v, _) in edges {
            if u != v {
                expected.insert((nodes[u].name.clone(), nodes[v].name.clone()));
            }
        }
        let mut parsed: Vec<(String, String)> = Vec::new();
        let mut total_reported = 0usize;
        for seg in segs {
            let e = parse_segment_edges(&seg.body)
                .unwrap_or_else(|err| panic!("grammar error: {err} (segs={segs:?})"));
            assert_eq!(
                e.len(),
                seg.edge_count,
                "reported edge_count mismatch for `{}`",
                seg.body
            );
            total_reported += seg.edge_count;
            parsed.extend(e);
        }
        assert_eq!(
            total_reported,
            expected.len(),
            "edge count mismatch: segs={segs:?}"
        );
        let parsed_set: HashSet<(String, String)> = parsed.iter().cloned().collect();
        assert_eq!(
            parsed.len(),
            parsed_set.len(),
            "duplicate rendered edge in segs={segs:?}"
        );
        assert_eq!(
            parsed_set, expected,
            "fabricated or missing edge in segs={segs:?}"
        );
    }

    fn mk_source(path: &str, bytes: &[u8]) -> Source {
        Source::from_bytes(
            std::path::PathBuf::from(path),
            bytes.to_vec(),
            crate::source::Stamp {
                len: bytes.len() as u64,
                mtime_ns: 0,
                ino: 0,
                dev: 0,
            },
        )
    }

    #[test]
    fn lang_family_partitions_code_and_excludes_structured_data() {
        let all_langs = [
            LangId::Rust,
            LangId::Python,
            LangId::JavaScript,
            LangId::TypeScript,
            LangId::Tsx,
            LangId::Go,
            LangId::Java,
            LangId::C,
            LangId::Cpp,
            LangId::CSharp,
            LangId::Ruby,
            LangId::Php,
            LangId::Bash,
            LangId::Swift,
            LangId::Kotlin,
            LangId::Scala,
            LangId::Lua,
            LangId::Luau,
            LangId::ObjC,
            LangId::Markdown,
            LangId::AsciiDoc,
            LangId::Json,
            LangId::Yaml,
            LangId::Toml,
        ];
        for lang in all_langs {
            assert_eq!(
                lang_family(lang).is_some(),
                lang.grammar().is_some(),
                "lang_family mismatch for {lang:?}"
            );
            assert_eq!(
                lang_family(lang).is_none(),
                lang.is_structured_data(),
                "structured-data exclusion mismatch for {lang:?}"
            );
        }
        assert_eq!(
            lang_family(LangId::JavaScript),
            lang_family(LangId::TypeScript)
        );
        assert_eq!(lang_family(LangId::TypeScript), lang_family(LangId::Tsx));
        assert_eq!(lang_family(LangId::C), lang_family(LangId::Cpp));
        assert_eq!(lang_family(LangId::Cpp), lang_family(LangId::ObjC));
        assert_eq!(lang_family(LangId::Lua), lang_family(LangId::Luau));
        assert_ne!(lang_family(LangId::Rust), lang_family(LangId::Python));
        assert_ne!(lang_family(LangId::Go), lang_family(LangId::TypeScript));
        assert!(
            GENERIC_MEMBER_NAMES.windows(2).all(|w| w[0] < w[1]),
            "GENERIC_MEMBER_NAMES must be strictly sorted for binary_search"
        );
        for (label, list) in [
            ("JS_STDLIB_QUALS", JS_STDLIB_QUALS),
            ("GO_STDLIB_QUALS", GO_STDLIB_QUALS),
            ("PY_STDLIB_QUALS", PY_STDLIB_QUALS),
            ("JAVA_STDLIB_QUALS", JAVA_STDLIB_QUALS),
        ] {
            assert!(
                list.windows(2).all(|w| w[0] < w[1]),
                "{label} must be strictly sorted for binary_search"
            );
        }
        assert!(
            is_generic_member("Get") && is_generic_member("toString") && is_generic_member("catch")
        );
        assert!(!is_generic_member("error") && !is_generic_member("AbortWithStatus"));
    }

    #[test]
    fn exhaustive_all_3_and_4_node_digraphs_sound_complete_and_deterministic() {
        let nodes3 = vec![
            mk_node(0, "a", 0, None, false),
            mk_node(1, "b", 1, None, false),
            mk_node(2, "c", 2, None, false),
        ];
        let pairs3 = [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)];
        let ok3 = vec![true; 3];
        for mask in 0u32..(1 << 6) {
            let mut edges = Vec::new();
            for (bit, &(u, v)) in pairs3.iter().enumerate() {
                if (mask & (1 << bit)) != 0 {
                    edges.push((u, v, (bit as u32) + 1));
                }
            }
            let segs = compress_flow_segments(&nodes3, &edges, &ok3);
            verify_round_trip(&nodes3, &edges, &segs);
            assert_eq!(segs, compress_flow_segments(&nodes3, &edges, &ok3));
        }

        let nodes4 = vec![
            mk_node(0, "a", 0, None, false),
            mk_node(1, "b", 1, None, false),
            mk_node(2, "c", 2, None, false),
            mk_node(3, "d", 3, None, false),
        ];
        let mut pairs4 = Vec::with_capacity(12);
        for u in 0..4 {
            for v in 0..4 {
                if u != v {
                    pairs4.push((u, v));
                }
            }
        }
        let ok4 = vec![true; 4];
        for mask in 0u32..(1 << 12) {
            let mut edges = Vec::new();
            for (bit, &(u, v)) in pairs4.iter().enumerate() {
                if (mask & (1 << bit)) != 0 {
                    edges.push((u, v, (bit as u32) + 1));
                }
            }
            let segs = compress_flow_segments(&nodes4, &edges, &ok4);
            verify_round_trip(&nodes4, &edges, &segs);
        }
    }

    #[test]
    fn cycles_self_loops_figure_8_and_cliques_terminate_and_conserve_edges() {
        let nodes = vec![
            mk_node(0, "a", 0, None, false),
            mk_node(1, "b", 1, None, false),
            mk_node(2, "c", 2, None, false),
            mk_node(3, "d", 3, None, false),
        ];
        let ok = vec![true; 4];

        assert!(compress_flow_segments(&nodes, &[(0, 0, 1), (1, 1, 2)], &ok).is_empty());

        let mixed = vec![(0, 0, 1), (0, 1, 2), (1, 0, 3), (1, 1, 4)];
        let segs_mixed = compress_flow_segments(&nodes, &mixed, &ok);
        verify_round_trip(&nodes, &mixed, &segs_mixed);
        assert_eq!(segs_mixed.len(), 1);
        assert_eq!(segs_mixed[0].body, "a -> b -> a");

        let fig8 = vec![(0, 1, 1), (1, 0, 2), (1, 2, 3), (2, 1, 4)];
        let segs_fig8 = compress_flow_segments(&nodes, &fig8, &ok);
        verify_round_trip(&nodes, &fig8, &segs_fig8);

        for k in 4..=7usize {
            let kn: Vec<NodeInfo> = (0..k)
                .map(|i| mk_node(i, &format!("fn_{i}"), i, None, false))
                .collect();
            let mut edges = Vec::new();
            for u in 0..k {
                for v in 0..k {
                    if u != v {
                        edges.push((u, v, v as u32));
                    }
                }
            }
            let segs = compress_flow_segments(&kn, &edges, &vec![true; k]);
            verify_round_trip(&kn, &edges, &segs);
        }
    }

    #[test]
    fn flat_1_level_dag_patterns_fanin_diamond_and_fanout() {
        let nodes = vec![
            mk_node(0, "run_cli", 0, None, false),
            mk_node(1, "handle_mcp", 1, None, false),
            mk_node(2, "search_request", 2, None, false),
            mk_node(3, "enforce_budget", 3, None, false),
        ];
        let edges = vec![(0, 2, 10), (1, 2, 20), (2, 3, 30)];
        let segs = compress_flow_segments(&nodes, &edges, &[true; 4]);
        verify_round_trip(&nodes, &edges, &segs);
        assert_eq!(segs.len(), 1);
        assert_eq!(
            segs[0].body,
            "{run_cli, handle_mcp} -> search_request -> enforce_budget"
        );

        let d_nodes = vec![
            mk_node(0, "a", 0, None, false),
            mk_node(1, "b", 1, None, false),
            mk_node(2, "c", 2, None, false),
            mk_node(3, "d", 3, None, false),
        ];
        let d_edges = vec![(0, 1, 1), (0, 2, 2), (1, 3, 3), (2, 3, 4)];
        let d_segs = compress_flow_segments(&d_nodes, &d_edges, &[true; 4]);
        verify_round_trip(&d_nodes, &d_edges, &d_segs);
        assert_eq!(d_segs.len(), 1);
        assert_eq!(d_segs[0].body, "a -> {b, c} -> d");

        let asym_edges = vec![(0, 1, 1), (0, 2, 2), (1, 3, 3)];
        let asym_segs = compress_flow_segments(&d_nodes, &asym_edges, &[true; 4]);
        verify_round_trip(&d_nodes, &asym_edges, &asym_segs);
        assert_eq!(asym_segs[0].body, "a -> b -> d");
        assert_eq!(asym_segs[1].body, "a -> c");

        let combo_nodes: Vec<NodeInfo> = ["r1", "r2", "a", "b", "c", "d", "e", "f"]
            .iter()
            .enumerate()
            .map(|(i, name)| mk_node(i, name, i, None, false))
            .collect();
        let combo_edges = vec![
            (0, 2, 1),
            (1, 2, 2),
            (2, 3, 3),
            (2, 4, 4),
            (3, 5, 5),
            (4, 5, 6),
            (5, 6, 7),
            (5, 7, 8),
        ];
        let combo_segs = compress_flow_segments(&combo_nodes, &combo_edges, &[true; 8]);
        verify_round_trip(&combo_nodes, &combo_edges, &combo_segs);
        assert_eq!(combo_segs.len(), 1);
        assert_eq!(combo_segs[0].body, "{r1, r2} -> a -> {b, c} -> d -> e, f");
    }

    #[test]
    fn priority_ranking_prefers_longer_multifile_overflow_and_prod_flows() {
        let mut nodes = vec![
            mk_node(0, "short_a", 0, None, false),
            mk_node(1, "short_b", 0, None, false),
            mk_node(2, "long_1", 1, None, false),
            mk_node(3, "long_2", 1, None, false),
            mk_node(4, "long_3", 1, None, false),
            mk_node(5, "ov_a", 2, None, false),
            mk_node(6, "ov_b", 3, None, false),
            mk_node(7, "t1", 4, None, true),
            mk_node(8, "t2", 4, None, true),
            mk_node(9, "t3", 4, None, true),
            mk_node(10, "t4", 4, None, true),
        ];
        nodes[0].rel_path = "src/a.rs".into();
        nodes[1].rel_path = "src/a.rs".into();
        nodes[2].rel_path = "src/z.rs".into();
        nodes[3].rel_path = "src/z.rs".into();
        nodes[4].rel_path = "src/z.rs".into();
        nodes[5].rel_path = "src/m1.rs".into();
        nodes[6].rel_path = "src/m2.rs".into();
        nodes[6].likely_overflow = true;

        let edges = vec![
            (0, 1, 1),
            (2, 3, 1),
            (3, 4, 2),
            (5, 6, 1),
            (7, 8, 1),
            (8, 9, 2),
            (9, 10, 3),
        ];
        let segs = compress_flow_segments(&nodes, &edges, &[true; 11]);
        verify_round_trip(&nodes, &edges, &segs);
        let bodies: Vec<&str> = segs.iter().map(|s| s.body.as_str()).collect();
        assert_eq!(
            bodies,
            vec![
                "long_1 -> long_2 -> long_3",
                "ov_a -> ov_b",
                "short_a -> short_b",
                "t1 -> t2 -> t3 -> t4",
            ]
        );
    }

    #[test]
    fn permutation_invariance_holds_across_all_24_flowfile_permutations() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());

        let specs = [
            (
                "src/a_cli.rs",
                "pub fn run_cli() { search_request(); }\n",
                false,
            ),
            (
                "src/b_mcp.rs",
                "pub fn handle_mcp() { search_request(); }\n",
                false,
            ),
            (
                "src/c_search.rs",
                "pub fn search_request() { enforce_budget(); }\npub fn enforce_budget() {}\n",
                true,
            ),
            (
                "src/d_local.rs",
                "pub fn local_start() { local_leaf(); }\npub fn local_leaf() {}\n",
                false,
            ),
        ];
        let loaded: Vec<(Source, std::sync::Arc<Outline>, bool)> = specs
            .iter()
            .map(|&(p, code, ov)| {
                let s = mk_source(p, code.as_bytes());
                let o = e.outline(&s).expect("outline");
                (s, o, ov)
            })
            .collect();

        fn perms(a: &mut [usize], k: usize, out: &mut Vec<Vec<usize>>) {
            if k == a.len() {
                out.push(a.to_vec());
                return;
            }
            for i in k..a.len() {
                a.swap(k, i);
                perms(a, k + 1, out);
                a.swap(k, i);
            }
        }
        let mut all_perms = Vec::new();
        perms(&mut [0, 1, 2, 3], 0, &mut all_perms);
        assert_eq!(all_perms.len(), 24);

        let mut baseline: Option<String> = None;
        for perm in &all_perms {
            let files: Vec<FlowFile<'_>> = perm
                .iter()
                .map(|&idx| {
                    let (ref src, ref outline, likely_overflow) = loaded[idx];
                    FlowFile {
                        path: Path::new(specs[idx].0),
                        src,
                        outline,
                        def_syms: (0..outline.symbols.len()).collect(),
                        likely_overflow,
                    }
                })
                .collect();
            let got = build_search_flow(&e, &files, 2000, 8000).expect("flow line");
            let parsed = parse_flow_line_edges(&got).expect("valid flat 1-level flow");
            assert_eq!(parsed.len(), 4);
            match &baseline {
                None => {
                    assert_eq!(
                        got,
                        "flow: {run_cli, handle_mcp} -> search_request -> enforce_budget; local_start -> local_leaf\n"
                    );
                    baseline = Some(got);
                }
                Some(want) => assert_eq!(&got, want, "permutation {perm:?} diverged"),
            }
        }
    }

    #[test]
    fn token_efficiency_beats_flat_edge_list_and_json_adjacency() {
        type TokenFixture = (&'static str, Vec<NodeInfo>, Vec<(usize, usize, u32)>);
        let fixtures: Vec<TokenFixture> = vec![
            (
                "chain_and_fanin",
                [
                    "run_cli",
                    "handle_mcp",
                    "search_request",
                    "enforce_budget",
                    "write_out",
                ]
                .iter()
                .enumerate()
                .map(|(i, n)| mk_node(i, n, i, None, false))
                .collect(),
                vec![(0, 2, 1), (1, 2, 2), (2, 3, 3), (3, 4, 4)],
            ),
            (
                "diamond_and_fanout",
                [
                    "dispatch",
                    "parse_json",
                    "parse_yaml",
                    "validate_cfg",
                    "emit_ok",
                    "emit_err",
                ]
                .iter()
                .enumerate()
                .map(|(i, n)| mk_node(i, n, i, None, false))
                .collect(),
                vec![
                    (0, 1, 1),
                    (0, 2, 2),
                    (1, 3, 3),
                    (2, 3, 4),
                    (3, 4, 5),
                    (3, 5, 6),
                ],
            ),
            (
                "fanout_star",
                [
                    "orchestrate",
                    "step_alpha",
                    "step_beta",
                    "step_gamma",
                    "step_delta",
                ]
                .iter()
                .enumerate()
                .map(|(i, n)| mk_node(i, n, i, None, false))
                .collect(),
                vec![(0, 1, 1), (0, 2, 2), (0, 3, 3), (0, 4, 4)],
            ),
        ];

        for (label, nodes, edges) in fixtures {
            let segs = compress_flow_segments(&nodes, &edges, &vec![true; nodes.len()]);
            verify_round_trip(&nodes, &edges, &segs);
            let arrow_line = format!(
                "flow: {}\n",
                segs.iter()
                    .map(|s| s.body.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            );
            let flat_edge_list = format!(
                "flow: {}\n",
                edges
                    .iter()
                    .map(|&(u, v, _)| format!("{} -> {}", nodes[u].name, nodes[v].name))
                    .collect::<Vec<_>>()
                    .join("; ")
            );
            let mut adj_map: Vec<(&str, Vec<&str>)> = Vec::new();
            for &(u, v, _) in &edges {
                let uname = nodes[u].name.as_str();
                let vname = nodes[v].name.as_str();
                if let Some((_, list)) = adj_map.iter_mut().find(|(k, _)| *k == uname) {
                    list.push(vname);
                } else {
                    adj_map.push((uname, vec![vname]));
                }
            }
            let json_adj = format!(
                "{{{}}}\n",
                adj_map
                    .iter()
                    .map(|(k, vs)| format!(
                        "\"{}\":[{}]",
                        k,
                        vs.iter()
                            .map(|v| format!("\"{v}\""))
                            .collect::<Vec<_>>()
                            .join(",")
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            );

            let tok_arrow = crate::tokens::estimate(arrow_line.as_bytes());
            let tok_flat = crate::tokens::estimate(flat_edge_list.as_bytes());
            let tok_json = crate::tokens::estimate(json_adj.as_bytes());
            assert!(
                tok_arrow < tok_flat,
                "{label}: arrow ({tok_arrow} tok: {arrow_line:?}) must beat flat edge list ({tok_flat} tok: {flat_edge_list:?})"
            );
            assert!(
                tok_arrow < tok_json,
                "{label}: arrow ({tok_arrow} tok: {arrow_line:?}) must beat JSON adjacency ({tok_json} tok: {json_adj:?})"
            );
        }
    }

    #[test]
    fn multilang_family_tags_appear_only_when_two_plus_families_emit() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());

        let ts_src = mk_source(
            "web/api.ts",
            b"export function fetchUsers() { return apiFetch(); }\nexport function apiFetch() { return []; }\n",
        );
        let go_src = mk_source(
            "srv/users.go",
            b"package srv\nfunc handleListUsers() { queryUsers() }\nfunc queryUsers() {}\n",
        );
        let ts_ol = e.outline(&ts_src).unwrap();
        let go_ol = e.outline(&go_src).unwrap();

        let single = build_search_flow(
            &e,
            &[FlowFile {
                path: Path::new("web/api.ts"),
                src: &ts_src,
                outline: &ts_ol,
                def_syms: (0..ts_ol.symbols.len()).collect(),
                likely_overflow: false,
            }],
            2000,
            8000,
        )
        .expect("single-lang flow");
        assert_eq!(single, "flow: fetchUsers -> apiFetch\n");

        let multi = build_search_flow(
            &e,
            &[
                FlowFile {
                    path: Path::new("web/api.ts"),
                    src: &ts_src,
                    outline: &ts_ol,
                    def_syms: (0..ts_ol.symbols.len()).collect(),
                    likely_overflow: false,
                },
                FlowFile {
                    path: Path::new("srv/users.go"),
                    src: &go_src,
                    outline: &go_ol,
                    def_syms: (0..go_ol.symbols.len()).collect(),
                    likely_overflow: false,
                },
            ],
            2000,
            8000,
        )
        .expect("multi-lang flow");
        assert_eq!(
            multi,
            "flow: handleListUsers -> queryUsers (go); fetchUsers -> apiFetch (ts)\n"
        );
        let parsed = parse_flow_line_edges(&multi).expect("valid multi-lang flow");
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn bash_command_extraction_handles_hyphens_substitutions_and_rejects_paths() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());
        let sh = mk_source(
            "scripts/deploy.sh",
            b"#!/usr/bin/env bash\n\
build-step() {\n  echo ok\n}\n\
sha256_of() {\n  echo abc\n}\n\
deploy-app() {\n  ENV=prod build-step\n  got=\"$(sha256_of file)\"\n  ./build-step\n  /usr/bin/sha256_of\n  echo build-step\n}\n\
fake_caller() {\n  ./build-step\n  /usr/local/bin/sha256_of\n  echo sha256_of\n}\n",
        );
        let ol = e.outline(&sh).expect("bash outline");
        let fl = build_search_flow(
            &e,
            &[FlowFile {
                path: Path::new("scripts/deploy.sh"),
                src: &sh,
                outline: &ol,
                def_syms: (0..ol.symbols.len()).collect(),
                likely_overflow: false,
            }],
            2000,
            8000,
        )
        .expect("bash flow");
        assert_eq!(fl, "flow: deploy-app -> build-step, sha256_of\n");
    }

    #[test]
    fn duplicate_names_disambiguate_without_collisions() {
        let nodes = vec![
            mk_node(0, "url_for", 0, None, false),
            mk_node(1, "url_for", 1, Some("Flask"), false),
            mk_node(2, "url_for", 2, None, false),
        ];
        let active = vec![true, true, true];
        let labels = build_labels(&nodes, &active);
        let uniq: HashSet<&str> = labels.iter().map(String::as_str).collect();
        assert_eq!(uniq.len(), 3, "labels collided: {labels:?}");
        assert_eq!(labels[1], "Flask.url_for");

        let overloads = vec![
            mk_node(0, "toJson", 0, Some("Gson"), false),
            mk_node(1, "toJson", 0, Some("Gson"), false),
            mk_node(2, "toJson", 1, Some("TypeAdapter"), false),
        ];
        let ov_labels = build_labels(&overloads, &[true, true, true]);
        assert_eq!(
            ov_labels,
            vec!["Gson.toJson", "Gson.toJson", "TypeAdapter.toJson"]
        );
    }

    #[test]
    fn chain_fanout_and_prod_before_test_ordering() {
        let nodes = vec![
            mk_node(0, "entry", 0, None, false),
            mk_node(1, "leaf_a", 1, None, false),
            mk_node(2, "leaf_b", 2, None, false),
            mk_node(3, "test_entry", 3, None, true),
        ];
        let edges = vec![(0, 1, 5), (0, 2, 6), (3, 0, 2)];
        let all_ok = vec![true; nodes.len()];
        let segs = compress_flow_segments(&nodes, &edges, &all_ok);
        verify_round_trip(&nodes, &edges, &segs);
        assert_eq!(segs[0].body, "entry -> leaf_a, leaf_b");
        assert_eq!(segs[1].body, "test_entry -> entry");
    }

    #[test]
    fn overloaded_callers_collapse_without_duplicate_segments() {
        let nodes = vec![
            mk_node(0, "entry", 0, Some("Req"), false),
            mk_node(1, "serializing", 0, Some("Req"), false),
            mk_node(2, "serializing", 0, Some("Req"), false),
            mk_node(3, "downloadTask", 0, Some("Req"), false),
        ];
        let edges = vec![(0, 1, 5), (1, 3, 10), (2, 3, 20)];
        let segs = compress_flow_segments(&nodes, &edges, &[true; 4]);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].body, "entry -> serializing -> downloadTask");
        assert_eq!(segs[0].edge_count, 2);
    }

    #[test]
    fn strict_f5_caps_hold_on_small_budgets() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());
        let src = mk_source(
            "a.rs",
            b"pub fn alpha_fn() { beta_fn(); }\npub fn beta_fn() {}\n",
        );
        let outline = e.outline(&src).expect("outline");
        let ff = FlowFile {
            path: Path::new("a.rs"),
            src: &src,
            outline: &outline,
            def_syms: (0..outline.symbols.len()).collect(),
            likely_overflow: false,
        };
        assert_eq!(build_search_flow(&e, &[ff], 20, 60), None);
        let ff2 = FlowFile {
            path: Path::new("a.rs"),
            src: &src,
            outline: &outline,
            def_syms: (0..outline.symbols.len()).collect(),
            likely_overflow: false,
        };
        let fl = build_search_flow(&e, &[ff2], 200, 600).expect("flow at budget=200");
        assert!(fl.len() <= 100);
        assert!(e.estimate(fl.as_bytes()) <= 40);

        let wide_src = mk_source(
            "src/wide.rs",
            b"pub fn entry_alpha_one() { dispatch_core(); }\n\
              pub fn entry_beta_two() { dispatch_core(); }\n\
              pub fn dispatch_core() { mid_upload_handler(); mid_download_handler(); mid_stream_handler(); }\n\
              pub fn mid_upload_handler() { finish_setup_ops(); }\n\
              pub fn mid_download_handler() { finish_setup_ops(); }\n\
              pub fn mid_stream_handler() { finish_setup_ops(); }\n\
              pub fn finish_setup_ops() {}\n",
        );
        let wide_ol = e.outline(&wide_src).expect("outline");
        let wide_ff = || FlowFile {
            path: Path::new("src/wide.rs"),
            src: &wide_src,
            outline: &wide_ol,
            def_syms: (0..wide_ol.symbols.len()).collect(),
            likely_overflow: false,
        };
        let tight = build_search_flow(&e, &[wide_ff()], 300, 600).expect("shrunk backbone flow");
        assert!(tight.len() <= 100, "tight={tight:?}");
        assert!(e.estimate(tight.as_bytes()) <= 60, "tight={tight:?}");
        let parsed = parse_flow_line_edges(&tight).expect("shrunk line must obey flat grammar");
        assert!(!parsed.is_empty());

        let tight_with_suffix =
            build_search_flow(&e, &[wide_ff()], 300, 660).expect("shrunk flow with +N");
        assert!(
            tight_with_suffix.len() <= 110,
            "tight={tight_with_suffix:?}"
        );
        assert!(
            tight_with_suffix.contains("; +4\n"),
            "trimmed edges must appear in overflow suffix when room permits: {tight_with_suffix:?}"
        );
    }

    #[test]
    fn exhaustive_3_node_digraphs_are_permutation_invariant() {
        let base_nodes = [
            ("a", "src/a.rs", 10u32),
            ("b", "src/b.rs", 20u32),
            ("c", "src/c.rs", 30u32),
        ];
        let perms: [[usize; 3]; 6] = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let pairs = [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)];
        for mask in 0u32..(1 << 6) {
            let mut baseline: Option<Vec<String>> = None;
            for perm in &perms {
                let mut inv = [0usize; 3];
                for (new_idx, &orig) in perm.iter().enumerate() {
                    inv[orig] = new_idx;
                }
                let nodes: Vec<NodeInfo> = perm
                    .iter()
                    .enumerate()
                    .map(|(new_idx, &orig)| {
                        let (name, rel, start) = base_nodes[orig];
                        let mut n = mk_node(new_idx, name, orig, None, false);
                        n.rel_path = rel.to_string();
                        n.sym_start = start;
                        n.sym_idx = orig;
                        n
                    })
                    .collect();
                let mut edges = Vec::new();
                for (bit, &(u, v)) in pairs.iter().enumerate() {
                    if (mask & (1 << bit)) != 0 {
                        edges.push((inv[u], inv[v], (bit as u32) + 1));
                    }
                }
                let segs = compress_flow_segments(&nodes, &edges, &[true; 3]);
                let bodies: Vec<String> = segs.into_iter().map(|s| s.body).collect();
                match &baseline {
                    None => baseline = Some(bodies),
                    Some(want) => assert_eq!(
                        &bodies, want,
                        "mask={mask:#b} perm={perm:?} diverged from canonical order"
                    ),
                }
            }
        }
    }

    #[test]
    fn tight_budget_multilang_never_emits_untagged_mixed_families() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());

        let rs_src = mk_source(
            "a.rs",
            b"pub fn rust_entry_handler_fn() { rust_step_fn(); }\npub fn rust_step_fn() {}\n",
        );
        let py_src = mk_source(
            "b.py",
            b"def python_entry_handler_fn():\n    return python_step_fn()\ndef python_step_fn():\n    return 1\n",
        );
        let rs_ol = e.outline(&rs_src).unwrap();
        let py_ol = e.outline(&py_src).unwrap();
        let files = [
            FlowFile {
                path: Path::new("a.rs"),
                src: &rs_src,
                outline: &rs_ol,
                def_syms: (0..rs_ol.symbols.len()).collect(),
                likely_overflow: false,
            },
            FlowFile {
                path: Path::new("b.py"),
                src: &py_src,
                outline: &py_ol,
                def_syms: (0..py_ol.symbols.len()).collect(),
                likely_overflow: false,
            },
        ];

        let mut saw_single_untagged = false;
        let mut saw_multi_tagged = false;
        for max_bytes in (240..=900).step_by(12) {
            let budget = max_bytes / 3;
            let Some(line) = build_search_flow(&e, &files, budget, max_bytes) else {
                continue;
            };
            let byte_cap = MAX_FLOW_BYTES.min(max_bytes / 6);
            let token_cap = MAX_FLOW_TOKENS.min(budget / 5);
            assert!(
                line.len() <= byte_cap,
                "line len {} > {byte_cap}: {line:?}",
                line.len()
            );
            assert!(
                e.estimate(line.as_bytes()) <= token_cap,
                "line tokens > {token_cap}: {line:?}"
            );
            let parsed = parse_flow_line_edges(&line).expect("valid flat 1-level line");
            let has_rs = line.contains("rust_entry_handler_fn");
            let has_py = line.contains("python_entry_handler_fn");
            let has_tags = line.contains(" (rs)") || line.contains(" (py)");
            if has_rs && has_py {
                assert!(
                    line.contains(" (rs)") && line.contains(" (py)"),
                    "mixed-family line MUST tag every family at max_bytes={max_bytes}: {line:?}"
                );
                assert_eq!(parsed.len(), 2);
                saw_multi_tagged = true;
            } else {
                assert!(
                    !has_tags,
                    "single-family line must emit zero family tags at max_bytes={max_bytes}: {line:?}"
                );
                assert_eq!(parsed.len(), 1);
                saw_single_untagged = true;
            }
        }
        assert!(
            saw_single_untagged,
            "expected tight-cap single-family untagged window"
        );
        assert!(
            saw_multi_tagged,
            "expected larger-cap multi-family tagged window"
        );
    }

    #[test]
    fn pack_flow_line_skips_unshrinkable_primary_and_trims_longest_member() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());

        let nodes = vec![
            mk_node(
                0,
                "very_long_primary_entrypoint_handler_service_alpha",
                0,
                None,
                false,
            ),
            mk_node(
                1,
                "very_long_primary_downstream_repository_service_beta",
                1,
                None,
                false,
            ),
            mk_node(2, "short_a", 2, None, false),
            mk_node(3, "short_b", 2, None, false),
        ];
        let edges = vec![(0, 1, 1), (2, 3, 2)];
        let segs = compress_flow_segments(&nodes, &edges, &[true; 4]);
        let (line, _) = pack_flow_line(&e, &segs, 2, false, 40, 20)
            .expect("must fall back to fitting secondary segment");
        assert_eq!(line, "flow: short_a -> short_b; +1\n");
        assert_eq!(
            parse_flow_line_edges(&line).unwrap(),
            vec![("short_a".to_string(), "short_b".to_string())]
        );

        let g_nodes = vec![
            mk_node(
                0,
                "extremely_long_caller_name_exceeding_tight_cap",
                0,
                None,
                false,
            ),
            mk_node(1, "tiny_c", 1, None, false),
            mk_node(2, "hub", 2, None, false),
        ];
        let g_segs = compress_flow_segments(&g_nodes, &[(0, 2, 1), (1, 2, 2)], &[true; 3]);
        let (g_line, _) = pack_flow_line(&e, &g_segs, 2, false, 30, 20)
            .expect("group trimming must preserve shorter caller");
        assert_eq!(g_line, "flow: tiny_c -> hub; +1\n");

        let c_nodes = vec![
            mk_node(
                0,
                "extremely_long_head_entrypoint_exceeding_cap",
                0,
                None,
                false,
            ),
            mk_node(1, "mid", 1, None, false),
            mk_node(2, "leaf", 2, None, false),
        ];
        let c_segs = compress_flow_segments(&c_nodes, &[(0, 1, 1), (1, 2, 2)], &[true; 3]);
        let (c_line, _) = pack_flow_line(&e, &c_segs, 2, false, 26, 20)
            .expect("chain trimming must preserve shorter tail sub-chain");
        assert_eq!(c_line, "flow: mid -> leaf; +1\n");
    }

    #[test]
    fn adversarial_delimiters_in_paths_and_symbols_preserve_round_trip() {
        let mut nodes = vec![
            mk_node(0, "dispatch", 0, None, false),
            mk_node(1, "handle", 1, None, false),
            mk_node(2, "handle", 2, None, false),
            mk_node(3, "operator->", 3, Some("Ptr"), false),
            mk_node(4, "helper_fn", 3, Some("Ptr"), false),
            mk_node(5, "raw_ptr", 3, Some("Ptr"), false),
            mk_node(6, "load", 4, None, false),
            mk_node(7, "load", 5, None, false),
            mk_node(8, "run", 6, Some("Helper"), false),
            mk_node(9, "run", 6, None, false),
            mk_node(10, "run", 6, None, false),
            mk_node(11, "step", 7, None, false),
            mk_node(12, "step", 8, None, false),
            mk_node(13, "maps a -> b, {c}; done (rs)", 9, None, true),
            mk_node(14, "ineligible_node", 10, None, false),
        ];
        nodes[1].rel_path = "routes/{id}/handler.ts".to_string();
        nodes[2].rel_path = "a, b; c (rs)/handler.ts".to_string();
        nodes[6].rel_path = "+page.ts".to_string();
        nodes[7].rel_path = "other/+page.ts".to_string();
        nodes[8].rel_path = "app.ts".to_string();
        nodes[9].rel_path = "app.ts".to_string();
        nodes[9].mod_owner = Some("Helper".to_string());
        nodes[10].rel_path = "app.ts".to_string();
        nodes[10].mod_owner = Some("app".to_string());
        nodes[11].rel_path = "dir/a,b/f.rs".to_string();
        nodes[11].sym_start = 0;
        nodes[12].rel_path = "dir/a_b/f.rs".to_string();
        nodes[12].sym_start = 0;

        let mut eligible = vec![true; nodes.len()];
        eligible[14] = false;

        let edges = vec![
            (0, 1, 1),
            (0, 2, 2),
            (3, 5, 3),
            (4, 5, 4),
            (6, 0, 5),
            (10, 9, 6),
            (9, 8, 7),
            (11, 12, 8),
            (13, 0, 9),
            (14, 0, 10),
        ];

        let labels = build_labels(&nodes, &eligible);
        assert_ne!(
            labels[8], labels[9],
            "class Helper and namespace Helper must not collide"
        );
        assert_ne!(
            labels[11], labels[12],
            "sanitized path collision must disambiguate"
        );

        let segs = compress_flow_segments(&nodes, &edges, &eligible);
        let full_line = format!(
            "flow: {}\n",
            segs.iter()
                .map(|s| s.body.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        );
        let parsed = parse_flow_line_edges(&full_line)
            .unwrap_or_else(|err| panic!("adversarial flow line failed parse: {err}\n{full_line}"));
        assert_eq!(
            parsed.len(),
            9,
            "expected all 9 eligible edges, got {parsed:?}\n{full_line}"
        );
        assert!(
            parsed
                .iter()
                .all(|(u, v)| !u.is_empty() && !v.is_empty() && u != v),
            "empty or self-loop edge in {parsed:?}"
        );
    }

    #[test]
    fn randomized_5_to_8_node_digraphs_sound_complete_and_permutation_invariant() {
        let combo_nodes: Vec<NodeInfo> = ["r1", "r2", "h", "m1", "m2", "w", "l1", "l2"]
            .iter()
            .enumerate()
            .map(|(i, n)| mk_node(i, n, i, None, false))
            .collect();
        let combo_edges = vec![
            (0, 2, 1),
            (1, 2, 2),
            (2, 3, 3),
            (2, 4, 4),
            (3, 5, 5),
            (4, 5, 6),
            (5, 6, 7),
            (5, 7, 8),
        ];
        let combo_segs = compress_flow_segments(&combo_nodes, &combo_edges, &[true; 8]);
        assert_eq!(combo_segs.len(), 1);
        assert_eq!(
            combo_segs[0].body,
            "{r1, r2} -> h -> {m1, m2} -> w -> l1, l2"
        );
        verify_round_trip(&combo_nodes, &combo_edges, &combo_segs);

        let mut seed = 0x5eed_cafe_1234_9876u64;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case in 0..320usize {
            let n = 5 + (case % 4);
            let density_mod = match case % 4 {
                0 => 5,
                1 => 3,
                2 => 2,
                _ => 1,
            };
            let base_nodes: Vec<NodeInfo> = (0..n)
                .map(|i| {
                    let mut node = mk_node(i, &format!("n{i}"), i % 3, None, false);
                    node.likely_overflow = i >= n / 2;
                    node
                })
                .collect();
            let mut base_edges = Vec::new();
            let mut ln = 1u32;
            for u in 0..n {
                for v in 0..n {
                    if u == v {
                        continue;
                    }
                    let r = next_u64();
                    let take = if density_mod == 1 {
                        (r & 3) != 0
                    } else {
                        r.is_multiple_of(density_mod)
                    };
                    if take {
                        base_edges.push((u, v, ln));
                        ln += 1;
                    }
                }
            }
            let base_segs = compress_flow_segments(&base_nodes, &base_edges, &vec![true; n]);
            verify_round_trip(&base_nodes, &base_edges, &base_segs);
            let want_bodies: Vec<String> = base_segs.iter().map(|s| s.body.clone()).collect();

            let mut perm: Vec<usize> = (0..n).collect();
            for i in (1..n).rev() {
                let j = (next_u64() as usize) % (i + 1);
                perm.swap(i, j);
            }
            let mut inv = vec![0usize; n];
            for (new_idx, &orig) in perm.iter().enumerate() {
                inv[orig] = new_idx;
            }
            let shuf_nodes: Vec<NodeInfo> = perm
                .iter()
                .enumerate()
                .map(|(new_idx, &orig)| {
                    let mut node = mk_node(new_idx, &base_nodes[orig].name, orig % 3, None, false);
                    node.rel_path = base_nodes[orig].rel_path.clone();
                    node.sym_start = base_nodes[orig].sym_start;
                    node.sym_idx = base_nodes[orig].sym_idx;
                    node.likely_overflow = base_nodes[orig].likely_overflow;
                    node
                })
                .collect();
            let mut shuf_edges: Vec<(usize, usize, u32)> = base_edges
                .iter()
                .map(|&(u, v, l)| (inv[u], inv[v], l))
                .collect();
            shuf_edges.reverse();
            let shuf_segs = compress_flow_segments(&shuf_nodes, &shuf_edges, &vec![true; n]);
            let got_bodies: Vec<String> = shuf_segs.iter().map(|s| s.body.clone()).collect();
            assert_eq!(
                got_bodies, want_bodies,
                "case={case} n={n} perm={perm:?} violated permutation invariance"
            );
        }
    }

    #[test]
    fn ruby_predicate_bang_and_php_nullsafe_extraction() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());

        let mut rb_code = String::from(
            "class Validator\n  def run(x)\n    return unless valid?\n    save!(x)\n  end\n  def check(x)\n    self.valid?(x)\n  end\n  def valid?(x = 1)\n    x > 0\n  end\n  def save!(x)\n    x\n  end\n",
        );
        for i in 0..10 {
            rb_code.push_str(&format!("  def extra_pad_{i}\n    {i}\n  end\n"));
        }
        rb_code.push_str("end\n");
        let rb_src = mk_source("val.rb", rb_code.as_bytes());
        let rb_ol = e.outline(&rb_src).expect("ruby outline");
        let rb_flow = build_search_flow(
            &e,
            &[FlowFile {
                path: Path::new("val.rb"),
                src: &rb_src,
                outline: &rb_ol,
                def_syms: (0..rb_ol.symbols.len()).collect(),
                likely_overflow: false,
            }],
            2000,
            8000,
        )
        .expect("ruby ?/! flow");
        let rb_edges: HashSet<(String, String)> = parse_flow_line_edges(&rb_flow)
            .unwrap()
            .into_iter()
            .collect();
        assert!(
            rb_edges.contains(&("run".to_string(), "valid?".to_string())),
            "missing run->valid?: {rb_flow}"
        );
        assert!(
            rb_edges.contains(&("run".to_string(), "save!".to_string())),
            "missing run->save!: {rb_flow}"
        );
        assert!(
            rb_edges.contains(&("check".to_string(), "valid?".to_string())),
            "missing check->valid?: {rb_flow}"
        );

        let rb_hints = same_file_call_hints(&rb_src, &rb_ol, None);
        assert!(
            rb_hints.iter().any(|(_, h)| h == "valid?"),
            "missing ruby outline hint valid?: {rb_hints:?}"
        );
        assert!(
            rb_hints.iter().any(|(_, h)| h == "save!"),
            "missing ruby outline hint save!: {rb_hints:?}"
        );

        let php_src = mk_source(
            "svc.php",
            b"<?php\nclass Svc {\n  public function get() { return 1; }\n  public function fetch() { return $this?->get(); }\n}\n",
        );
        let php_ol = e.outline(&php_src).expect("php outline");
        let php_flow = build_search_flow(
            &e,
            &[FlowFile {
                path: Path::new("svc.php"),
                src: &php_src,
                outline: &php_ol,
                def_syms: (0..php_ol.symbols.len()).collect(),
                likely_overflow: false,
            }],
            2000,
            8000,
        )
        .expect("php nullsafe flow");
        assert_eq!(php_flow, "flow: fetch -> get\n");
        let php_hints = same_file_call_hints(&php_src, &php_ol, None);
        assert!(
            php_hints.iter().any(|(_, h)| h == "get"),
            "missing php nullsafe hint: {php_hints:?}"
        );
    }

    #[test]
    fn limits_expiry_aborts_search_flow_and_call_hints_cleanly() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());
        let src = mk_source(
            "lim.rs",
            b"pub fn entry_lim() { leaf_lim(); }\npub fn leaf_lim() {}\n",
        );
        let ol = e.outline(&src).expect("outline");
        let ff = FlowFile {
            path: Path::new("lim.rs"),
            src: &src,
            outline: &ol,
            def_syms: (0..ol.symbols.len()).collect(),
            likely_overflow: false,
        };
        assert_eq!(
            build_search_flow(&e, &[ff], 2000, 8000).as_deref(),
            Some("flow: entry_lim -> leaf_lim\n")
        );
        assert!(!same_file_call_hints_bounded(&src, &ol, None, Some(&e.limits)).is_empty());

        e.limits.cancel();
        let ff_cancelled = FlowFile {
            path: Path::new("lim.rs"),
            src: &src,
            outline: &ol,
            def_syms: (0..ol.symbols.len()).collect(),
            likely_overflow: false,
        };
        assert_eq!(build_search_flow(&e, &[ff_cancelled], 2000, 8000), None);
        assert!(same_file_call_hints_bounded(&src, &ol, None, Some(&e.limits)).is_empty());
    }

    #[test]
    fn pack_flow_line_untagged_fallback_retains_later_same_family_segments() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());
        let mk_seg = |family: LangFamily, tag: &'static str, a: &str, b: &str| FlowSegment {
            family,
            lang_tag: tag,
            stage_labels: vec![vec![a.to_string()], vec![b.to_string()]],
            body: format!("{a} -> {b}"),
            edge_count: 1,
            depth_hops: 1,
            file_count: 1,
            touches_overflow: false,
            any_test: false,
            canonical_key: (String::new(), 0, format!("{a} -> {b}")),
        };
        let segs = vec![
            mk_seg(LangFamily::Rust, "rs", "r1", "r2"),
            mk_seg(
                LangFamily::Python,
                "py",
                "py_very_long_caller",
                "py_very_long_callee",
            ),
            mk_seg(LangFamily::Rust, "rs", "r3", "r4"),
        ];
        let (line, fams) = pack_flow_line(&e, &segs, 3, false, 45, 40).expect("untagged fallback");
        assert_eq!(fams, 1);
        assert_eq!(line, "flow: r1 -> r2; r3 -> r4; +1\n");
    }

    #[test]
    fn build_labels_prevents_cross_name_sanitization_and_tilde_collisions() {
        let nodes = vec![
            mk_node(0, "a,b", 0, None, false),
            mk_node(1, "a_b", 1, None, false),
            mk_node(2, "a_b~1", 2, None, false),
            mk_node(3, "a_b", 1, None, false),
        ];
        let labels = build_labels(&nodes, &[true; 4]);
        assert_eq!(
            labels[1], labels[3],
            "same-owner overload keeps shared label"
        );
        assert_ne!(
            labels[0], labels[1],
            "sanitized collision must disambiguate"
        );
        assert_ne!(
            labels[0], labels[2],
            "tilde collision must not alias literal ~1"
        );
        assert_ne!(
            labels[1], labels[2],
            "tilde collision must not alias literal ~1"
        );
    }

    #[test]
    fn pack_flow_line_skips_oversized_middle_segment_to_preserve_second_family() {
        let ws =
            crate::workspace::Workspace::new(vec![std::env::temp_dir()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());
        let mk_seg = |family: LangFamily, tag: &'static str, a: &str, b: &str| FlowSegment {
            family,
            lang_tag: tag,
            stage_labels: vec![vec![a.to_string()], vec![b.to_string()]],
            body: format!("{a} -> {b}"),
            edge_count: 1,
            depth_hops: 1,
            file_count: 1,
            touches_overflow: false,
            any_test: false,
            canonical_key: (String::new(), 0, format!("{a} -> {b}")),
        };
        let segs = vec![
            mk_seg(LangFamily::Rust, "rs", "r1", "r2"),
            mk_seg(
                LangFamily::Rust,
                "rs",
                "very_long_rust_function_alpha_that_does_not_fit",
                "very_long_rust_function_beta_that_does_not_fit",
            ),
            mk_seg(LangFamily::Go, "go", "g1", "g2"),
        ];
        let (line, fams) = pack_flow_line(&e, &segs, 3, true, 64, 40)
            .expect("must skip oversized middle segment and pack Go");
        assert_eq!(fams, 2, "must retain both families: {line:?}");
        assert_eq!(line, "flow: r1 -> r2 (rs); g1 -> g2 (go); +1\n");

        let shrunk_segs = vec![
            FlowSegment {
                family: LangFamily::Rust,
                lang_tag: "rs",
                stage_labels: vec![
                    vec!["very_long_head_node_for_shrinking".to_string()],
                    vec!["m1".to_string()],
                    vec!["m2".to_string()],
                ],
                body: "very_long_head_node_for_shrinking -> m1 -> m2".to_string(),
                edge_count: 2,
                depth_hops: 2,
                file_count: 1,
                touches_overflow: false,
                any_test: false,
                canonical_key: (String::new(), 0, "a".to_string()),
            },
            mk_seg(LangFamily::Go, "go", "g1", "g2"),
        ];
        let (sline, sfams) = pack_flow_line(&e, &shrunk_segs, 3, true, 50, 40)
            .expect("must pack second family after shrinking first segment");
        assert_eq!(sfams, 2, "must pack second family after shrink: {sline:?}");
        assert_eq!(sline, "flow: m1 -> m2 (rs); g1 -> g2 (go); +1\n");
    }

    #[test]
    fn sanitize_flow_label_normalizes_unicode_ws_and_never_returns_empty() {
        assert_eq!(sanitize_flow_label("\u{00A0}foo\u{00A0}(rs)"), "foo(rs)");
        assert_eq!(sanitize_flow_label("a\u{2003}b"), "a b");
        assert_eq!(sanitize_flow_label("\x01\t\x02"), "_");
        assert_eq!(sanitize_flow_label(""), "_");
    }

    #[test]
    fn qualifier_and_last_ident_ignore_arrow_inside_generic_args() {
        let code = b"Box::<dyn Fn(i32) -> i32>::new()";
        let cs = code.len() - "new()".len();
        assert_eq!(
            qualifier_at(code, cs, LangId::Rust),
            CallQual::Scope("Box".to_string())
        );

        let callee = b"run_cb::<dyn Fn(i32) -> i32>";
        let (s, e) = last_ident(callee, 0, callee.len(), LangId::Rust).expect("ident");
        assert_eq!(&callee[s..e], b"run_cb");
    }
}
