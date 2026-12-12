//! Symbol extraction ("outlines").
//!
//! Code is parsed with tree-sitter and walked iteratively (no recursion, so
//! pathological nesting cannot overflow the stack). Every definition becomes a
//! [`Symbol`] carrying its full line range (including leading doc comments,
//! attributes and decorators), a one-line signature label, and — for
//! function-like symbols — the interior line range that skeleton views may
//! collapse. Markdown/JSON/YAML/TOML use hand-written scanners (see
//! [`crate::structured`]) that produce the same structure.

use std::cell::RefCell;
use std::ops::ControlFlow;

use tree_sitter::{InputEdit, Node, ParseOptions, Parser, Point};

use crate::lang::LangId;
use crate::walk::Limits;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Function,
    Method,
    Constructor,
    Class,
    Struct,
    Enum,
    Interface,
    Trait,
    Impl,
    Module,
    Type,
    Const,
    Macro,
    Property,
    Test,
    Heading,
    Key,
    Section,
}

impl Kind {
    /// Symbols whose bodies are collapsed in skeleton views.
    pub fn collapsible(self) -> bool {
        matches!(
            self,
            Kind::Function
                | Kind::Method
                | Kind::Constructor
                | Kind::Property
                | Kind::Test
                | Kind::Key
                | Kind::Section
        )
    }

    pub fn is_type_like(self) -> bool {
        matches!(
            self,
            Kind::Class
                | Kind::Struct
                | Kind::Enum
                | Kind::Interface
                | Kind::Trait
                | Kind::Impl
                | Kind::Module
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    #[default]
    Unknown,
    Public,
    Private,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocLink {
    pub label: String,
    pub target: String,
    pub anchor: Option<String>,
    pub line: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Comment,
    DirectiveComment,
    String,
    Import,
    ReExport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteSpan {
    pub start: u32,
    pub end: u32,
    pub kind: SpanKind,
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub kind: Kind,
    /// Name used for lookups (`path#name`).
    pub name: String,
    /// Extra qualifier segments that are not ancestors (Go receivers, C++
    /// `Foo::bar` definitions, TOML dotted tables).
    pub scope: Option<String>,
    /// One-line signature for outlines.
    pub label: String,
    /// First line including leading docs/attributes (0-based).
    pub start: u32,
    /// First line of the definition itself.
    pub def: u32,
    /// Last line (inclusive).
    pub end: u32,
    /// Interior lines a skeleton view may elide (inclusive).
    pub collapse: Option<(u32, u32)>,
    pub parent: Option<u32>,
    pub depth: u16,
    pub visibility: Visibility,
    pub is_test: bool,
    pub attrs: Vec<String>,
    pub container_sig: Option<String>,
    pub value_shape: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct Outline {
    pub symbols: Vec<Symbol>,
    /// Extra line ranges skeletons may elide (e.g. long Python class and
    /// module docstrings), inclusive.
    pub elide: Vec<(u32, u32)>,
    /// Parsed as Luau, including `.lua` files that only Luau can parse.
    pub luau: bool,
    pub module_doc: Option<String>,
    pub file_attrs: Vec<String>,
    pub links: Vec<DocLink>,
    pub spans: Vec<ByteSpan>,
    pub elide_comments: Vec<(u32, u32)>,
}

impl Outline {
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    pub fn span_kind_at(&self, byte_offset: u32) -> Option<SpanKind> {
        let idx = self.spans.partition_point(|s| s.start <= byte_offset);
        if idx > 0 {
            let span = self.spans[idx - 1];
            if byte_offset < span.end {
                return Some(span.kind);
            }
        }
        None
    }

    /// Approximate memory held, for cache accounting.
    pub fn heap_bytes(&self) -> usize {
        let sym_heap: usize = self
            .symbols
            .iter()
            .map(|s| {
                s.name.capacity()
                    + s.label.capacity()
                    + s.scope.as_ref().map_or(0, |x| x.capacity())
                    + s.attrs.capacity() * std::mem::size_of::<String>()
                    + s.attrs.iter().map(|a| a.capacity()).sum::<usize>()
                    + s.container_sig.as_ref().map_or(0, |x| x.capacity())
                    + s.value_shape.as_ref().map_or(0, |x| x.capacity())
            })
            .sum();
        let file_attrs_heap = self.file_attrs.capacity() * std::mem::size_of::<String>()
            + self.file_attrs.iter().map(|a| a.capacity()).sum::<usize>();
        let links_heap = self.links.capacity() * std::mem::size_of::<DocLink>()
            + self
                .links
                .iter()
                .map(|l| {
                    l.label.capacity()
                        + l.target.capacity()
                        + l.anchor.as_ref().map_or(0, |a| a.capacity())
                })
                .sum::<usize>();
        // Each heap string also costs an allocator header.
        self.symbols.capacity() * (std::mem::size_of::<Symbol>() + 32)
            + sym_heap
            + self.module_doc.as_ref().map_or(0, |x| x.capacity())
            + file_attrs_heap
            + links_heap
            + self.spans.capacity() * std::mem::size_of::<ByteSpan>()
            + self.elide.capacity() * std::mem::size_of::<(u32, u32)>()
            + self.elide_comments.capacity() * std::mem::size_of::<(u32, u32)>()
            + 128
    }

    /// Innermost symbol containing `line` (0-based).
    pub fn innermost_at(&self, line: u32) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (i, s) in self.symbols.iter().enumerate() {
            if s.start <= line && line <= s.end {
                match best {
                    Some(b) if self.symbols[b].depth >= s.depth => {}
                    _ => best = Some(i),
                }
            }
        }
        best
    }

    /// Chain of names from the outermost ancestor to the symbol itself,
    /// including scope segments.
    pub fn qualified(&self, i: usize) -> Vec<&str> {
        let mut chain: Vec<&str> = Vec::new();
        let mut cur = Some(i as u32);
        while let Some(c) = cur {
            let s = &self.symbols[c as usize];
            let mut segs: Vec<&str> = split_segments(&s.name);
            if let Some(scope) = &s.scope {
                let mut sc = split_segments(scope);
                sc.append(&mut segs);
                segs = sc;
            }
            for seg in segs.into_iter().rev() {
                chain.push(seg);
            }
            cur = s.parent;
        }
        chain.reverse();
        chain
    }

    pub fn qualified_name(&self, i: usize) -> String {
        self.qualified(i).join(".")
    }

    pub fn find(&self, query: &str) -> Vec<usize> {
        let raw = query.trim().trim_end_matches("()");
        let hits = self.find_segments(&split_segments(raw));
        if !hits.is_empty() {
            return hits;
        }
        let norm = normalize_symbol_query(raw);
        if norm != raw {
            let hits = self.find_segments(&split_segments(&norm));
            if !hits.is_empty() {
                return hits;
            }
        }
        if self.symbols.iter().any(|s| s.kind == Kind::Heading) {
            return self.find_heading_slug(raw);
        }
        Vec::new()
    }

    fn find_heading_slug(&self, query: &str) -> Vec<usize> {
        let q_slug = heading_slug(query);
        if q_slug.is_empty() {
            return Vec::new();
        }
        let hits: Vec<usize> = self
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == Kind::Heading && heading_slug(&s.name) == q_slug)
            .map(|(i, _)| i)
            .collect();
        if !hits.is_empty() {
            return hits;
        }
        let mut counts = std::collections::HashMap::<String, usize>::new();
        for (i, s) in self.symbols.iter().enumerate() {
            if s.kind != Kind::Heading {
                continue;
            }
            let base = heading_slug(&s.name);
            let n = counts.entry(base.clone()).or_insert(0);
            let slug = if *n == 0 {
                base
            } else {
                format!("{base}-{}", *n)
            };
            *n += 1;
            if slug == q_slug {
                return vec![i];
            }
        }
        Vec::new()
    }

    fn find_segments(&self, q: &[&str]) -> Vec<usize> {
        if q.is_empty() {
            return Vec::new();
        }
        for case_insensitive in [false, true] {
            let eq = |a: &str, b: &str| {
                if case_insensitive {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a == b
                }
            };
            let hits: Vec<usize> = (0..self.symbols.len())
                .filter(|&i| {
                    let chain = self.qualified(i);
                    if chain.len() < q.len() {
                        return false;
                    }
                    let tail = &chain[chain.len() - q.len()..];
                    tail.iter()
                        .zip(q)
                        .all(|(a, b)| eq(a, b) || eq(strip_selector(a), b))
                })
                .collect();
            if !hits.is_empty() {
                return hits;
            }
        }
        Vec::new()
    }

    pub fn suggest(&self, query: &str, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let norm = normalize_symbol_query(query);
        let q_segs = split_segments(&norm);
        let Some(&q_raw) = q_segs.last() else {
            return Vec::new();
        };
        let q_prefix = &q_segs[..q_segs.len().saturating_sub(1)];
        let q_lower = q_raw.to_ascii_lowercase();
        if q_lower.is_empty() {
            return Vec::new();
        }
        let q_toks = ident_tokens(q_raw);
        let q_canon: Vec<&str> = q_toks.iter().map(|t| canonical_abbrev(t)).collect();
        let q_flat: String = q_toks.concat();

        let mut scored: Vec<(u8, u8, usize, String)> = self
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, s)| !matches!(s.kind, Kind::Heading))
            .filter_map(|(i, s)| {
                let (tier, pen) =
                    score_symbol_match(q_raw, &q_lower, &q_toks, &q_canon, &q_flat, &s.name)?;
                let qual_pen = if q_prefix.is_empty() {
                    0
                } else {
                    let chain = self.qualified(i);
                    let parent_chain = &chain[..chain.len().saturating_sub(1)];
                    if qualifier_matches(parent_chain, q_prefix) {
                        0
                    } else {
                        1
                    }
                };
                Some((tier, qual_pen, pen, self.qualified_name(i)))
            })
            .collect();
        scored.sort();
        let mut out = Vec::with_capacity(limit.min(scored.len()));
        for (_, _, _, name) in scored {
            if !out.contains(&name) {
                out.push(name);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    /// Top-level symbol names (used by repo maps).
    pub fn top_level_names(&self) -> impl Iterator<Item = &Symbol> {
        self.symbols.iter().filter(|s| s.parent.is_none())
    }
}

pub fn split_segments(s: &str) -> Vec<&str> {
    s.split("::")
        .flat_map(|p| p.split(['.', '#', '/']))
        .filter(|p| !p.is_empty())
        .collect()
}

/// `Account:deposit` (a Lua method), as opposed to `a::b` paths and
/// Objective-C selectors such as `initWithFrame:style:`.
pub fn lua_method_query(q: &str) -> bool {
    q.contains(':') && !q.contains("::") && !q.ends_with(':')
}

pub(crate) fn heading_slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_dash = false;
    for c in s.to_lowercase().chars() {
        if c.is_alphanumeric() || c == '_' {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(c);
        } else if (c.is_whitespace() || c == '-') && !out.is_empty() {
            pending_dash = true;
        }
    }
    out
}

fn strip_selector(s: &str) -> &str {
    s.split(':').next().unwrap_or(s)
}

fn normalize_symbol_query(query: &str) -> String {
    let mut s = query.trim().trim_end_matches("()");
    if let Some((head, arity)) = s.rsplit_once('/')
        && !head.is_empty()
        && !arity.is_empty()
        && arity.bytes().all(|b| b.is_ascii_digit())
    {
        s = head.trim_end_matches("()");
    }
    while let Some(rest) = s
        .strip_prefix("crate::")
        .or_else(|| s.strip_prefix("self::"))
        .or_else(|| s.strip_prefix("super::"))
    {
        s = rest;
    }
    if s.contains(':') && !s.ends_with(':') {
        s.split("::")
            .map(|part| part.replace(':', "."))
            .collect::<Vec<_>>()
            .join("::")
    } else {
        s.to_string()
    }
}

fn ident_tokens(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let split = if cur.is_empty() {
            false
        } else {
            let prev = chars[i - 1];
            let next = chars.get(i + 1).copied();
            ((prev.is_lowercase() || prev.is_ascii_digit()) && c.is_uppercase())
                || (prev.is_uppercase() && c.is_uppercase() && next.is_some_and(char::is_lowercase))
        };
        if split {
            tokens.push(std::mem::take(&mut cur));
        }
        for lc in c.to_lowercase() {
            cur.push(lc);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn canonical_abbrev(tok: &str) -> &str {
    match tok {
        "cfg" | "conf" | "config" | "configuration" => "config",
        "ctx" | "context" => "context",
        "err" | "errs" | "error" | "errors" => "error",
        "req" | "reqs" | "request" | "requests" => "request",
        "resp" | "res" | "response" | "responses" => "response",
        "auth" | "authn" | "authz" | "authenticate" | "authentication" | "authorize"
        | "authorization" => "auth",
        "db" | "database" | "databases" => "database",
        "txn" | "tx" | "transaction" | "transactions" => "transaction",
        "idx" | "index" | "indices" | "indexes" => "index",
        "len" | "length" => "length",
        "str" | "string" | "strings" => "string",
        "buf" | "buffer" | "buffers" => "buffer",
        "dir" | "dirs" | "directory" | "directories" => "directory",
        "doc" | "docs" | "document" | "documents" | "documentation" => "document",
        "env" | "envs" | "environment" | "environments" => "environment",
        "fn" | "func" | "funcs" | "function" | "functions" => "function",
        "impl" | "implement" | "implementation" => "impl",
        "init" | "initial" | "initialize" | "initialization" | "initialise" => "init",
        "msg" | "msgs" | "message" | "messages" => "message",
        "opt" | "opts" | "option" | "options" => "option",
        "param" | "params" | "parameter" | "parameters" => "param",
        "pkg" | "pkgs" | "package" | "packages" => "package",
        "prev" | "previous" => "previous",
        "proc" | "procs" | "process" | "processes" => "process",
        "ptr" | "ptrs" | "pointer" | "pointers" => "pointer",
        "ref" | "refs" | "reference" | "references" => "reference",
        "repo" | "repos" | "repository" | "repositories" => "repository",
        "ret" | "return" | "returns" => "return",
        "src" | "source" | "sources" => "source",
        "svc" | "svcs" | "service" | "services" => "service",
        "srv" | "server" | "servers" => "server",
        "sym" | "syms" | "symbol" | "symbols" => "symbol",
        "tmp" | "temp" | "temporary" => "temp",
        "tok" | "toks" | "token" | "tokens" => "token",
        "util" | "utils" | "utility" | "utilities" => "util",
        "val" | "vals" | "value" | "values" => "value",
        "var" | "vars" | "variable" | "variables" => "variable",
        "ver" | "vers" | "version" | "versions" => "version",
        "ws" | "workspace" | "workspaces" => "workspace",
        _ => tok,
    }
}

fn qualifier_matches(parent_chain: &[&str], q_prefix: &[&str]) -> bool {
    if parent_chain.len() < q_prefix.len() {
        return false;
    }
    let tail = &parent_chain[parent_chain.len() - q_prefix.len()..];
    tail.iter().zip(q_prefix).all(|(a, b)| {
        if a.eq_ignore_ascii_case(b) {
            return true;
        }
        let at = ident_tokens(a);
        let bt = ident_tokens(b);
        !at.is_empty()
            && at.len() == bt.len()
            && at
                .iter()
                .zip(&bt)
                .all(|(x, y)| canonical_abbrev(x) == canonical_abbrev(y))
    })
}

fn token_overlap_score(q_canon: &[&str], n_canon: &[&str]) -> Option<usize> {
    if q_canon.is_empty() || n_canon.is_empty() {
        return None;
    }
    let mut used = vec![false; n_canon.len()];
    let mut exact = 0usize;
    let mut approx = 0usize;
    let mut unmatched_q = Vec::new();
    for &qt in q_canon {
        if let Some(pos) = n_canon
            .iter()
            .enumerate()
            .position(|(j, &nt)| !used[j] && qt == nt)
        {
            used[pos] = true;
            exact += 1;
        } else {
            unmatched_q.push(qt);
        }
    }
    for qt in unmatched_q {
        let best = n_canon
            .iter()
            .enumerate()
            .filter(|&(j, _)| !used[j])
            .find_map(|(j, &nt)| {
                let prefix =
                    (qt.len() >= 3 && nt.starts_with(qt)) || (nt.len() >= 3 && qt.starts_with(nt));
                let typo = qt.len() >= 4
                    && nt.len() >= 4
                    && crate::util::levenshtein(qt, nt)
                        <= if qt.len() >= 5 && nt.len() >= 5 { 2 } else { 1 };
                (prefix || typo).then_some(j)
            });
        if let Some(pos) = best {
            used[pos] = true;
            approx += 1;
        }
    }
    let matched = exact + approx;
    if matched == 0
        || matched * 2 < q_canon.len()
        || (matched < q_canon.len() && matched * 2 < n_canon.len())
    {
        return None;
    }
    Some((q_canon.len() - matched) * 8 + (n_canon.len() - matched) * 2 + approx * 3)
}

fn score_symbol_match(
    q_raw: &str,
    q_lower: &str,
    q_toks: &[String],
    q_canon: &[&str],
    q_flat: &str,
    cand: &str,
) -> Option<(u8, usize)> {
    let n_lower = cand.to_ascii_lowercase();
    if n_lower.is_empty() {
        return None;
    }
    let n_toks = ident_tokens(cand);
    let n_canon: Vec<&str> = n_toks.iter().map(|t| canonical_abbrev(t)).collect();
    let n_flat: String = n_toks.concat();
    if !q_flat.is_empty() && n_flat.is_empty() {
        return None;
    }
    let len_diff = n_lower.len().abs_diff(q_lower.len());

    if (!q_flat.is_empty() && !n_flat.is_empty() && n_flat == q_flat)
        || (!q_canon.is_empty() && n_canon == q_canon)
    {
        let sub = if cand.eq_ignore_ascii_case(q_raw) {
            0
        } else if q_toks == n_toks {
            1
        } else if q_flat == n_flat {
            2
        } else {
            3
        };
        return Some((0, sub * 100 + len_diff));
    }

    if n_lower.contains(q_lower)
        || q_lower.contains(&n_lower)
        || (!q_flat.is_empty()
            && !n_flat.is_empty()
            && (n_flat.contains(q_flat) || q_flat.contains(&n_flat)))
    {
        return Some((1, len_diff));
    }

    if let Some(pen) = token_overlap_score(q_canon, &n_canon) {
        return Some((2, pen * 100 + len_diff));
    }

    let mut d = crate::util::levenshtein(&n_lower, q_lower);
    if !q_flat.is_empty() && !n_flat.is_empty() {
        d = d.min(crate::util::levenshtein(&n_flat, q_flat));
    }
    if d <= (q_lower.len() / 3).max(2) {
        return Some((3, d * 100 + len_diff));
    }
    None
}

thread_local! {
    static PARSERS: RefCell<Vec<(LangId, Parser)>> = const { RefCell::new(Vec::new()) };
}

/// Apple SDK macros that tree-sitter's C-family grammars cannot parse
/// (`NS_ASSUME_NONNULL_BEGIN` alone derails error recovery for the rest of a
/// header). They are blanked with spaces — newlines and byte offsets are
/// preserved — before parsing. Type-defining macros like `NS_ENUM` are kept.
const APPLE_MACROS: &[&str] = &[
    "NS_ASSUME_NONNULL_BEGIN",
    "NS_ASSUME_NONNULL_END",
    "CF_ASSUME_NONNULL_BEGIN",
    "CF_ASSUME_NONNULL_END",
    "NS_HEADER_AUDIT_BEGIN",
    "NS_HEADER_AUDIT_END",
    "CF_EXTERN_C_BEGIN",
    "CF_EXTERN_C_END",
    "CF_IMPLICIT_BRIDGING_ENABLED",
    "CF_IMPLICIT_BRIDGING_DISABLED",
    "__BEGIN_DECLS",
    "__END_DECLS",
    "API_AVAILABLE",
    "API_UNAVAILABLE",
    "API_DEPRECATED",
    "API_DEPRECATED_WITH_REPLACEMENT",
    "API_AVAILABLE_BEGIN",
    "API_AVAILABLE_END",
    "NS_AVAILABLE",
    "NS_AVAILABLE_IOS",
    "NS_AVAILABLE_MAC",
    "NS_DEPRECATED",
    "NS_DEPRECATED_IOS",
    "NS_DEPRECATED_MAC",
    "NS_SWIFT_NAME",
    "NS_SWIFT_UNAVAILABLE",
    "NS_SWIFT_UI_ACTOR",
    "NS_SWIFT_SENDABLE",
    "NS_SWIFT_NONSENDABLE",
    "NS_SWIFT_ASYNC",
    "NS_SWIFT_ASYNC_NAME",
    "NS_REFINED_FOR_SWIFT",
    "NS_DESIGNATED_INITIALIZER",
    "NS_UNAVAILABLE",
    "NS_REQUIRES_SUPER",
    "NS_FORMAT_FUNCTION",
    "NS_RETURNS_RETAINED",
    "NS_RETURNS_NOT_RETAINED",
    "NS_NOESCAPE",
    "NS_ROOT_CLASS",
    "NS_EXTENSION_UNAVAILABLE",
    "NS_EXTENSION_UNAVAILABLE_IOS",
    "CF_RETURNS_RETAINED",
    "CF_RETURNS_NOT_RETAINED",
    "UI_APPEARANCE_SELECTOR",
    "IB_DESIGNABLE",
    "IBInspectable",
];

fn sanitize_apple_macros(src: &[u8]) -> Option<Vec<u8>> {
    if memchr::memmem::find(src, b"NS_").is_none()
        && memchr::memmem::find(src, b"API_").is_none()
        && memchr::memmem::find(src, b"CF_").is_none()
        && memchr::memmem::find(src, b"__BEGIN_DECLS").is_none()
    {
        return None;
    }
    let mut out: Option<Vec<u8>> = None;
    let n = src.len();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < n {
        if !(src[i].is_ascii_alphabetic() || src[i] == b'_') || (i > 0 && is_ident(src[i - 1])) {
            i += 1;
            continue;
        }
        let s = i;
        while i < n && is_ident(src[i]) {
            i += 1;
        }
        let word = &src[s..i];
        if !APPLE_MACROS.iter().any(|m| m.as_bytes() == word) {
            continue;
        }
        let mut end = i;
        let mut j = i;
        while j < n && (src[j] == b' ' || src[j] == b'\t') {
            j += 1;
        }
        if j < n && src[j] == b'(' {
            let mut depth = 0usize;
            while j < n {
                match src[j] {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            j += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            end = j;
        }
        let buf = out.get_or_insert_with(|| src.to_vec());
        for b in &mut buf[s..end] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
        i = end;
    }
    out
}

/// Luau function attributes (`@native`, `@checked`, `@[deprecated]`), which
/// the tree-sitter grammar predates. Attributes alone on their line become a
/// comment, so the definition's range still covers them like a decorator;
/// attributes followed by code are blanked. Offsets and newlines are kept.
fn sanitize_luau_attributes(src: &[u8]) -> Option<Vec<u8>> {
    memchr::memchr(b'@', src)?;
    let n = src.len();
    // `[[`, `[=[`, …: the level (number of `=`) of a long bracket at `i`.
    let long_open = |i: usize| -> Option<usize> {
        if src.get(i) != Some(&b'[') {
            return None;
        }
        let eq = src[i + 1..].iter().take_while(|&&b| b == b'=').count();
        (src.get(i + 1 + eq) == Some(&b'[')).then_some(eq)
    };
    let long_close = |mut j: usize, level: usize| -> usize {
        while j < n {
            if src[j] == b']' {
                let eq = src[j + 1..].iter().take_while(|&&b| b == b'=').count();
                if eq == level && src.get(j + 1 + eq) == Some(&b']') {
                    return j + eq + 2;
                }
            }
            j += 1;
        }
        n
    };
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0;
    while i < n {
        match src[i] {
            b'-' if src.get(i + 1) == Some(&b'-') => {
                i = match long_open(i + 2) {
                    Some(level) => long_close(i + 4 + level, level),
                    None => memchr::memchr(b'\n', &src[i..]).map_or(n, |p| i + p),
                };
            }
            b'[' if long_open(i).is_some() => {
                let level = long_open(i).unwrap_or(0);
                i = long_close(i + 2 + level, level);
            }
            q @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < n && src[i] != q && src[i] != b'\n' {
                    i += if src[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'@' => {
                let Some(mut end) = luau_attribute_end(src, i) else {
                    i += 1;
                    continue;
                };
                loop {
                    let ws = src[end..]
                        .iter()
                        .take_while(|&&b| b == b' ' || b == b'\t')
                        .count();
                    match luau_attribute_end(src, end + ws) {
                        Some(e) => end = e,
                        None => break,
                    }
                }
                let rest = &src[end..];
                let ws = rest
                    .iter()
                    .take_while(|&&b| b == b' ' || b == b'\t' || b == b'\r')
                    .count();
                let alone =
                    matches!(rest.get(ws), None | Some(b'\n')) || rest[ws..].starts_with(b"--");
                let buf = out.get_or_insert_with(|| src.to_vec());
                if alone {
                    buf[i] = b'-';
                    buf[i + 1] = b'-';
                    i = memchr::memchr(b'\n', &src[i..]).map_or(n, |p| i + p);
                } else {
                    buf[i..end].fill(b' ');
                    i = end;
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// End of a Luau attribute starting at `i` (`@name` or `@[...]` on one line).
fn luau_attribute_end(src: &[u8], i: usize) -> Option<usize> {
    if src.get(i) != Some(&b'@') {
        return None;
    }
    let n = src.len();
    let mut j = i + 1;
    if src.get(j) == Some(&b'[') {
        let mut depth = 0usize;
        while j < n && src[j] != b'\n' {
            match src[j] {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(j + 1);
                    }
                }
                _ => {}
            }
            j += 1;
        }
        return None;
    }
    if !src
        .get(j)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        return None;
    }
    while j < n && (src[j].is_ascii_alphanumeric() || src[j] == b'_') {
        j += 1;
    }
    Some(j)
}

fn strip_c_line_comments(line: &[u8]) -> String {
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    let n = line.len();
    let mut in_str = false;
    while i < n {
        let b = line[i];
        if in_str {
            out.push(b);
            if b == b'\\' && i + 1 < n {
                i += 1;
                out.push(line[i]);
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < n && line[i + 1] == b'/' {
            break;
        }
        if b == b'/' && i + 1 < n && line[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(line[i] == b'*' && line[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
            out.push(b' ');
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

fn c_preproc_keyword(line: &[u8]) -> Option<(&str, &str)> {
    let s = std::str::from_utf8(line).ok()?;
    let rest = s.trim_start().strip_prefix('#')?.trim_start();
    let end = rest.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
    if end == 0 {
        return None;
    }
    Some((&rest[..end], rest[end..].trim_start()))
}

fn is_cplusplus_guard_open(line: &[u8]) -> bool {
    let Some((kw, rest)) = c_preproc_keyword(line) else {
        return false;
    };
    let clean = strip_c_line_comments(rest.as_bytes());
    match kw {
        "ifdef" => clean == "__cplusplus",
        "if" => {
            let Some(after) = clean.strip_prefix("defined") else {
                return false;
            };
            let after = after.trim_start();
            if let Some(inner) = after.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                inner.trim() == "__cplusplus"
            } else {
                after == "__cplusplus"
            }
        }
        _ => false,
    }
}

fn is_extern_c_guard_body(body: &str) -> bool {
    let t = body.trim();
    if t == "}" || t == "};" {
        return true;
    }
    if let Some(after_extern) = t.strip_prefix("extern")
        && after_extern.starts_with(|c: char| c.is_ascii_whitespace())
        && let Some(after_c) = after_extern.trim_start().strip_prefix("\"C\"")
    {
        return after_c.trim() == "{";
    }
    false
}

fn blank_byte_span(buf: &mut [u8], start: usize, end: usize) {
    for b in &mut buf[start..end] {
        if *b != b'\n' && *b != b'\r' {
            *b = b' ';
        }
    }
}

fn line_byte_ranges(src: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for nl in memchr::memchr_iter(b'\n', src) {
        ranges.push((start, nl));
        start = nl + 1;
    }
    if start < src.len() {
        ranges.push((start, src.len()));
    }
    ranges
}

fn sanitize_extern_c_guards(src: &[u8]) -> Option<Vec<u8>> {
    memchr::memmem::find(src, b"__cplusplus")?;
    let ranges = line_byte_ranges(src);
    let mut out: Option<Vec<u8>> = None;
    let mut in_block = false;
    let mut i = 0usize;
    while i < ranges.len() {
        let (ls, le) = ranges[i];
        let line_i = &src[ls..le];
        if in_block || !is_cplusplus_guard_open(line_i) {
            in_block = update_block_comment_state(line_i, in_block);
            i += 1;
            continue;
        }
        let max_k = (i + 8).min(ranges.len());
        let mut matched_end = None;
        let mut body = String::new();
        let mut look_in_block = update_block_comment_state(line_i, false);
        for (k, &(ks, ke)) in ranges.iter().enumerate().take(max_k).skip(i + 1) {
            let line = &src[ks..ke];
            if !look_in_block && let Some((kw, _)) = c_preproc_keyword(line) {
                if kw == "endif" {
                    if is_extern_c_guard_body(&body) {
                        matched_end = Some((k, update_block_comment_state(line, false)));
                    }
                    break;
                }
                if matches!(
                    kw,
                    "if" | "ifdef" | "ifndef" | "elif" | "elifdef" | "elifndef" | "else"
                ) {
                    break;
                }
            }
            if !look_in_block {
                let part = strip_c_line_comments(line);
                if !part.is_empty() {
                    if !body.is_empty() {
                        body.push(' ');
                    }
                    body.push_str(&part);
                }
            }
            look_in_block = update_block_comment_state(line, look_in_block);
        }
        if let Some((end_line, next_in_block)) = matched_end {
            let buf = out.get_or_insert_with(|| src.to_vec());
            blank_byte_span(buf, ranges[i].0, ranges[end_line].1);
            in_block = next_in_block;
            i = end_line + 1;
        } else {
            in_block = update_block_comment_state(line_i, false);
            i += 1;
        }
    }
    out
}

const MAX_C_BRANCH_VIEWS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CondDir {
    If,
    Elif,
    Else,
    Endif,
}

fn line_has_backslash_cont(line: &[u8]) -> bool {
    let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
    trimmed.ends_with(b"\\")
}

fn update_block_comment_state(line: &[u8], mut in_block: bool) -> bool {
    let mut i = 0usize;
    let n = line.len();
    let mut quote: Option<u8> = None;
    while i < n {
        if in_block {
            if line[i] == b'*' && i + 1 < n && line[i + 1] == b'/' {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if line[i] == b'\\' && i + 1 < n {
                i += 2;
            } else {
                if line[i] == q {
                    quote = None;
                }
                i += 1;
            }
            continue;
        }
        if line[i] == b'/' && i + 1 < n && line[i + 1] == b'/' {
            break;
        }
        if line[i] == b'/' && i + 1 < n && line[i + 1] == b'*' {
            in_block = true;
            i += 2;
            continue;
        }
        if line[i] == b'"' || line[i] == b'\'' {
            quote = Some(line[i]);
        }
        i += 1;
    }
    in_block
}

fn classify_c_cond_lines(src: &[u8], ranges: &[(usize, usize)]) -> Vec<Option<CondDir>> {
    let mut dirs = vec![None; ranges.len()];
    let mut in_block = false;
    let mut in_cont = false;
    for (i, &(ls, le)) in ranges.iter().enumerate() {
        let line = &src[ls..le];
        if in_cont {
            in_cont = line_has_backslash_cont(line);
            continue;
        }
        if !in_block && let Some((kw, _)) = c_preproc_keyword(line) {
            dirs[i] = match kw {
                "if" | "ifdef" | "ifndef" => Some(CondDir::If),
                "elif" | "elifdef" | "elifndef" => Some(CondDir::Elif),
                "else" => Some(CondDir::Else),
                "endif" => Some(CondDir::Endif),
                _ => None,
            };
            if dirs[i].is_some() {
                in_cont = line_has_backslash_cont(line);
                continue;
            }
        }
        in_block = update_block_comment_state(line, in_block);
    }
    dirs
}

fn build_c_branch_views(src: &[u8]) -> Vec<Vec<u8>> {
    if memchr::memchr(b'#', src).is_none() {
        return Vec::new();
    }
    let ranges = line_byte_ranges(src);
    let dirs = classify_c_cond_lines(src, &ranges);
    let mut arm_counts: Vec<usize> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    for &d in &dirs {
        match d {
            Some(CondDir::If) => {
                let id = arm_counts.len();
                arm_counts.push(1);
                open.push(id);
            }
            Some(CondDir::Elif | CondDir::Else) => {
                if let Some(&id) = open.last() {
                    arm_counts[id] += 1;
                }
            }
            Some(CondDir::Endif) => {
                open.pop();
            }
            None => {}
        }
    }
    let max_arms = arm_counts.iter().copied().max().unwrap_or(1);
    if max_arms < 2 {
        return Vec::new();
    }
    struct CondFrame {
        parent_active: bool,
        target: usize,
        cur: usize,
    }
    let num_views = max_arms.min(MAX_C_BRANCH_VIEWS);
    let mut views = Vec::with_capacity(num_views);
    for v in 0..num_views {
        let mut buf = src.to_vec();
        let mut stack: Vec<CondFrame> = Vec::new();
        let mut block_idx = 0usize;
        let mut blank_cont = false;
        for (i, &(ls, le)) in ranges.iter().enumerate() {
            if blank_cont {
                blank_cont = line_has_backslash_cont(&src[ls..le]);
                blank_byte_span(&mut buf, ls, le);
                continue;
            }
            match dirs[i] {
                Some(CondDir::If) => {
                    let count = arm_counts[block_idx];
                    block_idx += 1;
                    let parent_active = stack
                        .last()
                        .is_none_or(|f| f.parent_active && f.cur == f.target);
                    let target = v.min(count.saturating_sub(1));
                    stack.push(CondFrame {
                        parent_active,
                        target,
                        cur: 0,
                    });
                    blank_cont = line_has_backslash_cont(&src[ls..le]);
                    blank_byte_span(&mut buf, ls, le);
                }
                Some(CondDir::Elif | CondDir::Else) => {
                    if let Some(top) = stack.last_mut() {
                        top.cur += 1;
                    }
                    blank_cont = line_has_backslash_cont(&src[ls..le]);
                    blank_byte_span(&mut buf, ls, le);
                }
                Some(CondDir::Endif) => {
                    stack.pop();
                    blank_cont = line_has_backslash_cont(&src[ls..le]);
                    blank_byte_span(&mut buf, ls, le);
                }
                None => {
                    let active = stack
                        .last()
                        .is_none_or(|f| f.parent_active && f.cur == f.target);
                    if !active {
                        blank_byte_span(&mut buf, ls, le);
                    }
                }
            }
        }
        views.push(buf);
    }
    views
}

fn merge_symbols(base: &mut Vec<Symbol>, extra: Vec<Symbol>) -> bool {
    let mut seen: std::collections::HashMap<(Kind, String, u32), u32> = base
        .iter()
        .enumerate()
        .map(|(i, s)| ((s.kind, s.name.clone(), s.def), i as u32))
        .collect();
    let mut map: Vec<Option<u32>> = vec![None; extra.len()];
    let mut added = false;
    for (vi, mut sym) in extra.into_iter().enumerate() {
        let new_parent = sym
            .parent
            .and_then(|p| map.get(p as usize).copied().flatten());
        let key = (sym.kind, sym.name.clone(), sym.def);
        if let Some(&existing) = seen.get(&key) {
            let cur = &mut base[existing as usize];
            if sym.end > cur.end {
                cur.end = sym.end;
                if sym.collapse.is_some() {
                    cur.collapse = sym.collapse;
                }
            } else if cur.collapse.is_none() && sym.collapse.is_some() {
                cur.collapse = sym.collapse;
            }
            map[vi] = Some(existing);
            continue;
        }
        sym.parent = new_parent;
        sym.depth = new_parent.map_or(0, |p| base[p as usize].depth + 1);
        let idx = base.len() as u32;
        seen.insert(key, idx);
        base.push(sym);
        map[vi] = Some(idx);
        added = true;
    }
    added
}

fn sort_merged_symbols(syms: &mut Vec<Symbol>) {
    let mut order: Vec<usize> = (0..syms.len()).collect();
    order.sort_by_key(|&i| (syms[i].def, syms[i].depth, syms[i].start, i));
    let mut inv = vec![0u32; syms.len()];
    for (new_idx, &old_idx) in order.iter().enumerate() {
        inv[old_idx] = new_idx as u32;
    }
    let old = std::mem::take(syms);
    let mut slots: Vec<Option<Symbol>> = old.into_iter().map(Some).collect();
    syms.reserve(order.len());
    for old_idx in order {
        let mut s = slots[old_idx].take().unwrap();
        s.parent = s.parent.map(|p| inv[p as usize]);
        syms.push(s);
    }
}

/// Source with constructs the grammar cannot parse blanked in place.
fn sanitize(lang: LangId, src: &[u8]) -> Option<Vec<u8>> {
    match lang {
        LangId::ObjC | LangId::C | LangId::Cpp => {
            let mut out = sanitize_apple_macros(src);
            if let Some(next) = sanitize_extern_c_guards(out.as_deref().unwrap_or(src)) {
                out = Some(next);
            }
            out
        }
        LangId::Luau => sanitize_luau_attributes(src),
        _ => None,
    }
}

fn eof_point(src: &[u8]) -> Point {
    match memchr::memrchr(b'\n', src) {
        Some(last_nl) => {
            let row = memchr::memchr_iter(b'\n', &src[..=last_nl]).count();
            Point::new(row, src.len() - last_nl - 1)
        }
        None => Point::new(0, src.len()),
    }
}

fn parse_with(lang: LangId, src: &[u8], limits: Option<&Limits>) -> Option<tree_sitter::Tree> {
    if limits.is_some_and(Limits::expired) {
        return None;
    }
    let grammar = lang.grammar()?;
    let needs_nl = !src.is_empty() && !src.ends_with(b"\n");
    let len = src.len();
    let mut read_cb = |byte_offset: usize, _pos: Point| -> &[u8] {
        if byte_offset < len {
            &src[byte_offset..]
        } else if needs_nl && byte_offset == len {
            b"\n"
        } else {
            b""
        }
    };
    let mut progress_cb = |_state: &tree_sitter::ParseState| -> ControlFlow<()> {
        if limits.is_some_and(Limits::expired) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let mut tree = PARSERS.with(|cell| {
        let mut parsers = cell.borrow_mut();
        let idx = match parsers.iter().position(|(l, _)| *l == lang) {
            Some(i) => i,
            None => {
                let mut p = Parser::new();
                p.set_language(&grammar).ok()?;
                parsers.push((lang, p));
                parsers.len() - 1
            }
        };
        let parser = &mut parsers[idx].1;
        let opts = limits.map(|_| ParseOptions::new().progress_callback(&mut progress_cb));
        let res = parser.parse_with_options(&mut read_cb, None, opts);
        if res.is_none() {
            parser.reset();
        }
        res
    })?;
    if needs_nl {
        let eof_pt = eof_point(src);
        tree.edit(&InputEdit {
            start_byte: len,
            old_end_byte: len + 1,
            new_end_byte: len,
            start_position: eof_pt,
            old_end_position: Point {
                row: eof_pt.row + 1,
                column: 0,
            },
            new_end_position: eof_pt,
        });
    }
    Some(tree)
}

/// The tree, the sanitized source it was parsed from (if any) and the
/// grammar used. A `.lua` file that Lua cannot parse but Luau can is Luau
/// (Roblox projects often keep Luau in `.lua` files).
fn parse_best(
    lang: LangId,
    src: &[u8],
    limits: Option<&Limits>,
) -> Option<(tree_sitter::Tree, Option<Vec<u8>>, LangId)> {
    if lang.is_structured_data() || limits.is_some_and(Limits::expired) {
        return None;
    }
    let cleaned = sanitize(lang, src);
    let tree = parse_with(lang, cleaned.as_deref().unwrap_or(src), limits)?;
    if lang == LangId::Lua && tree.root_node().has_error() {
        if limits.is_some_and(Limits::expired) {
            return None;
        }
        let luau = sanitize(LangId::Luau, src);
        match parse_with(LangId::Luau, luau.as_deref().unwrap_or(src), limits) {
            Some(t) if !t.root_node().has_error() => return Some((t, luau, LangId::Luau)),
            None if limits.is_some_and(Limits::expired) => return None,
            _ => {}
        }
    }
    Some((tree, cleaned, lang))
}

/// Parse `src` into a syntax tree (code languages only). Byte offsets match
/// `src` exactly (Apple SDK macros and Luau attributes are blanked in place,
/// not removed).
pub fn parse_tree(lang: LangId, src: &[u8]) -> Option<tree_sitter::Tree> {
    parse_tree_bounded(lang, src, None)
}

/// Like [`parse_tree`], aborting mid-parse when `limits` expires or is cancelled.
pub fn parse_tree_bounded(
    lang: LangId,
    src: &[u8],
    limits: Option<&Limits>,
) -> Option<tree_sitter::Tree> {
    parse_best(lang, src, limits).map(|(tree, _, _)| tree)
}

/// Parse `src` and extract its outline. Returns `None` if the language has no
/// grammar or parsing failed.
pub fn parse_outline(lang: LangId, src: &[u8], lines: &[u32]) -> Option<Outline> {
    parse_outline_bounded(lang, src, lines, None)
}

/// Like [`parse_outline`], respecting wall-clock deadline and cancellation.
pub fn parse_outline_bounded(
    lang: LangId,
    src: &[u8],
    lines: &[u32],
    limits: Option<&Limits>,
) -> Option<Outline> {
    parse_outline_with_tree_bounded(lang, src, lines, limits).map(|(o, _)| o)
}

/// [`parse_outline`], also handing back the syntax tree it was read from
/// (`None` for structured data, which has no tree) so a caller that needs
/// both parses once.
pub fn parse_outline_with_tree(
    lang: LangId,
    src: &[u8],
    lines: &[u32],
) -> Option<(Outline, Option<tree_sitter::Tree>)> {
    parse_outline_with_tree_bounded(lang, src, lines, None)
}

/// Like [`parse_outline_with_tree`], respecting wall-clock deadline and cancellation.
pub fn parse_outline_with_tree_bounded(
    lang: LangId,
    src: &[u8],
    lines: &[u32],
    limits: Option<&Limits>,
) -> Option<(Outline, Option<tree_sitter::Tree>)> {
    if limits.is_some_and(Limits::expired) {
        return None;
    }
    if lang.is_structured_data() {
        return Some((crate::structured::outline(lang, src, lines), None));
    }
    let (tree, cleaned, lang) = parse_best(lang, src, limits)?;
    let orig_src = src;
    let src: &[u8] = cleaned.as_deref().unwrap_or(src);
    let mut ex = Extractor {
        lang,
        src,
        orig_src,
        lines,
        syms: Vec::new(),
        elide: Vec::new(),
        module_doc: None,
        file_attrs: Vec::new(),
        spans: Vec::new(),
        elide_comments: Vec::new(),
        doc_lines: Vec::new(),
        plain_comments: Vec::new(),
    };
    let root = tree.root_node();
    ex.extract_file_metadata(root);
    ex.run(root);
    if matches!(lang, LangId::C | LangId::Cpp)
        && root.has_error()
        && orig_src.len() <= crate::source::MAX_PARSE
        && !limits.is_some_and(Limits::expired)
    {
        let mut added_any = false;
        for view in build_c_branch_views(src) {
            if limits.is_some_and(Limits::expired) {
                break;
            }
            let Some(vtree) = parse_with(lang, &view, limits) else {
                continue;
            };
            let mut vex = Extractor {
                lang,
                src: &view,
                orig_src,
                lines,
                syms: Vec::new(),
                elide: Vec::new(),
                module_doc: None,
                file_attrs: Vec::new(),
                spans: Vec::new(),
                elide_comments: Vec::new(),
                doc_lines: Vec::new(),
                plain_comments: Vec::new(),
            };
            vex.run(vtree.root_node());
            if merge_symbols(&mut ex.syms, vex.syms) {
                added_any = true;
            }
        }
        if added_any {
            sort_merged_symbols(&mut ex.syms);
        }
    }
    if lang == LangId::Python {
        ex.elide_docstring(root);
    }
    ex.collect_spans_and_comments(root);
    let outline = Outline {
        symbols: ex.syms,
        elide: ex.elide,
        luau: lang == LangId::Luau,
        module_doc: ex.module_doc,
        file_attrs: ex.file_attrs,
        links: Vec::new(),
        spans: ex.spans,
        elide_comments: ex.elide_comments,
    };
    Some((outline, Some(tree)))
}

struct Def<'t> {
    kind: Kind,
    name: String,
    scope: Option<String>,
    /// Node whose start (plus preceding docs) begins the symbol's range.
    outer: Node<'t>,
    /// Node the range ends with (usually the definition itself).
    last: Node<'t>,
    /// Byte offset where the label begins.
    label_from: usize,
    /// Body node: label ends here and skeletons collapse its interior.
    body: Option<Node<'t>>,
    /// For containers: the node whose children are scanned for members.
    scan: Option<Node<'t>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocLineKind {
    OuterSlash,
    InnerSlash,
}

#[derive(Clone, Copy, Debug)]
struct DocLineEntry {
    row: u32,
    kind: DocLineKind,
    indent: u32,
    has_text: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlainCommentKind {
    Slash,
    Hash,
}

#[derive(Clone, Copy, Debug)]
struct PlainCommentEntry {
    row: u32,
    kind: PlainCommentKind,
    has_text: bool,
}

struct Extractor<'a> {
    lang: LangId,
    src: &'a [u8],
    orig_src: &'a [u8],
    lines: &'a [u32],
    syms: Vec<Symbol>,
    elide: Vec<(u32, u32)>,
    module_doc: Option<String>,
    file_attrs: Vec<String>,
    spans: Vec<ByteSpan>,
    elide_comments: Vec<(u32, u32)>,
    doc_lines: Vec<DocLineEntry>,
    plain_comments: Vec<PlainCommentEntry>,
}

const MAX_NAME: usize = 120;
const MAX_LABEL: usize = 180;
const MAX_DOC: usize = 120;
const MAX_ATTR: usize = 120;

impl<'a> Extractor<'a> {
    fn run(&mut self, root: Node<'_>) {
        let mut stack: Vec<(Node<'_>, Option<u32>, u16)> = vec![(root, None, 0)];
        let mut kids: Vec<Node<'_>> = Vec::new();
        while let Some((node, parent, depth)) = stack.pop() {
            if let Some(def) = self.classify(node, parent) {
                let idx = self.emit(&def, parent, depth);
                if let Some(scan) = def.scan {
                    kids.clear();
                    let mut c = scan.walk();
                    kids.extend(scan.named_children(&mut c));
                    for k in kids.iter().rev() {
                        stack.push((*k, Some(idx), depth + 1));
                    }
                }
                continue;
            }
            if self.opaque(node.kind()) {
                continue;
            }
            kids.clear();
            let mut c = node.walk();
            kids.extend(node.named_children(&mut c));
            for k in kids.iter().rev() {
                stack.push((*k, parent, depth));
            }
        }
    }

    fn opaque(&self, kind: &str) -> bool {
        matches!(
            kind,
            "comment"
                | "line_comment"
                | "block_comment"
                | "string"
                | "string_literal"
                | "raw_string_literal"
                | "template_string"
                | "regex"
                | "interpreted_string_literal"
                | "heredoc_body"
                | "jsx_element"
                | "jsx_self_closing_element"
        )
    }

    fn text(&self, n: Node<'_>) -> &'a str {
        std::str::from_utf8(&self.src[n.start_byte()..n.end_byte()]).unwrap_or("")
    }

    fn field_text(&self, n: Node<'_>, field: &str) -> Option<String> {
        n.child_by_field_name(field)
            .map(|c| clip(&squash(self.text(c)), MAX_NAME))
    }

    fn parent_kind(&self, parent: Option<u32>) -> Option<Kind> {
        parent.map(|p| self.syms[p as usize].kind)
    }

    fn in_type(&self, parent: Option<u32>) -> bool {
        self.parent_kind(parent)
            .is_some_and(|k| k.is_type_like() && k != Kind::Module)
    }

    fn comment_prefix(&self) -> &'static str {
        match self.lang {
            LangId::Python | LangId::Ruby | LangId::Bash => "#",
            LangId::Lua | LangId::Luau => "--",
            _ => "//",
        }
    }

    fn fn_kind(&self, parent: Option<u32>) -> Kind {
        if self.in_type(parent) {
            Kind::Method
        } else {
            Kind::Function
        }
    }

    /// Standard definition: named via the `name` field, body via `body`.
    fn simple<'t>(&self, n: Node<'t>, kind: Kind, container: bool) -> Option<Def<'t>> {
        let name = self.field_text(n, "name")?;
        Some(self.with_name(n, kind, container, name))
    }

    fn with_name<'t>(&self, n: Node<'t>, kind: Kind, container: bool, name: String) -> Def<'t> {
        let body = n.child_by_field_name("body");
        let outer = self.climb(n);
        let label_from = if self.label_includes_wrapper(outer) {
            outer.start_byte()
        } else {
            n.start_byte()
        };
        Def {
            kind,
            name,
            scope: None,
            outer,
            last: n,
            label_from,
            body,
            scan: if container {
                Some(body.unwrap_or(n))
            } else {
                None
            },
        }
    }

    /// Climb through wrapper nodes (export statements, decorators, templates).
    fn climb<'t>(&self, mut n: Node<'t>) -> Node<'t> {
        while let Some(p) = n.parent() {
            let wrap = match self.lang {
                LangId::JavaScript | LangId::TypeScript | LangId::Tsx => {
                    matches!(p.kind(), "export_statement" | "ambient_declaration")
                }
                LangId::Python => p.kind() == "decorated_definition",
                LangId::Cpp => p.kind() == "template_declaration",
                _ => false,
            };
            if !wrap {
                break;
            }
            n = p;
        }
        n
    }

    fn label_includes_wrapper(&self, outer: Node<'_>) -> bool {
        matches!(
            outer.kind(),
            "export_statement"
                | "ambient_declaration"
                | "template_declaration"
                | "lexical_declaration"
                | "variable_declaration"
        )
    }

    fn classify<'t>(&self, n: Node<'t>, parent: Option<u32>) -> Option<Def<'t>> {
        let k = n.kind();
        match self.lang {
            LangId::Rust => self.rust(n, k, parent),
            LangId::Python => self.python(n, k, parent),
            LangId::JavaScript | LangId::TypeScript | LangId::Tsx => self.js(n, k, parent),
            LangId::Go => self.go(n, k),
            LangId::Java => self.java(n, k),
            LangId::C | LangId::Cpp => self.c_like(n, k, parent),
            LangId::ObjC => self.objc(n, k, parent),
            LangId::CSharp => self.csharp(n, k),
            LangId::Ruby => self.ruby(n, k, parent),
            LangId::Php => self.php(n, k, parent),
            LangId::Bash => match k {
                "function_definition" => self.simple(n, Kind::Function, false),
                _ => None,
            },
            LangId::Swift => self.swift(n, k, parent),
            LangId::Kotlin => self.kotlin(n, k, parent),
            LangId::Scala => self.scala(n, k, parent),
            LangId::Lua | LangId::Luau => self.lua(n, k),
            LangId::Markdown | LangId::AsciiDoc | LangId::Json | LangId::Yaml | LangId::Toml => {
                None
            }
        }
    }

    fn rust<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "function_item" => self.simple(n, self.fn_kind(parent), false),
            "function_signature_item" => self.simple(n, Kind::Method, false),
            "struct_item" | "union_item" => self.simple(n, Kind::Struct, false),
            "enum_item" => self.simple(n, Kind::Enum, false),
            "trait_item" => self.simple(n, Kind::Trait, true),
            "impl_item" => {
                let ty = n.child_by_field_name("type")?;
                let name = strip_generics(self.text(ty)).to_string();
                Some(self.with_name(n, Kind::Impl, true, name))
            }
            "mod_item" => {
                let has_body = n.child_by_field_name("body").is_some();
                self.simple(n, Kind::Module, has_body)
            }
            "const_item" | "static_item" => self.simple(n, Kind::Const, false),
            "type_item" => self.simple(n, Kind::Type, false),
            "macro_definition" => self.simple(n, Kind::Macro, false),
            _ => None,
        }
    }

    fn python<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "function_definition" => self.simple(n, self.fn_kind(parent), false),
            "class_definition" => self.simple(n, Kind::Class, true),
            _ => None,
        }
    }

    fn js<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                self.simple(n, Kind::Function, false)
            }
            "class_declaration" | "abstract_class_declaration" => self.simple(n, Kind::Class, true),
            "class" => self.simple(n, Kind::Class, true),
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                let name = self.field_text(n, "name")?;
                let kind = if name == "constructor" {
                    Kind::Constructor
                } else {
                    Kind::Method
                };
                Some(self.with_name(n, kind, false, name))
            }
            "interface_declaration" => self.simple(n, Kind::Interface, true),
            "type_alias_declaration" => self.simple(n, Kind::Type, false),
            "enum_declaration" => self.simple(n, Kind::Enum, false),
            "internal_module" | "module" => {
                let name = self.field_text(n, "name")?;
                let name = name.trim_matches(|c| c == '"' || c == '\'').to_string();
                Some(self.with_name(n, Kind::Module, true, name))
            }
            "variable_declarator" => self.js_declarator(n, parent),
            "public_field_definition" | "field_definition" => {
                let value = n.child_by_field_name("value")?;
                let body = js_function_body(value)?;
                let name = self
                    .field_text(n, "name")
                    .or_else(|| self.field_text(n, "property"))?;
                let mut d = self.with_name(n, Kind::Method, false, name);
                d.body = Some(body);
                Some(d)
            }
            "pair" => {
                let value = n.child_by_field_name("value")?;
                if !matches!(
                    value.kind(),
                    "arrow_function" | "function_expression" | "function"
                ) {
                    return None;
                }
                let key = self.field_text(n, "key")?;
                let key = key.trim_matches(|c| c == '"' || c == '\'').to_string();
                let mut d = self.with_name(n, Kind::Method, false, key);
                d.body = value.child_by_field_name("body");
                Some(d)
            }
            "call_expression" => self.js_test_call(n),
            _ => None,
        }
    }

    fn js_declarator<'t>(&self, n: Node<'t>, parent: Option<u32>) -> Option<Def<'t>> {
        let value = n.child_by_field_name("value")?;
        let (kind, body, container) = match value.kind() {
            "class" => (Kind::Class, value.child_by_field_name("body"), true),
            _ => (self.fn_kind(parent), Some(js_function_body(value)?), false),
        };
        let name = self.field_text(n, "name")?;
        // Range covers `export const x = ...` when the declaration has a single declarator.
        let mut outer = n;
        if let Some(p) = n.parent()
            && matches!(p.kind(), "lexical_declaration" | "variable_declaration")
            && p.named_child_count() == 1
        {
            outer = self.climb(p);
        }
        Some(Def {
            kind,
            name,
            scope: None,
            outer,
            last: n,
            label_from: outer.start_byte(),
            body,
            scan: if container { body } else { None },
        })
    }

    /// `describe("...", () => {...})`, `it(...)`, `test(...)` blocks.
    fn js_test_call<'t>(&self, n: Node<'t>) -> Option<Def<'t>> {
        let func = n.child_by_field_name("function")?;
        let base = match func.kind() {
            "identifier" => self.text(func),
            "member_expression" => {
                let obj = func.child_by_field_name("object")?;
                if obj.kind() != "identifier" {
                    return None;
                }
                self.text(obj)
            }
            _ => return None,
        };
        let container = match base {
            "describe" | "suite" | "context" => true,
            "it" | "test" | "specify" | "bench" => false,
            _ => return None,
        };
        let args = n.child_by_field_name("arguments")?;
        let mut c = args.walk();
        let list: Vec<Node<'t>> = args.named_children(&mut c).collect();
        let first = list.first()?;
        if !matches!(first.kind(), "string" | "template_string") {
            return None;
        }
        let title = clip(&squash(self.text(*first)), MAX_NAME);
        let callback = list.iter().rev().find(|a| {
            matches!(
                a.kind(),
                "arrow_function" | "function_expression" | "function"
            )
        })?;
        let body = callback.child_by_field_name("body");
        let outer = match n.parent() {
            Some(p) if p.kind() == "expression_statement" => p,
            _ => n,
        };
        let name = title
            .trim_matches(|c| c == '"' || c == '\'' || c == '`')
            .to_string();
        Some(Def {
            kind: Kind::Test,
            name,
            scope: None,
            outer,
            last: n,
            label_from: n.start_byte(),
            body,
            scan: if container { body } else { None },
        })
    }

    fn go<'t>(&self, n: Node<'t>, k: &str) -> Option<Def<'t>> {
        match k {
            "function_declaration" => self.simple(n, Kind::Function, false),
            "method_declaration" => {
                let mut d = self.simple(n, Kind::Method, false)?;
                if let Some(recv) = n.child_by_field_name("receiver") {
                    let t = self.text(recv);
                    let ty = t
                        .trim_matches(|c| c == '(' || c == ')')
                        .split_whitespace()
                        .last()
                        .unwrap_or("")
                        .trim_start_matches('*');
                    let ty = strip_generics(ty);
                    if !ty.is_empty() {
                        d.scope = Some(ty.to_string());
                    }
                }
                Some(d)
            }
            "type_spec" | "type_alias" => {
                let ty = n.child_by_field_name("type");
                let kind = match ty.map(|t| t.kind()) {
                    Some("struct_type") => Kind::Struct,
                    Some("interface_type") => Kind::Interface,
                    _ => Kind::Type,
                };
                let name = self.field_text(n, "name")?;
                let mut d = self.with_name(n, kind, false, name);
                if let Some(p) = n.parent()
                    && p.kind() == "type_declaration"
                    && p.named_child_count() == 1
                {
                    d.outer = p;
                    d.label_from = p.start_byte();
                }
                if let Some(t) = ty {
                    if matches!(t.kind(), "struct_type" | "interface_type") {
                        d.body = Some(t);
                    }
                    if t.kind() == "interface_type" {
                        d.scan = Some(t);
                    }
                }
                Some(d)
            }
            "method_elem" | "method_spec" => self.simple(n, Kind::Method, false),
            _ => None,
        }
    }

    fn java<'t>(&self, n: Node<'t>, k: &str) -> Option<Def<'t>> {
        match k {
            "class_declaration" | "record_declaration" => self.simple(n, Kind::Class, true),
            "interface_declaration" | "annotation_type_declaration" => {
                self.simple(n, Kind::Interface, true)
            }
            "enum_declaration" => self.simple(n, Kind::Enum, true),
            "method_declaration" => self.simple(n, Kind::Method, false),
            "constructor_declaration" | "compact_constructor_declaration" => {
                self.simple(n, Kind::Constructor, false)
            }
            _ => None,
        }
    }

    fn c_like<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        let cpp = self.lang == LangId::Cpp;
        match k {
            "function_definition" => {
                let decl = n.child_by_field_name("declarator")?;
                let name = self.declarator_name(decl)?;
                let kind = if self.in_type(parent) || name.contains("::") {
                    Kind::Method
                } else {
                    Kind::Function
                };
                let mut d = self.with_name(n, kind, false, name);
                split_cpp_scope(&mut d);
                Some(d)
            }
            "declaration" | "field_declaration" => {
                let decl = n.child_by_field_name("declarator")?;
                if !has_function_declarator(decl) {
                    return None;
                }
                let name = self.declarator_name(decl)?;
                let kind = if k == "field_declaration" || self.in_type(parent) {
                    Kind::Method
                } else {
                    Kind::Function
                };
                let mut d = self.with_name(n, kind, false, name);
                split_cpp_scope(&mut d);
                Some(d)
            }
            "struct_specifier" | "union_specifier" | "class_specifier" | "enum_specifier" => {
                n.child_by_field_name("body")?;
                let kind = match k {
                    "class_specifier" => Kind::Class,
                    "enum_specifier" => Kind::Enum,
                    _ => Kind::Struct,
                };
                let container = cpp && kind != Kind::Enum;
                self.simple(n, kind, container)
            }
            "type_definition" => {
                let decl = n.child_by_field_name("declarator")?;
                let name = clip(&squash(self.text(decl)), MAX_NAME);
                let ty = n.child_by_field_name("type");
                let kind = match ty.map(|t| t.kind()) {
                    Some("struct_specifier" | "union_specifier") => Kind::Struct,
                    Some("enum_specifier") => Kind::Enum,
                    _ => Kind::Type,
                };
                let mut d = self.with_name(n, kind, false, name);
                d.body = ty.and_then(|t| t.child_by_field_name("body"));
                Some(d)
            }
            "namespace_definition" => {
                let name = self
                    .field_text(n, "name")
                    .unwrap_or_else(|| "(anonymous)".to_string());
                Some(self.with_name(n, Kind::Module, true, name))
            }
            "preproc_function_def" => self.simple(n, Kind::Macro, false),
            _ => None,
        }
    }

    fn declarator_name(&self, mut d: Node<'_>) -> Option<String> {
        for _ in 0..16 {
            match d.kind() {
                "identifier"
                | "field_identifier"
                | "qualified_identifier"
                | "destructor_name"
                | "operator_name"
                | "type_identifier"
                | "template_function" => {
                    return Some(clip(&squash(self.text(d)), MAX_NAME));
                }
                _ => d = d.child_by_field_name("declarator")?,
            }
        }
        None
    }

    fn objc<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "class_interface" | "class_implementation" | "protocol_declaration" => {
                let mut c = n.walk();
                let ident = n
                    .named_children(&mut c)
                    .find(|ch| matches!(ch.kind(), "identifier" | "type_identifier"))?;
                let mut name = self.text(ident).to_string();
                if let Some(cat) = n.child_by_field_name("category") {
                    name = format!("{name}({})", self.text(cat));
                }
                let kind = match k {
                    "protocol_declaration" => Kind::Interface,
                    "class_implementation" => Kind::Impl,
                    _ => Kind::Class,
                };
                let mut d = self.with_name(n, kind, true, name);
                d.scan = Some(n);
                Some(d)
            }
            "method_declaration" | "method_definition" => {
                let name = self.objc_selector(n)?;
                let mut d = self.with_name(n, Kind::Method, false, name);
                let mut c = n.walk();
                d.body = n
                    .named_children(&mut c)
                    .find(|ch| ch.kind() == "compound_statement");
                Some(d)
            }
            _ => self.c_like(n, k, parent),
        }
    }

    fn objc_selector(&self, n: Node<'_>) -> Option<String> {
        let mut c = n.walk();
        let mut parts = String::new();
        let mut keyword = false;
        for ch in n.named_children(&mut c) {
            match ch.kind() {
                "identifier" if parts.is_empty() => parts.push_str(self.text(ch)),
                "method_parameter" => {
                    keyword = true;
                    parts.push(':');
                }
                "keyword_declarator" => {
                    keyword = true;
                    if let Some(kw) = ch.child_by_field_name("keyword") {
                        parts.push_str(self.text(kw));
                    }
                    parts.push(':');
                }
                "identifier" if keyword => {
                    parts.push_str(self.text(ch));
                }
                _ => {}
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(clip(&parts, MAX_NAME))
        }
    }

    fn csharp<'t>(&self, n: Node<'t>, k: &str) -> Option<Def<'t>> {
        match k {
            "namespace_declaration" | "file_scoped_namespace_declaration" => {
                let mut d = self.simple(n, Kind::Module, true)?;
                if d.scan.is_none() {
                    d.scan = Some(n);
                }
                Some(d)
            }
            "class_declaration" | "record_declaration" => self.simple(n, Kind::Class, true),
            "struct_declaration" | "record_struct_declaration" => {
                self.simple(n, Kind::Struct, true)
            }
            "interface_declaration" => self.simple(n, Kind::Interface, true),
            "enum_declaration" => self.simple(n, Kind::Enum, false),
            "method_declaration" | "operator_declaration" | "conversion_operator_declaration" => {
                let name = self
                    .field_text(n, "name")
                    .or_else(|| {
                        self.field_text(n, "operator")
                            .map(|o| format!("operator {o}"))
                    })
                    .unwrap_or_else(|| "operator".to_string());
                Some(self.with_name(n, Kind::Method, false, name))
            }
            "constructor_declaration" | "destructor_declaration" => {
                self.simple(n, Kind::Constructor, false)
            }
            "property_declaration" => {
                let mut d = self.simple(n, Kind::Property, false)?;
                d.body = n.child_by_field_name("accessors");
                Some(d)
            }
            "indexer_declaration" => {
                let mut d = self.with_name(n, Kind::Property, false, "this[]".to_string());
                d.body = n.child_by_field_name("accessors");
                Some(d)
            }
            "delegate_declaration" => self.simple(n, Kind::Type, false),
            _ => None,
        }
    }

    fn ruby<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "class" => self.simple(n, Kind::Class, true),
            "module" => self.simple(n, Kind::Module, true),
            "singleton_class" => Some(self.with_name(n, Kind::Class, true, "<< self".to_string())),
            "method" => self.simple(n, self.fn_kind(parent), false),
            "singleton_method" => {
                let name = self.field_text(n, "name")?;
                Some(self.with_name(n, Kind::Method, false, name))
            }
            "call" => {
                let method = n.child_by_field_name("method")?;
                let m = self.text(method);
                let container = match m {
                    "describe" | "context" | "feature" | "shared_examples" => true,
                    "it" | "specify" | "scenario" => false,
                    _ => return None,
                };
                let block = n.child_by_field_name("block")?;
                let args = n.child_by_field_name("arguments");
                let title = args
                    .and_then(|a| a.named_child(0))
                    .map(|a| squash(self.text(a)))
                    .unwrap_or_default();
                let name = clip(title.trim_matches(|c| c == '"' || c == '\''), MAX_NAME);
                let body = block.child_by_field_name("body").or(Some(block));
                Some(Def {
                    kind: Kind::Test,
                    name,
                    scope: None,
                    outer: n,
                    last: n,
                    label_from: n.start_byte(),
                    body,
                    scan: if container { body } else { None },
                })
            }
            _ => None,
        }
    }

    fn php<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "namespace_definition" => {
                let has_body = n.child_by_field_name("body").is_some();
                self.simple(n, Kind::Module, has_body)
            }
            "class_declaration" | "trait_declaration" => self.simple(n, Kind::Class, true),
            "interface_declaration" => self.simple(n, Kind::Interface, true),
            "enum_declaration" => self.simple(n, Kind::Enum, true),
            "function_definition" => self.simple(n, self.fn_kind(parent), false),
            "method_declaration" => {
                let name = self.field_text(n, "name")?;
                let kind = if name == "__construct" {
                    Kind::Constructor
                } else {
                    Kind::Method
                };
                Some(self.with_name(n, kind, false, name))
            }
            _ => None,
        }
    }

    fn swift<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "class_declaration" => {
                let dk = n
                    .child_by_field_name("declaration_kind")
                    .map(|c| self.text(c))
                    .unwrap_or("class");
                let kind = match dk {
                    "struct" => Kind::Struct,
                    "enum" => Kind::Enum,
                    "extension" => Kind::Impl,
                    _ => Kind::Class,
                };
                let name = strip_generics(&self.field_text(n, "name")?).to_string();
                Some(self.with_name(n, kind, true, name))
            }
            "protocol_declaration" => self.simple(n, Kind::Interface, true),
            "function_declaration" => self.simple(n, self.fn_kind(parent), false),
            "protocol_function_declaration" => self.simple(n, Kind::Method, false),
            "init_declaration" => {
                Some(self.with_name(n, Kind::Constructor, false, "init".to_string()))
            }
            "deinit_declaration" => {
                Some(self.with_name(n, Kind::Method, false, "deinit".to_string()))
            }
            "subscript_declaration" => {
                Some(self.with_name(n, Kind::Method, false, "subscript".to_string()))
            }
            "typealias_declaration" => self.simple(n, Kind::Type, false),
            "property_declaration" => {
                // Computed properties (`var body: some View { ... }`) are worth outlining.
                let mut c = n.walk();
                let computed = n
                    .named_children(&mut c)
                    .find(|ch| ch.kind() == "computed_property")?;
                let name = self.field_text(n, "name")?;
                let mut d = self.with_name(n, Kind::Property, false, name);
                d.body = Some(computed);
                Some(d)
            }
            _ => None,
        }
    }

    fn kotlin<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        let child_of_kind = |kinds: &[&str]| {
            let mut c = n.walk();
            n.named_children(&mut c)
                .find(|ch| kinds.contains(&ch.kind()))
        };
        match k {
            "class_declaration" | "object_declaration" | "companion_object" => {
                let name = self
                    .field_text(n, "name")
                    .unwrap_or_else(|| "companion object".to_string());
                let is_interface = {
                    let mut c = n.walk();
                    n.children(&mut c).any(|ch| ch.kind() == "interface")
                };
                let kind = if is_interface {
                    Kind::Interface
                } else {
                    Kind::Class
                };
                let mut d = self.with_name(n, kind, true, name);
                let body = child_of_kind(&["class_body", "enum_class_body"]);
                d.body = body;
                d.scan = Some(body.unwrap_or(n));
                Some(d)
            }
            "function_declaration" => {
                let name = self.field_text(n, "name")?;
                let mut d = self.with_name(n, self.fn_kind(parent), false, name);
                d.body = child_of_kind(&["function_body"]);
                Some(d)
            }
            "secondary_constructor" => {
                let mut d = self.with_name(n, Kind::Constructor, false, "constructor".to_string());
                d.body = child_of_kind(&["block"]);
                Some(d)
            }
            "type_alias" => {
                let name = child_of_kind(&["identifier", "type_identifier"])
                    .map(|c| self.text(c).to_string())
                    .or_else(|| self.field_text(n, "type"))?;
                Some(self.with_name(n, Kind::Type, false, name))
            }
            _ => None,
        }
    }

    fn scala<'t>(&self, n: Node<'t>, k: &str, parent: Option<u32>) -> Option<Def<'t>> {
        match k {
            "class_definition" | "object_definition" | "enum_definition" => {
                self.simple(n, Kind::Class, true)
            }
            "trait_definition" => self.simple(n, Kind::Trait, true),
            "function_definition" => self.simple(n, self.fn_kind(parent), false),
            "function_declaration" => self.simple(n, Kind::Method, false),
            "type_definition" => self.simple(n, Kind::Type, false),
            _ => None,
        }
    }

    /// Lua and Luau: `function M.f()` and `M.f = function()` are functions
    /// scoped to `M`; `function C:m()` is a method of `C`.
    fn lua<'t>(&self, n: Node<'t>, k: &str) -> Option<Def<'t>> {
        match k {
            "function_declaration" => {
                let (scope, name, method) = self.lua_name(n.child_by_field_name("name")?);
                let kind = if method { Kind::Method } else { Kind::Function };
                let mut d = self.with_name(n, kind, false, name);
                d.scope = scope;
                Some(d)
            }
            "assignment_statement" | "variable_declaration" => {
                // `M.foo = function(...) ... end`, `local foo = function(...) ... end`
                let assign = if k == "variable_declaration" {
                    n.named_child(0)
                        .filter(|c| c.kind() == "assignment_statement")?
                } else {
                    n
                };
                let vars = assign.named_child(0)?;
                let vals = assign.named_child(1)?;
                let func = if vals.kind() == "function_definition" {
                    vals
                } else {
                    vals.named_child(0)
                        .filter(|f| f.kind() == "function_definition")?
                };
                let target = vars.child_by_field_name("name").unwrap_or(vars);
                let (scope, name, method) = self.lua_name(target);
                let kind = if method { Kind::Method } else { Kind::Function };
                let mut d = self.with_name(n, kind, false, name);
                d.scope = scope;
                d.body = func.child_by_field_name("body");
                d.last = n;
                Some(d)
            }
            "field" => {
                // `local M = { run = function(cfg) ... end }`
                let func = n
                    .child_by_field_name("value")
                    .filter(|v| v.kind() == "function_definition")?;
                let key = n
                    .child_by_field_name("name")
                    .filter(|c| c.kind() == "identifier")?;
                let name = clip(self.text(key), MAX_NAME);
                let mut d = self.with_name(n, Kind::Function, false, name);
                d.scope = n.parent().and_then(|t| self.lua_table_owner(t));
                d.body = func.child_by_field_name("body");
                Some(d)
            }
            // Luau `type Name<T> = ...` / `export type Name = {...}`
            "type_definition" => {
                let name = strip_generics(self.text(n.child_by_field_name("name")?));
                if name.is_empty() {
                    return None;
                }
                let mut d = self.with_name(n, Kind::Type, false, clip(name, MAX_NAME));
                // A table type spanning lines is the body: the label stops before it.
                let mut c = n.walk();
                d.body = n
                    .named_children(&mut c)
                    .find(|t| t.kind() == "object_type" && end_row(*t) > t.start_position().row);
                Some(d)
            }
            _ => None,
        }
    }

    /// `M.a.b` → scope `M.a`, name `b`; `C:m` → scope `C`, name `m`, a method.
    fn lua_name(&self, target: Node<'_>) -> (Option<String>, String, bool) {
        let part = |field: &str| {
            target
                .child_by_field_name(field)
                .map(|c| clip(&squash(self.text(c)), MAX_NAME))
        };
        let split = match target.kind() {
            "dot_index_expression" => part("table").zip(part("field")).map(|p| (p, false)),
            "method_index_expression" => part("table").zip(part("method")).map(|p| (p, true)),
            _ => None,
        };
        match split {
            Some(((table, name), method)) => (Some(table), name, method),
            None => (None, clip(&squash(self.text(target)), MAX_NAME), false),
        }
    }

    /// The name a table constructor is bound to (`local M = {...}`, a field
    /// of such a table, ...), or `None` for anonymous tables.
    fn lua_table_owner(&self, mut table: Node<'_>) -> Option<String> {
        let mut keys: Vec<&str> = Vec::new();
        for _ in 0..8 {
            if table.kind() != "table_constructor" {
                break;
            }
            let Some(p) = table.parent() else { break };
            match p.kind() {
                "field" => {
                    let key = p
                        .child_by_field_name("name")
                        .filter(|c| c.kind() == "identifier")?;
                    keys.push(self.text(key));
                    table = p.parent()?;
                }
                "expression_list" => {
                    if p.named_child(0).map(|v| v.id()) == Some(table.id())
                        && let Some(target) = p
                            .parent()
                            .filter(|a| a.kind() == "assignment_statement")
                            .and_then(|a| a.named_child(0))
                            .and_then(|v| v.child_by_field_name("name"))
                    {
                        keys.push(self.text(target));
                    }
                    break;
                }
                _ => break,
            }
        }
        if keys.is_empty() {
            return None;
        }
        keys.reverse();
        Some(clip(&squash(&keys.join(".")), MAX_NAME))
    }

    /// Long docstring as the first statement of `block`: keep its first line.
    fn elide_docstring(&mut self, block: Node<'_>) {
        if let Some(first) = block.named_child(0)
            && first.kind() == "expression_statement"
            && first.named_child(0).is_some_and(|s| s.kind() == "string")
        {
            let (a, b) = (first.start_position().row, end_row(first));
            if b >= a + 4 {
                self.elide.push((a as u32 + 1, b as u32));
            }
        }
    }

    fn emit(&mut self, d: &Def<'_>, parent: Option<u32>, depth: u16) -> u32 {
        if self.lang == LangId::Python
            && d.kind == Kind::Class
            && let Some(body) = d.body
        {
            self.elide_docstring(body);
        }
        let def_row = d.outer.start_position().row as u32;
        let start = self.doc_start(d.outer) as u32;
        let end = end_row(d.last).max(end_row(d.outer)) as u32;
        let label_to = match d.body {
            Some(b) if b.start_byte() > d.label_from => b.start_byte(),
            _ => d.last.end_byte().min(d.label_from + 400),
        };
        let mut raw = &self.src[d.label_from.min(label_to)..label_to];
        if d.body.is_none() && d.scan.is_some() {
            // Body-less containers (ObjC @interface): keep the first line only.
            let nl = memchr::memchr(b'\n', raw).unwrap_or(raw.len());
            raw = &raw[..nl];
        }
        let label = make_label(raw, self.comment_prefix());
        let collapse = if d.kind.collapsible() && d.scan.is_none() {
            d.body.and_then(|b| self.collapse_range(d.last, b))
        } else {
            None
        };
        let name = if d.name.is_empty() {
            "_".to_string()
        } else {
            d.name.clone()
        };
        let (visibility, is_test, attrs, container_sig) = self.extract_symbol_metadata(d, parent);
        self.syms.push(Symbol {
            kind: d.kind,
            name,
            scope: d.scope.clone(),
            label,
            start,
            def: def_row,
            end,
            collapse,
            parent,
            depth,
            visibility,
            is_test,
            attrs,
            container_sig,
            value_shape: None,
        });
        (self.syms.len() - 1) as u32
    }

    fn extract_file_metadata(&mut self, root: Node<'_>) {
        match self.lang {
            LangId::Rust => self.extract_rust_file_metadata(root),
            LangId::Go => self.extract_go_file_metadata(root),
            LangId::Python => self.extract_python_file_metadata(root),
            _ => {}
        }
    }

    fn extract_rust_file_metadata(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        let mut doc_lines: Vec<String> = Vec::new();
        let mut doc_last_row: Option<usize> = None;
        let mut scanning_doc = true;
        for child in root.named_children(&mut cursor) {
            let k = child.kind();
            if k == "inner_attribute_item" {
                if let Some(attr) = normalize_rust_attr(self.text(child)) {
                    self.file_attrs.push(attr);
                }
                if !doc_lines.is_empty() {
                    scanning_doc = false;
                }
                continue;
            }
            if !scanning_doc {
                continue;
            }
            match k {
                "shebang" => {}
                "line_comment" => {
                    let t = self.text(child);
                    if let Some(rest) = t.strip_prefix("//!") {
                        let row = child.start_position().row;
                        if let Some(prev) = doc_last_row
                            && row > prev + 1
                        {
                            scanning_doc = false;
                            continue;
                        }
                        let trimmed = rest.trim();
                        if trimmed.is_empty() {
                            if !doc_lines.is_empty() {
                                scanning_doc = false;
                            }
                        } else {
                            doc_lines.push(trimmed.to_string());
                        }
                        doc_last_row = Some(row);
                    } else if !doc_lines.is_empty() {
                        scanning_doc = false;
                    }
                }
                "block_comment" => {
                    let t = self.text(child);
                    if doc_lines.is_empty()
                        && let Some(inner) =
                            t.strip_prefix("/*!").and_then(|s| s.strip_suffix("*/"))
                    {
                        self.module_doc = extract_block_doc_sentence(inner);
                        scanning_doc = false;
                    } else if !doc_lines.is_empty() {
                        scanning_doc = false;
                    }
                }
                _ => {
                    scanning_doc = false;
                }
            }
        }
        if self.module_doc.is_none() && !doc_lines.is_empty() {
            self.module_doc = first_sentence(&doc_lines.join(" "));
        }
    }

    fn extract_go_file_metadata(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        let mut pkg_node: Option<Node<'_>> = None;
        for child in root.named_children(&mut cursor) {
            match child.kind() {
                "comment" => {
                    let t = self.text(child).trim();
                    if let Some(rest) = t.strip_prefix("//go:build") {
                        let attr = format!("go:build{}", rest);
                        self.file_attrs.push(clip_chars(&squash(&attr), MAX_ATTR));
                    } else if let Some(rest) = t
                        .strip_prefix("// +build")
                        .or_else(|| t.strip_prefix("//+build"))
                    {
                        let attr = format!("+build{}", rest);
                        self.file_attrs.push(clip_chars(&squash(&attr), MAX_ATTR));
                    }
                }
                "package_clause" => {
                    pkg_node = Some(child);
                    break;
                }
                _ => {}
            }
        }
        let Some(pkg) = pkg_node else {
            return;
        };
        let mut comments: Vec<Node<'_>> = Vec::new();
        let mut expected_row = pkg.start_position().row;
        let mut cur = pkg;
        while let Some(prev) = cur.prev_named_sibling() {
            if prev.kind() != "comment" || end_row(prev) + 1 < expected_row {
                break;
            }
            let t = self.text(prev);
            if is_directive_comment(LangId::Go, t) {
                break;
            }
            comments.push(prev);
            expected_row = prev.start_position().row;
            cur = prev;
        }
        if comments.is_empty() {
            return;
        }
        comments.reverse();
        let mut para: Vec<String> = Vec::new();
        for c in comments {
            let t = self.text(c);
            if let Some(rest) = t.strip_prefix("//") {
                let line = rest.trim();
                if line.is_empty() {
                    if !para.is_empty() {
                        break;
                    }
                } else {
                    para.push(line.to_string());
                }
            } else if let Some(inner) = t.strip_prefix("/*").and_then(|s| s.strip_suffix("*/")) {
                for line in inner.lines() {
                    let cleaned = line.trim().trim_start_matches('*').trim();
                    if cleaned.is_empty() {
                        if !para.is_empty() {
                            break;
                        }
                    } else {
                        para.push(cleaned.to_string());
                    }
                }
                break;
            }
        }
        if para.first().is_some_and(|l| l.starts_with("Package ")) {
            self.module_doc = first_sentence(&para.join(" "));
        }
    }

    fn extract_python_file_metadata(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        let Some(first_stmt) = root
            .named_children(&mut cursor)
            .find(|c| c.kind() != "comment")
        else {
            return;
        };
        if let Some(s) = python_plain_docstring_node(first_stmt, self.src) {
            self.module_doc = extract_python_docstring_sentence(self.text(s));
        }
    }

    fn extract_symbol_metadata(
        &self,
        d: &Def<'_>,
        parent: Option<u32>,
    ) -> (Visibility, bool, Vec<String>, Option<String>) {
        let parent_test = parent.is_some_and(|p| self.syms[p as usize].is_test);
        match self.lang {
            LangId::Rust => self.rust_metadata(d, parent, parent_test),
            LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
                self.js_metadata(d, parent_test)
            }
            LangId::Python => self.python_metadata(d, parent_test),
            LangId::Go => self.go_metadata(d),
            _ => (
                Visibility::Unknown,
                d.kind == Kind::Test || parent_test,
                Vec::new(),
                None,
            ),
        }
    }

    fn rust_metadata(
        &self,
        d: &Def<'_>,
        parent: Option<u32>,
        parent_test: bool,
    ) -> (Visibility, bool, Vec<String>, Option<String>) {
        let attrs = self.collect_preceding_attrs(d.outer, "attribute_item", normalize_rust_attr);
        let vis = if let Some(v) = self.rust_node_visibility(d.last) {
            v
        } else if d.last.kind() == "impl_item" {
            Visibility::Unknown
        } else if self.in_rust_trait_impl(d.last) {
            Visibility::Public
        } else if self.in_rust_trait(d.last) {
            parent.map_or(Visibility::Private, |p| self.syms[p as usize].visibility)
        } else if d.kind == Kind::Macro {
            if attrs.iter().any(|a| a == "macro_export") {
                Visibility::Public
            } else {
                Visibility::Private
            }
        } else {
            Visibility::Private
        };
        let file_is_test = self.file_attrs.iter().any(|a| is_rust_test_attr(a));
        let is_test = parent_test || file_is_test || attrs.iter().any(|a| is_rust_test_attr(a));
        let container_sig = match d.last.kind() {
            "impl_item" => self.header_sig(d.last.start_byte(), d.body, d.last.end_byte()),
            "trait_item" if has_child_kind(d.last, &["trait_bounds", "where_clause"]) => {
                let start = first_child_byte_skipping(d.last, &["visibility_modifier"])
                    .unwrap_or_else(|| d.last.start_byte());
                self.header_sig(start, d.body, d.last.end_byte())
            }
            _ => None,
        };
        (vis, is_test, attrs, container_sig)
    }

    fn js_metadata(
        &self,
        d: &Def<'_>,
        parent_test: bool,
    ) -> (Visibility, bool, Vec<String>, Option<String>) {
        let mut attrs =
            self.collect_preceding_attrs(d.outer, "decorator", normalize_decorator_attr);
        if d.outer.id() != d.last.id() {
            self.push_child_decorators(d.outer, &mut attrs);
        }
        self.push_child_decorators(d.last, &mut attrs);

        let vis = match d.last.kind() {
            "call_expression" | "pair" => Visibility::Unknown,
            "method_definition"
            | "method_signature"
            | "abstract_method_signature"
            | "public_field_definition"
            | "field_definition" => {
                let restricted = self.js_member_is_private(d.last, &d.name);
                if restricted {
                    Visibility::Private
                } else {
                    Visibility::Public
                }
            }
            _ => {
                if is_js_exported(d.last) {
                    Visibility::Public
                } else {
                    Visibility::Private
                }
            }
        };
        let is_test = d.kind == Kind::Test || parent_test;
        let container_sig = match d.last.kind() {
            "class_declaration" | "abstract_class_declaration" | "interface_declaration"
                if has_child_kind(d.last, &["class_heritage", "extends_type_clause"]) =>
            {
                let start = first_child_byte_skipping(d.last, &["decorator"])
                    .unwrap_or_else(|| d.last.start_byte());
                self.header_sig(start, d.body, d.last.end_byte())
            }
            _ => None,
        };
        (vis, is_test, attrs, container_sig)
    }

    fn python_metadata(
        &self,
        d: &Def<'_>,
        parent_test: bool,
    ) -> (Visibility, bool, Vec<String>, Option<String>) {
        let mut attrs = Vec::new();
        if d.outer.kind() == "decorated_definition" {
            self.push_child_decorators(d.outer, &mut attrs);
        }
        let vis = if !d.name.starts_with('_')
            || (d.name.len() > 4 && d.name.starts_with("__") && d.name.ends_with("__"))
        {
            Visibility::Public
        } else {
            Visibility::Private
        };
        let is_test = parent_test
            || d.name.starts_with("test_")
            || (d.kind == Kind::Class && d.name.starts_with("Test"))
            || attrs.iter().any(|a| a.starts_with("pytest.mark"));
        let container_sig = if d.last.kind() == "class_definition"
            && d.last
                .child_by_field_name("superclasses")
                .is_some_and(|s| s.named_child_count() > 0)
        {
            self.header_sig(d.last.start_byte(), d.body, d.last.end_byte())
        } else {
            None
        };
        (vis, is_test, attrs, container_sig)
    }

    fn go_metadata(&self, d: &Def<'_>) -> (Visibility, bool, Vec<String>, Option<String>) {
        let vis = match d.name.chars().next() {
            Some(c) if c.is_uppercase() => Visibility::Public,
            Some(_) => Visibility::Private,
            None => Visibility::Unknown,
        };
        let is_test = d.kind == Kind::Function && is_go_test_name(&d.name);
        (vis, is_test, Vec::new(), None)
    }

    fn rust_node_visibility(&self, n: Node<'_>) -> Option<Visibility> {
        let mut c = n.walk();
        let vis = n
            .named_children(&mut c)
            .find(|ch| ch.kind() == "visibility_modifier")?;
        if self.text(vis).trim() == "pub" {
            Some(Visibility::Public)
        } else {
            Some(Visibility::Private)
        }
    }

    fn in_rust_trait_impl(&self, n: Node<'_>) -> bool {
        n.parent()
            .filter(|p| p.kind() == "declaration_list")
            .and_then(|p| p.parent())
            .is_some_and(|g| g.kind() == "impl_item" && g.child_by_field_name("trait").is_some())
    }

    fn in_rust_trait(&self, n: Node<'_>) -> bool {
        n.parent()
            .filter(|p| p.kind() == "declaration_list")
            .and_then(|p| p.parent())
            .is_some_and(|g| g.kind() == "trait_item")
    }

    fn js_member_is_private(&self, n: Node<'_>, name: &str) -> bool {
        if name.starts_with('#') {
            return true;
        }
        if n.child_by_field_name("name")
            .is_some_and(|nm| nm.kind() == "private_property_identifier")
        {
            return true;
        }
        let mut c = n.walk();
        n.named_children(&mut c).any(|ch| {
            ch.kind() == "accessibility_modifier"
                && matches!(self.text(ch).trim(), "private" | "protected")
        })
    }

    fn collect_preceding_attrs(
        &self,
        outer: Node<'_>,
        attr_kind: &str,
        normalize: fn(&str) -> Option<String>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = outer;
        while let Some(prev) = cur.prev_named_sibling() {
            let k = prev.kind();
            if k == attr_kind {
                if let Some(a) = normalize(self.text(prev)) {
                    out.push(a);
                }
                cur = prev;
                continue;
            }
            if is_comment_kind(k) {
                cur = prev;
                continue;
            }
            break;
        }
        out.reverse();
        out
    }

    fn push_child_decorators(&self, n: Node<'_>, out: &mut Vec<String>) {
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            if ch.kind() == "decorator"
                && let Some(a) = normalize_decorator_attr(self.text(ch))
            {
                out.push(a);
            }
        }
    }

    fn header_sig(
        &self,
        from: usize,
        body: Option<Node<'_>>,
        fallback_end: usize,
    ) -> Option<String> {
        let to = match body {
            Some(b) if b.start_byte() > from => b.start_byte(),
            _ => fallback_end.min(from + 400),
        };
        if to <= from {
            return None;
        }
        let s = make_label(&self.src[from..to], self.comment_prefix());
        if s.is_empty() {
            None
        } else {
            Some(clip_chars(&s, MAX_NAME))
        }
    }

    fn is_standalone_line_start(&self, n: Node<'_>) -> bool {
        let row = n.start_position().row;
        let Some(&line_start) = self.lines.get(row) else {
            return false;
        };
        let s = line_start as usize;
        let e = n.start_byte().min(self.orig_src.len());
        !self.orig_src[s.min(e)..e]
            .iter()
            .any(|b| !b.is_ascii_whitespace())
    }

    fn is_whole_line_node(&self, n: Node<'_>) -> bool {
        if !self.is_standalone_line_start(n) {
            return false;
        }
        let er = end_row(n);
        let line_end = self
            .lines
            .get(er + 1)
            .map(|&x| x as usize)
            .unwrap_or(self.orig_src.len());
        let after_start = n.end_byte().min(line_end);
        !self.orig_src[after_start..line_end]
            .iter()
            .any(|b| !b.is_ascii_whitespace())
    }

    fn collect_spans_and_comments(&mut self, root: Node<'_>) {
        enum SpanWork<'t> {
            Visit(Node<'t>),
            Emit(usize, usize, SpanKind),
        }

        let mut cursor = root.walk();
        let mut stack: Vec<SpanWork<'_>> = vec![SpanWork::Visit(root)];
        let mut kids: Vec<Node<'_>> = Vec::new();
        let mut holes: Vec<Node<'_>> = Vec::new();
        let mut segs: Vec<SpanWork<'_>> = Vec::new();

        while let Some(item) = stack.pop() {
            match item {
                SpanWork::Emit(s, e, kind) => self.push_span(s, e, kind),
                SpanWork::Visit(node) => {
                    let k = node.kind();
                    if is_comment_kind(k) {
                        self.handle_comment_node(node);
                        continue;
                    }
                    if let Some(imp_kind) = self.import_or_reexport_kind(node) {
                        self.handle_import_node(node, imp_kind, &mut cursor);
                        continue;
                    }
                    if is_span_string_kind(self.lang, k) {
                        if node.named_child_count() == 0 {
                            self.push_span(node.start_byte(), node.end_byte(), SpanKind::String);
                            continue;
                        }
                        holes.clear();
                        for ch in node.named_children(&mut cursor) {
                            if is_string_hole_kind(ch.kind()) {
                                holes.push(ch);
                            }
                        }
                        if holes.is_empty() {
                            self.push_span(node.start_byte(), node.end_byte(), SpanKind::String);
                        } else {
                            segs.clear();
                            let mut pos = node.start_byte();
                            for &h in &holes {
                                if h.start_byte() > pos {
                                    segs.push(SpanWork::Emit(
                                        pos,
                                        h.start_byte(),
                                        SpanKind::String,
                                    ));
                                }
                                segs.push(SpanWork::Visit(h));
                                pos = h.end_byte();
                            }
                            if node.end_byte() > pos {
                                segs.push(SpanWork::Emit(pos, node.end_byte(), SpanKind::String));
                            }
                            for seg in segs.drain(..).rev() {
                                stack.push(seg);
                            }
                        }
                        continue;
                    }
                    if node.named_child_count() == 0 {
                        continue;
                    }
                    if self.lang == LangId::Python && is_python_docstring_container(node) {
                        self.record_python_elidable_docstring(node, &mut cursor);
                    }
                    kids.clear();
                    kids.extend(node.named_children(&mut cursor));
                    for &ch in kids.iter().rev() {
                        stack.push(SpanWork::Visit(ch));
                    }
                }
            }
        }
        self.elide_doc_line_continuations();
        self.elide_plain_comments();
        merge_line_ranges(&mut self.elide_comments);
    }

    fn row_is_blank_or_comment_span(&self, row: u32) -> bool {
        let Some(&start) = self.lines.get(row as usize) else {
            return true;
        };
        let s = start as usize;
        let e = self
            .lines
            .get(row as usize + 1)
            .map_or(self.orig_src.len(), |&next| next as usize)
            .min(self.orig_src.len());
        let Some(rel) = self.orig_src[s.min(e)..e]
            .iter()
            .position(|b| !b.is_ascii_whitespace())
        else {
            return true;
        };
        let pos = (s + rel) as u32;
        let idx = self.spans.partition_point(|sp| sp.end <= pos);
        self.spans.get(idx).is_some_and(|sp| {
            sp.start <= pos
                && pos < sp.end
                && matches!(sp.kind, SpanKind::Comment | SpanKind::DirectiveComment)
        })
    }

    fn elide_plain_comments(&mut self) {
        if self.plain_comments.is_empty() {
            return;
        }
        self.plain_comments.sort_unstable_by_key(|e| e.row);
        self.plain_comments.dedup_by_key(|e| e.row);
        let mut keep = vec![false; self.plain_comments.len()];

        for sym in &self.syms {
            if sym.start >= sym.def {
                continue;
            }
            let mut run_end_idx: Option<usize> = None;
            let mut r = sym.def;
            while r > sym.start {
                r -= 1;
                if let Ok(idx) = self.plain_comments.binary_search_by_key(&r, |e| e.row) {
                    run_end_idx = Some(idx);
                    break;
                }
                if self.row_is_blank_or_comment_span(r) {
                    break;
                }
            }
            let Some(end_idx) = run_end_idx else {
                continue;
            };
            let run_kind = self.plain_comments[end_idx].kind;
            let mut start_idx = end_idx;
            while start_idx > 0 {
                let prev = self.plain_comments[start_idx - 1];
                let cur = self.plain_comments[start_idx];
                if prev.row + 1 == cur.row && prev.row >= sym.start && prev.kind == run_kind {
                    start_idx -= 1;
                } else {
                    break;
                }
            }
            if let Some(summary_idx) =
                (start_idx..=end_idx).find(|&k| self.plain_comments[k].has_text)
            {
                for flag in &mut keep[start_idx..=summary_idx] {
                    *flag = true;
                }
            }
        }

        for (idx, entry) in self.plain_comments.iter().enumerate() {
            if !keep[idx] {
                self.elide_comments.push((entry.row, entry.row));
            }
        }
    }

    fn elide_doc_line_continuations(&mut self) {
        if self.doc_lines.len() < 2 {
            return;
        }
        self.doc_lines.sort_unstable_by_key(|e| e.row);
        self.doc_lines.dedup_by_key(|e| e.row);
        let mut i = 0;
        while i < self.doc_lines.len() {
            let head = self.doc_lines[i];
            let mut j = i;
            while j + 1 < self.doc_lines.len() {
                let next = self.doc_lines[j + 1];
                if next.row == self.doc_lines[j].row + 1
                    && next.kind == head.kind
                    && next.indent == head.indent
                {
                    j += 1;
                } else {
                    break;
                }
            }
            if j > i {
                let summary_idx = (i..=j).find(|&k| self.doc_lines[k].has_text).unwrap_or(i);
                let tail_start = self.doc_lines[summary_idx].row + 1;
                let tail_end = self.doc_lines[j].row;
                if tail_start <= tail_end {
                    self.elide_comments.push((tail_start, tail_end));
                }
            }
            i = j + 1;
        }
    }

    fn handle_comment_node(&mut self, node: Node<'_>) {
        let orig = std::str::from_utf8(
            &self.orig_src[node.start_byte().min(self.orig_src.len())
                ..node.end_byte().min(self.orig_src.len())],
        )
        .unwrap_or("");
        if self.lang == LangId::Luau && orig.starts_with('@') {
            return;
        }
        let kind = if node.kind() == "hash_bang_line"
            || node.kind() == "shebang"
            || is_directive_comment(self.lang, orig)
        {
            SpanKind::DirectiveComment
        } else {
            SpanKind::Comment
        };
        self.push_span(node.start_byte(), node.end_byte(), kind);
        if kind != SpanKind::Comment || !self.is_whole_line_node(node) {
            return;
        }
        let sr = node.start_position().row as u32;
        let er = end_row(node) as u32;
        if sr == er {
            if let Some((doc_kind, has_text)) = line_doc_comment(self.lang, orig) {
                self.doc_lines.push(DocLineEntry {
                    row: sr,
                    kind: doc_kind,
                    indent: node.start_position().column as u32,
                    has_text,
                });
                return;
            }
            if is_block_doc_comment(self.lang, orig) {
                return;
            }
            if let Some((plain_kind, has_text)) = plain_line_comment(orig) {
                self.plain_comments.push(PlainCommentEntry {
                    row: sr,
                    kind: plain_kind,
                    has_text,
                });
                return;
            }
            self.elide_comments.push((sr, er));
        } else if is_block_doc_comment(self.lang, orig) {
            if let Some(tail_start) = block_doc_elide_start(sr, er, orig) {
                self.elide_comments.push((tail_start, er));
            }
        } else {
            self.elide_comments.push((sr, er));
        }
    }

    fn handle_import_node<'t>(
        &mut self,
        node: Node<'t>,
        imp_kind: SpanKind,
        cursor: &mut tree_sitter::TreeCursor<'t>,
    ) {
        let mut comments: Vec<Node<'_>> = Vec::new();
        let mut scan: Vec<Node<'_>> = vec![node];
        let mut tmp: Vec<Node<'_>> = Vec::new();
        while let Some(cur) = scan.pop() {
            if is_comment_kind(cur.kind()) {
                comments.push(cur);
                continue;
            }
            if cur.named_child_count() == 0 {
                continue;
            }
            tmp.clear();
            tmp.extend(cur.named_children(cursor));
            for &ch in tmp.iter().rev() {
                scan.push(ch);
            }
        }
        if comments.is_empty() {
            self.push_span(node.start_byte(), node.end_byte(), imp_kind);
            return;
        }
        let mut pos = node.start_byte();
        for c in comments {
            if c.start_byte() > pos {
                self.push_span(pos, c.start_byte(), imp_kind);
            }
            self.handle_comment_node(c);
            pos = c.end_byte();
        }
        if node.end_byte() > pos {
            self.push_span(pos, node.end_byte(), imp_kind);
        }
    }

    fn import_or_reexport_kind(&self, node: Node<'_>) -> Option<SpanKind> {
        let k = node.kind();
        match self.lang {
            LangId::Rust => match k {
                "use_declaration" | "extern_crate_declaration" => {
                    if self.rust_node_visibility(node) == Some(Visibility::Public) {
                        Some(SpanKind::ReExport)
                    } else {
                        Some(SpanKind::Import)
                    }
                }
                _ => None,
            },
            LangId::TypeScript | LangId::Tsx | LangId::JavaScript => match k {
                "import_statement" | "import_alias" | "import_require_clause" => {
                    Some(SpanKind::Import)
                }
                "lexical_declaration" | "variable_declaration" if self.is_js_require_decl(node) => {
                    Some(SpanKind::Import)
                }
                "expression_statement" if self.is_js_require_stmt(node) => Some(SpanKind::Import),
                "export_statement" if node.child_by_field_name("source").is_some() => {
                    Some(SpanKind::ReExport)
                }
                _ => None,
            },
            LangId::Python => match k {
                "import_statement" | "import_from_statement" | "future_import_statement" => {
                    Some(SpanKind::Import)
                }
                _ => None,
            },
            LangId::Go => (k == "import_declaration").then_some(SpanKind::Import),
            LangId::Scala => match k {
                "import_declaration" => Some(SpanKind::Import),
                "export_declaration" => Some(SpanKind::ReExport),
                _ => None,
            },
            _ => match k {
                "import_declaration"
                | "import_header"
                | "preproc_include"
                | "preproc_import"
                | "module_import"
                | "using_directive"
                | "namespace_use_declaration" => Some(SpanKind::Import),
                _ => None,
            },
        }
    }

    fn is_js_require_decl(&self, node: Node<'_>) -> bool {
        let mut cursor = node.walk();
        let mut has_decl = false;
        for ch in node.named_children(&mut cursor) {
            if is_comment_kind(ch.kind()) {
                continue;
            }
            if ch.kind() != "variable_declarator" {
                return false;
            }
            let Some(val) = ch.child_by_field_name("value") else {
                return false;
            };
            if !self.is_js_require_expr(val) {
                return false;
            }
            has_decl = true;
        }
        has_decl
    }

    fn is_js_require_stmt(&self, node: Node<'_>) -> bool {
        let mut cursor = node.walk();
        let mut expr = None;
        for ch in node.named_children(&mut cursor) {
            if is_comment_kind(ch.kind()) {
                continue;
            }
            if expr.is_some() {
                return false;
            }
            expr = Some(ch);
        }
        expr.is_some_and(|e| self.is_js_require_call(e))
    }

    fn is_js_require_call(&self, node: Node<'_>) -> bool {
        if node.kind() != "call_expression" {
            return false;
        }
        let Some(func) = node.child_by_field_name("function") else {
            return false;
        };
        if func.kind() != "identifier" || self.text(func) != "require" {
            return false;
        }
        let Some(args) = node.child_by_field_name("arguments") else {
            return false;
        };
        let mut cursor = args.walk();
        args.named_children(&mut cursor)
            .filter(|c| !is_comment_kind(c.kind()))
            .count()
            == 1
    }

    fn is_js_require_expr(&self, mut node: Node<'_>) -> bool {
        for _ in 0..8 {
            match node.kind() {
                "call_expression" => return self.is_js_require_call(node),
                "member_expression" => {
                    let Some(obj) = node.child_by_field_name("object") else {
                        return false;
                    };
                    node = obj;
                }
                "as_expression"
                | "satisfies_expression"
                | "non_null_expression"
                | "parenthesized_expression" => {
                    let mut cursor = node.walk();
                    let Some(inner) = node
                        .named_children(&mut cursor)
                        .find(|c| !is_comment_kind(c.kind()))
                    else {
                        return false;
                    };
                    node = inner;
                }
                _ => return false,
            }
        }
        false
    }

    fn record_python_elidable_docstring<'t>(
        &mut self,
        container: Node<'t>,
        cursor: &mut tree_sitter::TreeCursor<'t>,
    ) {
        let mut first_stmt: Option<Node<'_>> = None;
        let mut non_comment_count = 0usize;
        for ch in container.named_children(cursor) {
            if ch.kind() == "comment" {
                continue;
            }
            if first_stmt.is_none() {
                first_stmt = Some(ch);
            }
            non_comment_count += 1;
            if non_comment_count >= 2 {
                break;
            }
        }
        if non_comment_count < 2 {
            return;
        }
        let Some(stmt) = first_stmt else {
            return;
        };
        if python_plain_docstring_node(stmt, self.src).is_some() && self.is_whole_line_node(stmt) {
            self.elide_comments
                .push((stmt.start_position().row as u32, end_row(stmt) as u32));
        }
    }

    fn push_span(&mut self, start: usize, end: usize, kind: SpanKind) {
        let start = u32::try_from(start).unwrap_or(u32::MAX);
        let end = u32::try_from(end).unwrap_or(u32::MAX);
        if start >= end {
            return;
        }
        if let Some(last) = self.spans.last()
            && start < last.end
        {
            return;
        }
        self.spans.push(ByteSpan { start, end, kind });
    }

    /// Extend a definition upward over adjacent doc comments / attributes.
    fn doc_start(&self, outer: Node<'_>) -> usize {
        let mut row = outer.start_position().row;
        let col = outer.start_position().column;
        let mut cur = outer;
        while let Some(prev) = cur.prev_named_sibling() {
            let is_doc = matches!(
                prev.kind(),
                "comment"
                    | "line_comment"
                    | "block_comment"
                    | "multiline_comment"
                    | "attribute_item"
                    | "decorator"
                    | "attribute_list"
                    | "annotation"
                    | "marker_annotation"
            );
            if !is_doc || end_row(prev) + 1 < row || prev.start_position().column > col {
                break;
            }
            // A trailing comment on a line that also holds code is not a doc comment.
            let line_start = self.lines[prev.start_position().row] as usize;
            if self.src[line_start..prev.start_byte()]
                .iter()
                .any(|b| !b.is_ascii_whitespace())
            {
                break;
            }
            row = prev.start_position().row;
            cur = prev;
        }
        row
    }

    /// Interior rows of a body that a skeleton may elide.
    fn collapse_range(&self, node: Node<'_>, body: Node<'_>) -> Option<(u32, u32)> {
        let header_row = node.start_position().row.max(self.label_row(node));
        let bs = body.start_position().row;
        let first = self.src.get(body.start_byte()).copied().unwrap_or(b' ');
        let opens = matches!(first, b'{' | b'(' | b'[');
        let mut cs = if bs <= header_row || opens {
            bs + 1
        } else {
            bs
        };
        // Keep Python docstrings' first line(s) visible.
        if self.lang == LangId::Python
            && let Some(first_stmt) = body.named_child(0)
            && first_stmt.kind() == "expression_statement"
            && first_stmt
                .named_child(0)
                .is_some_and(|s| s.kind() == "string")
        {
            let ds = first_stmt.start_position().row;
            let de = end_row(first_stmt);
            cs = cs.max(if de - ds <= 2 { de + 1 } else { ds + 1 });
        }
        let nend = end_row(node).max(end_row(body));
        let mut ce = nend;
        if self.is_closing_line(nend) {
            ce = nend.saturating_sub(1);
        }
        if ce >= cs + 2 {
            Some((cs as u32, ce as u32))
        } else {
            None
        }
    }

    fn label_row(&self, node: Node<'_>) -> usize {
        node.start_position().row
    }

    fn line_text(&self, row: usize) -> &[u8] {
        let s = self.lines[row] as usize;
        let e = self
            .lines
            .get(row + 1)
            .map(|&e| e as usize)
            .unwrap_or(self.src.len());
        &self.src[s..e]
    }

    fn is_closing_line(&self, row: usize) -> bool {
        if row >= self.lines.len() {
            return false;
        }
        let t = trim_ascii(self.line_text(row));
        if t.is_empty() {
            return false;
        }
        let rest: &[u8] = {
            let mut i = 0;
            while i < t.len() && matches!(t[i], b'}' | b')' | b']') {
                i += 1;
            }
            &t[i..]
        };
        if rest.len() < t.len()
            && rest
                .iter()
                .all(|b| matches!(b, b';' | b',' | b')' | b']' | b'}' | b' '))
        {
            return true;
        }
        matches!(
            t,
            b"end" | b"end;" | b"end)" | b"end," | b"@end" | b"fi" | b"done" | b"esac"
        )
    }
}

fn js_function_body<'t>(value: Node<'t>) -> Option<Node<'t>> {
    match value.kind() {
        "arrow_function" | "function_expression" | "function" | "generator_function" => {
            value.child_by_field_name("body")
        }
        // `export const Button = forwardRef((props, ref) => {...})`
        "call_expression" => {
            let args = value.child_by_field_name("arguments")?;
            let mut c = args.walk();
            let f = args
                .named_children(&mut c)
                .filter(|a| {
                    matches!(
                        a.kind(),
                        "arrow_function" | "function_expression" | "function"
                    )
                })
                .last()?;
            f.child_by_field_name("body")
        }
        _ => None,
    }
}

fn has_function_declarator(mut d: Node<'_>) -> bool {
    for _ in 0..16 {
        if d.kind() == "function_declarator" {
            return true;
        }
        match d.child_by_field_name("declarator") {
            Some(n) => d = n,
            None => return false,
        }
    }
    false
}

/// `Foo::bar` → name `bar`, scope `Foo`.
fn split_cpp_scope(d: &mut Def<'_>) {
    if let Some((scope, name)) = d.name.rsplit_once("::")
        && !name.is_empty()
        && !scope.is_empty()
    {
        let scope: Vec<&str> = scope.split("::").map(strip_generics).collect();
        d.scope = Some(scope.join("::"));
        d.name = name.to_string();
    }
}

pub fn end_row(n: Node<'_>) -> usize {
    let e = n.end_position();
    if e.column == 0 && e.row > n.start_position().row {
        e.row - 1
    } else {
        e.row
    }
}

fn strip_generics(s: &str) -> &str {
    let s = s.trim();
    match s.find('<') {
        Some(i) if i > 0 => s[..i].trim(),
        _ => s,
    }
}

fn trim_ascii(b: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = b.len();
    while s < e && b[s].is_ascii_whitespace() {
        s += 1;
    }
    while e > s && b[e - 1].is_ascii_whitespace() {
        e -= 1;
    }
    &b[s..e]
}

/// Drop a trailing line comment (outside string literals).
fn strip_line_comment<'s>(line: &'s str, prefix: &str) -> &'s str {
    let b = line.as_bytes();
    let p = prefix.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) => {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == b'"' || c == b'`' {
                    quote = Some(c);
                } else if b[i..].starts_with(p) && (i == 0 || b[i - 1].is_ascii_whitespace()) {
                    return &line[..i];
                }
            }
        }
        i += 1;
    }
    line
}

/// Collapse runs of whitespace into single spaces.
pub fn squash(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    let mut ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            ws = true;
        } else {
            if ws && !out.is_empty() {
                out.push(' ');
            }
            ws = false;
            out.push(c);
        }
    }
    out
}

pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn make_label(raw: &[u8], comment: &str) -> String {
    let s = String::from_utf8_lossy(raw);
    let mut joined = String::with_capacity(s.len());
    for line in s.lines() {
        joined.push_str(strip_line_comment(line, comment));
        joined.push('\n');
    }
    let mut l = squash(&joined);
    loop {
        let t = l.trim_end();
        let t2 = t
            .strip_suffix('{')
            .or_else(|| t.strip_suffix(':'))
            .or_else(|| t.strip_suffix(" do"))
            .or_else(|| t.strip_suffix(" ="));
        match t2 {
            Some(x) => l = x.trim_end().to_string(),
            None => {
                l = t.to_string();
                break;
            }
        }
    }
    let l = l
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(",)", ")")
        .replace("[ ", "[")
        .replace(" ]", "]");
    clip(&l, MAX_LABEL)
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let end = s.char_indices().nth(keep).map_or(s.len(), |(idx, _)| idx);
    format!("{}…", s[..end].trim_end())
}

fn first_sentence(text: &str) -> Option<String> {
    let squashed = squash(text);
    if squashed.is_empty() {
        return None;
    }
    let bytes = squashed.as_bytes();
    let mut end = squashed.len();
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b'.' | b'!' | b'?') {
            let next = bytes.get(i + 1).copied();
            if next.is_none() || next.is_some_and(|c| c.is_ascii_whitespace()) {
                end = i + 1;
                break;
            }
        }
    }
    Some(clip_chars(&squashed[..end], MAX_DOC))
}

fn extract_block_doc_sentence(inner: &str) -> Option<String> {
    let mut para = Vec::new();
    for line in inner.lines() {
        let cleaned = line.trim().trim_start_matches('*').trim();
        if cleaned.is_empty() {
            if !para.is_empty() {
                break;
            }
        } else {
            para.push(cleaned);
        }
    }
    first_sentence(&para.join(" "))
}

fn normalize_attr_body(raw: &str) -> Option<String> {
    let s = squash(raw)
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(",)", ")")
        .replace("[ ", "[")
        .replace(" ]", "]");
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(clip_chars(s, MAX_ATTR))
    }
}

fn normalize_rust_attr(raw: &str) -> Option<String> {
    let t = raw.trim();
    let inner = t
        .strip_prefix("#![")
        .or_else(|| t.strip_prefix("#["))
        .and_then(|s| s.strip_suffix(']'))?;
    normalize_attr_body(inner)
}

fn normalize_decorator_attr(raw: &str) -> Option<String> {
    let t = raw.trim();
    let inner = t.strip_prefix('@').unwrap_or(t);
    normalize_attr_body(inner)
}

fn is_rust_test_attr(attr: &str) -> bool {
    if let Some(inner) = attr.strip_prefix("cfg(").and_then(|s| s.strip_suffix(')')) {
        return cfg_has_test(inner);
    }
    let path = attr.split('(').next().unwrap_or(attr).trim();
    matches!(
        path,
        "test"
            | "bench"
            | "rstest"
            | "tokio::test"
            | "async_std::test"
            | "wasm_bindgen_test"
            | "test_case"
    ) || path.ends_with("::test")
        || path.ends_with("::rstest")
        || path.ends_with("::bench")
}

fn cfg_has_test(inner: &str) -> bool {
    let t = inner.trim();
    if t == "test" {
        return true;
    }
    let Some(args) = t.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, b) in args.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if cfg_has_test(&args[start..i]) {
                    return true;
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    cfg_has_test(&args[start..])
}

fn is_go_test_name(name: &str) -> bool {
    for prefix in ["Test", "Benchmark", "Fuzz", "Example"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest.chars().next().is_none_or(|c| !c.is_lowercase());
        }
    }
    false
}

fn is_js_exported(mut n: Node<'_>) -> bool {
    while let Some(p) = n.parent() {
        match p.kind() {
            "export_statement" => return true,
            "lexical_declaration" | "variable_declaration" | "ambient_declaration" => n = p,
            _ => return false,
        }
    }
    false
}

fn has_child_kind(n: Node<'_>, kinds: &[&str]) -> bool {
    let mut c = n.walk();
    n.named_children(&mut c)
        .any(|ch| kinds.contains(&ch.kind()))
}

fn first_child_byte_skipping(n: Node<'_>, skip: &[&str]) -> Option<usize> {
    let mut c = n.walk();
    n.children(&mut c)
        .find(|ch| !skip.contains(&ch.kind()))
        .map(|ch| ch.start_byte())
}

fn parse_python_plain_string(raw: &str) -> Option<&str> {
    let q_idx = raw.find(['"', '\''])?;
    let prefix = &raw[..q_idx];
    if prefix
        .bytes()
        .any(|b| matches!(b.to_ascii_lowercase(), b'f' | b'b' | b't'))
    {
        return None;
    }
    let rest = &raw[q_idx..];
    for delim in ["\"\"\"", "'''", "\"", "'"] {
        if let Some(inner) = rest.strip_prefix(delim).and_then(|s| s.strip_suffix(delim)) {
            return Some(inner);
        }
    }
    None
}

fn python_plain_docstring_node<'t>(stmt: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    if stmt.kind() != "expression_statement" || stmt.named_child_count() != 1 {
        return None;
    }
    let s = stmt.named_child(0)?;
    if s.kind() != "string" {
        return None;
    }
    let raw = std::str::from_utf8(&src[s.start_byte()..s.end_byte()]).ok()?;
    parse_python_plain_string(raw)?;
    Some(s)
}

fn extract_python_docstring_sentence(raw: &str) -> Option<String> {
    let inner = parse_python_plain_string(raw)?;
    let mut para = Vec::new();
    for line in inner.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !para.is_empty() {
                break;
            }
        } else {
            para.push(t);
        }
    }
    first_sentence(&para.join(" "))
}

fn is_python_docstring_container(node: Node<'_>) -> bool {
    match node.kind() {
        "module" => true,
        "block" => node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "class_definition" | "function_definition")),
        _ => false,
    }
}

fn is_comment_kind(k: &str) -> bool {
    matches!(
        k,
        "comment"
            | "line_comment"
            | "block_comment"
            | "multiline_comment"
            | "html_comment"
            | "hash_bang_line"
            | "shebang"
    )
}

fn is_span_string_kind(lang: LangId, k: &str) -> bool {
    match lang {
        LangId::Rust => matches!(k, "string_literal" | "raw_string_literal"),
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
            matches!(k, "string" | "template_string")
        }
        LangId::Python => k == "string",
        LangId::Go => matches!(k, "interpreted_string_literal" | "raw_string_literal"),
        _ => matches!(
            k,
            "string"
                | "string_literal"
                | "raw_string_literal"
                | "interpreted_string_literal"
                | "template_string"
                | "verbatim_string_literal"
                | "interpolated_string_expression"
                | "multiline_string_literal"
                | "line_string_literal"
                | "heredoc_body"
                | "encapsed_string"
                | "nowdoc_body"
        ),
    }
}

fn is_string_hole_kind(k: &str) -> bool {
    k.contains("substitution") || k.contains("interpolat") || k == "expansion"
}

fn is_directive_comment(lang: LangId, raw: &str) -> bool {
    let t = raw.trim();
    if t.starts_with("#!") {
        return true;
    }
    match lang {
        LangId::Rust => {
            t.contains("SAFETY:")
                || t.contains("clippy::")
                || t.contains("allow(")
                || t.contains("cfg(")
                || t.contains("rustfmt::")
        }
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
            is_ts_triple_slash_directive(t)
                || t.contains("@ts-expect-error")
                || t.contains("@ts-ignore")
                || t.contains("@ts-nocheck")
                || t.contains("@ts-check")
                || t.contains("eslint-disable")
                || t.contains("eslint-enable")
                || t.contains("@jsx")
                || t.contains("biome-ignore")
                || t.contains("prettier-ignore")
        }
        LangId::Python => has_python_directive(t),
        LangId::Go => {
            t.starts_with("//go:")
                || t.starts_with("// +build")
                || t.starts_with("//+build")
                || t.starts_with("//export ")
                || t == "//export"
                || t.starts_with("//line ")
                || t.starts_with("//nolint")
                || t.starts_with("// nolint")
        }
        _ => {
            t.contains("SAFETY:")
                || contains_ascii_ci(t, b"nolint")
                || t.contains("clang-format")
                || t.contains("rubocop:")
                || t.contains("shellcheck ")
                || t.contains("pragma:")
        }
    }
}

fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn is_ts_triple_slash_directive(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("///")
        .is_some_and(|rest| rest.trim_start().starts_with('<'))
}

fn line_doc_comment(lang: LangId, raw: &str) -> Option<(DocLineKind, bool)> {
    let t = raw.trim_start();
    if lang == LangId::Rust
        && let Some(rest) = t.strip_prefix("//!")
    {
        return Some((DocLineKind::InnerSlash, !rest.trim().is_empty()));
    }
    if !matches!(lang, LangId::TypeScript | LangId::Tsx | LangId::JavaScript)
        && let Some(rest) = t.strip_prefix("///")
        && !rest.starts_with('/')
    {
        return Some((DocLineKind::OuterSlash, !rest.trim().is_empty()));
    }
    None
}

fn plain_line_comment(raw: &str) -> Option<(PlainCommentKind, bool)> {
    let t = raw.trim_start();
    if let Some(rest) = t.strip_prefix("//")
        && !rest.starts_with('/')
    {
        return Some((
            PlainCommentKind::Slash,
            rest.chars().any(char::is_alphanumeric),
        ));
    }
    if let Some(rest) = t.strip_prefix('#')
        && !rest.starts_with('!')
        && !rest.starts_with("##")
    {
        return Some((
            PlainCommentKind::Hash,
            rest.chars().any(char::is_alphanumeric),
        ));
    }
    None
}

fn is_block_doc_comment(lang: LangId, raw: &str) -> bool {
    let t = raw.trim_start();
    if let Some(rest) = t.strip_prefix("/**")
        && !rest.starts_with('*')
        && !rest.starts_with('/')
    {
        return true;
    }
    if lang == LangId::Rust
        && let Some(rest) = t.strip_prefix("/*!")
        && !rest.starts_with("*/")
    {
        return true;
    }
    false
}

fn block_doc_elide_start(sr: u32, er: u32, raw: &str) -> Option<u32> {
    if er <= sr {
        return None;
    }
    let mut summary_offset = 0u32;
    for (idx, line) in raw.lines().enumerate() {
        let mut s = line.trim();
        if idx == 0 {
            if let Some(rest) = s.strip_prefix("/**") {
                s = rest.trim_start();
            } else if let Some(rest) = s.strip_prefix("/*!") {
                s = rest.trim_start();
            }
        }
        if let Some(rest) = s.strip_suffix("*/") {
            s = rest.trim_end();
        }
        s = s.trim_start_matches('*').trim();
        if !s.is_empty() {
            summary_offset = idx as u32;
            break;
        }
    }
    let tail_start = sr.saturating_add(summary_offset).saturating_add(1);
    (tail_start <= er).then_some(tail_start)
}

fn has_python_directive(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("type: ignore")
        || lower.contains("type:ignore")
        || has_directive_token(&lower, "noqa")
        || has_directive_token(&lower, "pragma:")
        || has_directive_token(&lower, "pylint:")
        || has_directive_token(&lower, "pyright:")
        || has_directive_token(&lower, "mypy:")
        || has_directive_token(&lower, "fmt:")
        || has_directive_token(&lower, "isort:")
}

fn has_directive_token(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let abs = offset + pos;
        let before_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after = abs + needle.len();
        let after_ok =
            needle.ends_with(':') || after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        offset = abs + 1;
    }
    false
}

fn merge_line_ranges(ranges: &mut Vec<(u32, u32)>) {
    if ranges.is_empty() {
        return;
    }
    ranges.sort_unstable();
    let mut out = 0;
    for i in 1..ranges.len() {
        let (a, b) = ranges[i];
        if a <= ranges[out].1.saturating_add(1) {
            ranges[out].1 = ranges[out].1.max(b);
        } else {
            out += 1;
            ranges[out] = (a, b);
        }
    }
    ranges.truncate(out + 1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luau_attributes_are_blanked_only_in_code() {
        let src = "@native\n\
local f = @checked function() end\n\
-- @native\n\
local s = \"@native\" .. '@x' .. [[@native]] .. `@{a}@native`\n\
--[==[\n@native\n]==]\n\
local t = [=[\n@native\n]=]\n\
@[deprecated] @native -- note\n";
        let out = String::from_utf8(sanitize_luau_attributes(src.as_bytes()).unwrap()).unwrap();
        let want = src
            .replacen("@native\nlocal f", "--ative\nlocal f", 1)
            .replace("@checked", &" ".repeat(8))
            .replace("@[deprecated] @native", "--deprecated] @native");
        assert_eq!(out, want);
        assert!(sanitize_luau_attributes(b"local s = 'a@b' -- @c\n").is_none());
    }

    #[test]
    fn lua_files_that_only_parse_as_luau_are_luau() {
        // A cast and parameter types on their own lines escape `.lua` sniffing.
        let src = b"local Dash = require(script.Dash) :: any\n\nlocal function add(\n\tx: number,\n\ty: number\n): number\n\treturn x + y\nend\n\nreturn add\n";
        let path = std::path::Path::new("init.lua");
        assert_eq!(crate::lang::detect(path, src), Some(LangId::Lua));
        assert!(
            !parse_tree(LangId::Lua, src)
                .unwrap()
                .root_node()
                .has_error()
        );
        let o = parse_outline(LangId::Lua, src, &crate::source::line_starts(src)).unwrap();
        assert!(o.luau);
        let add = &o.symbols[o.find("add")[0]];
        assert_eq!((add.start, add.end), (2, 7));
        // Valid Lua is not re-parsed: Luau has no `goto`, Lua does.
        let src = b"for i = 1, 3 do\n  if i == 2 then goto continue end\n  ::continue::\nend\nlocal function f() return 1 end\n";
        let tree = parse_tree(LangId::Lua, src).unwrap();
        assert!(!tree.root_node().has_error());
    }

    #[test]
    fn bounded_parse_aborts_on_cancel_and_deadline_and_recovers() {
        use std::time::Duration;

        let src = b"pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { 2 }\n";
        let ls = crate::source::line_starts(src);
        let cancelled = Limits::unlimited();
        cancelled.cancel();
        assert!(parse_tree_bounded(LangId::Rust, src, Some(&cancelled)).is_none());
        assert_eq!(cancelled.stopped(), Some(crate::walk::Stop::Cancelled));
        assert!(parse_outline_bounded(LangId::Rust, src, &ls, Some(&cancelled)).is_none());

        let mut big = String::new();
        for i in 0..15_000 {
            big.push_str(&format!("pub fn f_{i}(x: u32) -> u32 {{ x + {i} }}\n"));
        }
        let big_bytes = big.as_bytes();
        let big_lines = crate::source::line_starts(big_bytes);
        let deadline = Limits::new(0, Some(Duration::from_micros(200)));
        assert!(
            parse_outline_bounded(LangId::Rust, big_bytes, &big_lines, Some(&deadline)).is_none()
        );
        assert_eq!(deadline.stopped(), Some(crate::walk::Stop::Deadline));

        let fresh = Limits::unlimited();
        let ok = parse_outline_bounded(LangId::Rust, src, &ls, Some(&fresh)).unwrap();
        assert_eq!(ok.find("alpha").len(), 1);
        assert_eq!(ok.find("beta").len(), 1);
        assert_eq!(fresh.stopped(), None);

        let broken = b"fn broken( { let x = 1; }\npub fn still_found() -> u32 { 42 }\n";
        let broken_lines = crate::source::line_starts(broken);
        let ok_err = parse_outline_bounded(LangId::Rust, broken, &broken_lines, Some(&fresh))
            .expect("syntax error should still produce an outline");
        assert_eq!(ok_err.find("still_found").len(), 1);
        assert_eq!(fresh.stopped(), None);
    }

    #[test]
    fn unterminated_eof_parses_cleanly_with_clamped_bytes() {
        let assert_tree_clamped = |lang: LangId, src: &[u8]| {
            let tree = parse_tree(lang, src).expect("tree");
            assert!(
                !tree.root_node().has_error(),
                "{}: unexpected parse error for {:?}: {}",
                lang.name(),
                std::str::from_utf8(src),
                tree.root_node().to_sexp()
            );
            let mut cursor = tree.walk();
            let mut visited = 0usize;
            loop {
                let n = cursor.node();
                visited += 1;
                assert!(
                    n.start_byte() <= n.end_byte() && n.end_byte() <= src.len(),
                    "{}: node {:?} range {}..{} exceeds len {}",
                    lang.name(),
                    n.kind(),
                    n.start_byte(),
                    n.end_byte(),
                    src.len()
                );
                if cursor.goto_first_child() {
                    continue;
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        assert!(visited > 0);
                        return;
                    }
                }
            }
        };

        let cases: &[(LangId, &[u8], &str)] = &[
            (LangId::Bash, b"deploy() { echo ok; }", "deploy"),
            (LangId::Python, b"def compute(x): return x + 1", "compute"),
            (LangId::Python, b"def multi(x):\n    return x + 1", "multi"),
            (
                LangId::Lua,
                b"local function calc(a, b) return a + b end -- eof",
                "calc",
            ),
            (
                LangId::Cpp,
                b"int add(int a, int b) { return a + b; } // eof",
                "add",
            ),
            (
                LangId::Cpp,
                b"#define MAX_ITEMS(a, b) ((a) > (b) ? (a) : (b))",
                "MAX_ITEMS",
            ),
        ];

        for &(lang, src, sym_name) in cases {
            assert!(!src.ends_with(b"\n"));
            assert_tree_clamped(lang, src);
            let lines = crate::source::line_starts(src);
            let o = parse_outline(lang, src, &lines).expect("outline");
            assert!(
                !o.find(sym_name).is_empty(),
                "{}: missing symbol {sym_name:?} in {:?}",
                lang.name(),
                o.symbols.iter().map(|s| &s.name).collect::<Vec<_>>()
            );
            for sp in &o.spans {
                assert!(
                    sp.start <= sp.end && (sp.end as usize) <= src.len(),
                    "{}: span {:?} out of bounds for len {}",
                    lang.name(),
                    sp,
                    src.len()
                );
            }
        }
    }

    #[test]
    fn js_ts_require_and_import_require_clause_are_import_spans() {
        let ts = "\
import fs = require(\"fs\");
const express = require(\"express\");
const { join, resolve } = require(\"path\");
let fsp = require(\"fs\").promises;
var util = require(\"util\");
require(\"dotenv/config\");
const notImport = obj.require(\"nope\");
const assertLike = require(ok, \"msg\");
const wrapped = init(require(\"inner\"));
";
        let ls = crate::source::line_starts(ts.as_bytes());
        let o = parse_outline(LangId::TypeScript, ts.as_bytes(), &ls).unwrap();
        let at = |needle: &str| ts.find(needle).unwrap() as u32;

        assert_eq!(o.span_kind_at(at("\"fs\"")), Some(SpanKind::Import));
        assert_eq!(o.span_kind_at(at("import fs")), Some(SpanKind::Import));
        assert_eq!(o.span_kind_at(at("express")), Some(SpanKind::Import));
        assert_eq!(o.span_kind_at(at("\"express\"")), Some(SpanKind::Import));
        assert_eq!(o.span_kind_at(at("join")), Some(SpanKind::Import));
        assert_eq!(o.span_kind_at(at("promises")), Some(SpanKind::Import));
        assert_eq!(o.span_kind_at(at("\"util\"")), Some(SpanKind::Import));
        assert_eq!(
            o.span_kind_at(at("\"dotenv/config\"")),
            Some(SpanKind::Import)
        );
        assert_eq!(o.span_kind_at(at("notImport")), None);
        assert_eq!(o.span_kind_at(at("\"nope\"")), Some(SpanKind::String));
        assert_eq!(o.span_kind_at(at("assertLike")), None);
        assert_eq!(o.span_kind_at(at("\"msg\"")), Some(SpanKind::String));
        assert_eq!(o.span_kind_at(at("wrapped")), None);
        assert_eq!(o.span_kind_at(at("\"inner\"")), Some(SpanKind::String));

        let js = "const a = require(\"a\"), b = require(\"b\");\nrequire(\"./init\");\n";
        let jls = crate::source::line_starts(js.as_bytes());
        let jo = parse_outline(LangId::JavaScript, js.as_bytes(), &jls).unwrap();
        assert_eq!(
            jo.span_kind_at(js.find("\"a\"").unwrap() as u32),
            Some(SpanKind::Import)
        );
        assert_eq!(
            jo.span_kind_at(js.find("\"b\"").unwrap() as u32),
            Some(SpanKind::Import)
        );
        assert_eq!(
            jo.span_kind_at(js.find("\"./init\"").unwrap() as u32),
            Some(SpanKind::Import)
        );
    }

    #[test]
    fn extern_c_guard_sanitization_preserves_length_and_newlines() {
        let src = b"#ifndef API_H\n#define API_H\n#ifdef __cplusplus\nextern \"C\" {\n#endif\nint api_init(int flags);\nint api_shutdown(void);\n#if defined(__cplusplus)\n} /* extern \"C\" */\n#endif\n#endif\n";
        let cleaned = sanitize(LangId::C, src).expect("sanitized");
        assert_eq!(cleaned.len(), src.len());
        let src_nls: Vec<usize> = memchr::memchr_iter(b'\n', src).collect();
        let cln_nls: Vec<usize> = memchr::memchr_iter(b'\n', &cleaned).collect();
        assert_eq!(src_nls, cln_nls);
        let ls = crate::source::line_starts(src);
        let o = parse_outline(LangId::C, src, &ls).unwrap();
        assert_eq!(o.find("api_init").len(), 1);
        assert_eq!(o.find("api_shutdown").len(), 1);
        assert!(sanitize(LangId::C, b"int plain(void) { return 0; }\n").is_none());
    }

    #[test]
    fn c_branch_views_preserve_offsets_and_cap_at_four() {
        let src = b"#if MODE == 1\nint run_a(int x) {\n#elif MODE == 2\nint run_b(int x) {\n#elif MODE == 3\nint run_c(int x) {\n#elif MODE == 4\nint run_d(int x) {\n#else\nint run_e(int x) {\n#endif\n    return x;\n}\n";
        let views = build_c_branch_views(src);
        assert_eq!(views.len(), MAX_C_BRANCH_VIEWS);
        let src_nls: Vec<usize> = memchr::memchr_iter(b'\n', src).collect();
        for view in &views {
            assert_eq!(view.len(), src.len());
            let view_nls: Vec<usize> = memchr::memchr_iter(b'\n', view).collect();
            assert_eq!(src_nls, view_nls);
        }
    }

    #[test]
    fn suggest_ignores_non_alphanumeric_symbols_for_identifier_queries() {
        let make_sym = |name: &str, line: u32| Symbol {
            kind: Kind::Function,
            name: name.to_string(),
            scope: None,
            label: format!("fn {name}()"),
            start: line,
            def: line,
            end: line,
            collapse: None,
            parent: None,
            depth: 0,
            visibility: Visibility::Public,
            is_test: false,
            attrs: Vec::new(),
            container_sig: None,
            value_shape: None,
        };
        let o = Outline {
            symbols: vec![
                make_sym("_", 0),
                make_sym("==", 1),
                make_sym("[]", 2),
                make_sym("parseConfiguration", 3),
            ],
            ..Outline::default()
        };
        for q in ["parseCfg", "xml_parser", "ab", "foo", "bar_baz"] {
            let s = o.suggest(q, 5);
            assert!(
                !s.iter().any(|n| matches!(n.as_str(), "_" | "==" | "[]")),
                "query {q:?} falsely matched punctuation symbol: {s:?}"
            );
        }
        assert_eq!(o.suggest("parseCfg", 5), vec!["parseConfiguration"]);
    }

    #[test]
    fn extern_c_guard_inside_block_comment_is_not_blanked_and_merge_upgrades_span() {
        let commented = b"/*\n#ifdef __cplusplus\nextern \"C\" {\n#endif\n*/\nint keep(void);\n";
        assert!(sanitize_extern_c_guards(commented).is_none());

        let mut base = vec![Symbol {
            kind: Kind::Function,
            name: "compute".into(),
            scope: None,
            label: "int compute()".into(),
            start: 1,
            def: 1,
            end: 2,
            collapse: None,
            parent: None,
            depth: 0,
            visibility: Visibility::Unknown,
            is_test: false,
            attrs: Vec::new(),
            container_sig: None,
            value_shape: None,
        }];
        let extra = vec![Symbol {
            end: 8,
            collapse: Some((3, 7)),
            ..base[0].clone()
        }];
        merge_symbols(&mut base, extra);
        assert_eq!(base.len(), 1);
        assert_eq!(base[0].end, 8);
        assert_eq!(base[0].collapse, Some((3, 7)));

        let lua = b"function Account:deposit(v)\n  return v\nend\n";
        let ls = crate::source::line_starts(lua);
        let lo = parse_outline(LangId::Lua, lua, &ls).unwrap();
        assert_eq!(lo.find("Account:deposit").len(), 1);
    }
}
