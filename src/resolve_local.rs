//! Single-file, on-the-fly local receiver type and `super` base-class resolution.
//!
//! Built from an already-parsed `tree_sitter::Tree` only when a traced symbol
//! has competing same-named candidates, and dropped immediately once the file
//! finishes. Holds no cross-file or persistent state.

use std::collections::HashMap;

use tree_sitter::{Node, Tree};

use crate::lang::LangId;

const MAX_INFER_DEPTH: u8 = 12;
const MAX_TYPE_DEPTH: u8 = 16;
const MAX_DEREF_STEPS: u8 = 6;

/// Outcome of resolving the receiver of a member/method access in a single file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedReceiver {
    /// Concrete receiver owner type (e.g. `Store`, `Context`, `AuthService`).
    Owner(String),
    /// `super` / `base` / `parent` receiver with the enclosing type's declared base types.
    Super(Vec<String>),
    /// An AST member-access node existed, but its receiver type could not be determined.
    UnresolvedMember,
    /// No AST member-access node existed (e.g. inside an unparsed Rust macro `token_tree`).
    NoMemberAst,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ty {
    Named { name: String, args: Vec<Ty> },
    Tuple(Vec<Ty>),
    Union(Vec<Ty>),
    Unknown,
}

enum Lookup {
    Typed(Ty),
    Shadowed,
    NotFound,
}

impl Lookup {
    fn from_ty(ty: Ty) -> Self {
        if ty.is_unknown() {
            Lookup::Shadowed
        } else {
            Lookup::Typed(ty)
        }
    }
}

impl Ty {
    fn named(name: impl Into<String>) -> Self {
        let name = name.into();
        if name.is_empty() {
            Ty::Unknown
        } else {
            Ty::Named {
                name,
                args: Vec::new(),
            }
        }
    }

    fn generic(name: impl Into<String>, args: Vec<Ty>) -> Self {
        let name = name.into();
        if name.is_empty() {
            Ty::Unknown
        } else {
            Ty::Named { name, args }
        }
    }

    fn is_unknown(&self) -> bool {
        matches!(self, Ty::Unknown)
    }

    fn arg(&self, idx: usize) -> Ty {
        match self {
            Ty::Named { args, .. } => args.get(idx).cloned().unwrap_or(Ty::Unknown),
            Ty::Tuple(elems) => elems.get(idx).cloned().unwrap_or(Ty::Unknown),
            _ => Ty::Unknown,
        }
    }

    fn unwrap_union(&self) -> Ty {
        match self {
            Ty::Union(items) => {
                let mut kept: Vec<Ty> = items
                    .iter()
                    .filter(|t| !is_nullish_ty(t, 0))
                    .cloned()
                    .collect();
                if kept.len() == 1 {
                    kept.pop().unwrap_or(Ty::Unknown)
                } else {
                    Ty::Unknown
                }
            }
            other => other.clone(),
        }
    }

    fn resolve_owner(&self, lang: LangId) -> Option<String> {
        let mut cur = self.unwrap_union();
        for _ in 0..MAX_DEREF_STEPS {
            match &cur {
                Ty::Named { name, args } => {
                    if let Some(ret) = deref_ret(lang, name) {
                        let next = apply_builtin_ret(ret, &cur, args).unwrap_union();
                        if !next.is_unknown() && next != cur {
                            cur = next;
                            continue;
                        }
                    }
                    break;
                }
                Ty::Union(_) => {
                    let next = cur.unwrap_union();
                    if next.is_unknown() || next == cur {
                        break;
                    }
                    cur = next;
                }
                _ => break,
            }
        }
        match cur {
            Ty::Named { name, .. } => {
                let base = last_type_segment(&name);
                if base.is_empty() || is_non_owner_container(base) {
                    None
                } else {
                    Some(base.to_string())
                }
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuiltinRet {
    Same,
    Arg(usize),
    Wrap(&'static str, usize),
    Wrap2(&'static str, &'static str, usize),
    WrapAll(&'static str),
    WrapTuple(&'static str),
    Enumerate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClosureArg {
    Elem,
    ErrVariant,
}

fn is_nullish_ty(ty: &Ty, depth: u8) -> bool {
    if depth >= MAX_TYPE_DEPTH {
        return true;
    }
    match ty {
        Ty::Unknown => true,
        Ty::Named { name, .. } => matches!(
            name.as_str(),
            "None" | "null" | "undefined" | "void" | "never" | "nil"
        ),
        Ty::Union(v) => v.is_empty() || v.iter().all(|t| is_nullish_ty(t, depth + 1)),
        Ty::Tuple(_) => false,
    }
}

fn is_non_owner_container(name: &str) -> bool {
    matches!(
        name,
        "slice" | "array" | "tuple" | "Iter" | "dict_items" | "LockResult"
    )
}

fn last_type_segment(s: &str) -> &str {
    let s = s.trim();
    let s = s.rsplit("::").next().unwrap_or(s);
    let s = s.rsplit('.').next().unwrap_or(s);
    s.trim_start_matches(['&', '*']).trim()
}

fn is_pascal_ident(s: &str) -> bool {
    s.as_bytes().first().is_some_and(|b| b.is_ascii_uppercase())
}

fn is_camel_type_ident(s: &str) -> bool {
    is_pascal_ident(s)
        && s.bytes().any(|b| b.is_ascii_lowercase())
        && !matches!(
            s,
            "Some"
                | "None"
                | "Ok"
                | "Err"
                | "Box"
                | "Rc"
                | "Arc"
                | "Mutex"
                | "RwLock"
                | "RefCell"
                | "Cell"
                | "Vec"
                | "Option"
                | "Result"
        )
}

fn deref_ret(lang: LangId, ty: &str) -> Option<BuiltinRet> {
    match lang {
        LangId::Rust => match ty {
            "Box" | "Rc" | "Arc" | "Ref" | "RefMut" | "MutexGuard" | "RwLockReadGuard"
            | "RwLockWriteGuard" | "LockResult" | "ManuallyDrop" | "Pin" | "Cow" => {
                Some(BuiltinRet::Arg(0))
            }
            "Vec" => Some(BuiltinRet::Wrap("slice", 0)),
            _ => None,
        },
        LangId::Python => match ty {
            "Optional" | "Final" | "ClassVar" | "Annotated" | "type" | "Type" => {
                Some(BuiltinRet::Arg(0))
            }
            _ => None,
        },
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => match ty {
            "Readonly" | "Partial" | "Required" | "NonNullable" | "Awaited" => {
                Some(BuiltinRet::Arg(0))
            }
            _ => None,
        },
        _ => None,
    }
}

fn elem_ret(lang: LangId, ty: &str) -> Option<BuiltinRet> {
    match lang {
        LangId::Rust => match ty {
            "Vec" | "slice" | "VecDeque" | "HashSet" | "BTreeSet" | "Option" | "Result"
            | "IndexSet" | "SmallVec" | "ArrayVec" | "array" | "Iter" | "FxHashSet" | "Range"
            | "RangeInclusive" => Some(BuiltinRet::Arg(0)),
            "HashMap" | "BTreeMap" | "IndexMap" | "FxHashMap" => Some(BuiltinRet::WrapTuple("")),
            _ => None,
        },
        LangId::Go => match ty {
            "slice" | "array" | "chan" => Some(BuiltinRet::Arg(0)),
            "map" => Some(BuiltinRet::Arg(1)),
            _ => None,
        },
        LangId::Python => match ty {
            "list" | "List" | "set" | "Set" | "frozenset" | "FrozenSet" | "Sequence"
            | "MutableSequence" | "Iterable" | "Iterator" | "Collection" | "dict" | "Dict"
            | "Mapping" | "MutableMapping" | "tuple" | "Tuple" | "deque" | "Generator"
            | "AbstractSet" | "slice" => Some(BuiltinRet::Arg(0)),
            "dict_items" => Some(BuiltinRet::WrapTuple("")),
            _ => None,
        },
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => match ty {
            "Array" | "ReadonlyArray" | "Set" | "ReadonlySet" | "Iterable" | "Iterator"
            | "Promise" => Some(BuiltinRet::Arg(0)),
            "Map" | "ReadonlyMap" => Some(BuiltinRet::WrapTuple("")),
            _ => None,
        },
        _ => None,
    }
}

fn builtin_method_ret(lang: LangId, recv: &str, method: &str) -> Option<BuiltinRet> {
    use BuiltinRet::*;
    match lang {
        LangId::Rust => {
            let norm = match recv {
                "FxHashMap" | "BTreeMap" | "IndexMap" | "TreeMap" | "HashMap" => "HashMap",
                "FxHashSet" | "BTreeSet" | "IndexSet" | "TreeSet" | "HashSet" => "HashSet",
                "SmallVec" | "ArrayVec" | "VecDeque" | "Vec" => "Vec",
                other => other,
            };
            Some(match (norm, method) {
                (
                    "Option" | "Result" | "LockResult",
                    "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else" | "unwrap_or_default"
                    | "unwrap_unchecked",
                ) => Arg(0),
                ("Result", "unwrap_err" | "expect_err") => Arg(1),
                (
                    "Option" | "Result",
                    "as_ref" | "as_mut" | "as_deref" | "as_deref_mut" | "take" | "cloned"
                    | "copied" | "or" | "or_else" | "filter" | "replace",
                ) => Same,
                ("Result" | "LockResult", "ok") => Wrap("Option", 0),
                ("Option", "ok_or" | "ok_or_else") => Wrap("Result", 0),
                (
                    "Vec" | "slice" | "array",
                    "first" | "last" | "get" | "get_mut" | "first_mut" | "last_mut" | "pop"
                    | "front" | "back" | "front_mut" | "back_mut" | "pop_front" | "pop_back",
                ) => Wrap("Option", 0),
                ("HashMap", "get" | "get_mut" | "remove") => Wrap("Option", 1),
                ("HashMap", "entry") => WrapAll("Entry"),
                ("Entry", "or_default" | "or_insert" | "or_insert_with" | "or_insert_with_key") => {
                    Arg(1)
                }
                ("Mutex", "lock") => Wrap2("LockResult", "MutexGuard", 0),
                ("RwLock", "read") => Wrap2("LockResult", "RwLockReadGuard", 0),
                ("RwLock", "write") => Wrap2("LockResult", "RwLockWriteGuard", 0),
                ("RefCell", "borrow" | "borrow_mut") => Arg(0),
                ("Cell", "get") => Arg(0),
                (
                    "Vec" | "slice" | "HashSet" | "Option" | "array",
                    "iter" | "iter_mut" | "into_iter" | "drain",
                ) => Wrap("Iter", 0),
                ("HashMap", "values" | "values_mut" | "into_values") => Wrap("Iter", 1),
                ("HashMap", "keys" | "into_keys") => Wrap("Iter", 0),
                ("HashMap", "iter" | "iter_mut" | "into_iter") => WrapTuple("Iter"),
                (
                    "Iter",
                    "peekable" | "rev" | "skip" | "take" | "filter" | "chain" | "cloned" | "copied"
                    | "fuse" | "step_by" | "skip_while" | "take_while" | "inspect" | "into_iter"
                    | "iter",
                ) => Same,
                ("Iter", "enumerate") => Enumerate,
                (
                    "Iter",
                    "next" | "peek" | "last" | "nth" | "find" | "min" | "max" | "min_by" | "max_by"
                    | "min_by_key" | "max_by_key",
                ) => Wrap("Option", 0),
                ("Iter", "collect") => Wrap("Vec", 0),
                (_, "clone" | "to_owned") => Same,
                _ => return None,
            })
        }
        LangId::Python => {
            const MAPS: &[&str] = &[
                "dict",
                "Dict",
                "Mapping",
                "MutableMapping",
                "defaultdict",
                "OrderedDict",
            ];
            const SEQS: &[&str] = &["list", "List", "Sequence", "MutableSequence", "deque"];
            let is_map = MAPS.contains(&recv);
            Some(match method {
                "get" | "pop" | "setdefault" | "__getitem__" if is_map => Arg(1),
                "values" if is_map => Wrap("list", 1),
                "keys" if is_map => Wrap("list", 0),
                "items" if is_map => WrapAll("dict_items"),
                "pop" | "__getitem__" if SEQS.contains(&recv) => Arg(0),
                "copy" => Same,
                _ => return None,
            })
        }
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => Some(match (recv, method) {
            ("Array" | "ReadonlyArray", "at" | "pop" | "shift" | "find") => Arg(0),
            ("Array" | "ReadonlyArray", "filter" | "slice" | "reverse" | "sort" | "concat") => Same,
            ("Map" | "ReadonlyMap", "get") => Arg(1),
            ("Map" | "ReadonlyMap", "values") => Wrap("Array", 1),
            ("Map" | "ReadonlyMap", "keys") => Wrap("Array", 0),
            _ => return None,
        }),
        _ => None,
    }
}

fn rust_closure_param(method: &str, arg_pos: usize, param_idx: usize) -> Option<ClosureArg> {
    Some(match (method, arg_pos, param_idx) {
        (
            "map"
            | "filter"
            | "for_each"
            | "any"
            | "all"
            | "find"
            | "position"
            | "filter_map"
            | "flat_map"
            | "take_while"
            | "skip_while"
            | "inspect"
            | "max_by_key"
            | "min_by_key"
            | "sort_by_key"
            | "sort_unstable_by_key"
            | "sort_by_cached_key"
            | "retain"
            | "find_map"
            | "partition"
            | "and_then"
            | "is_some_and"
            | "is_ok_and"
            | "is_none_or"
            | "map_while"
            | "dedup_by_key"
            | "try_for_each"
            | "rposition",
            0,
            0,
        ) => ClosureArg::Elem,
        (
            "sort_by" | "sort_unstable_by" | "max_by" | "min_by" | "dedup_by" | "is_sorted_by",
            0,
            0 | 1,
        ) => ClosureArg::Elem,
        ("fold" | "try_fold", 1, 1) => ClosureArg::Elem,
        ("map_or" | "map_or_else", 1, 0) => ClosureArg::Elem,
        ("map_err" | "or_else" | "unwrap_or_else" | "inspect_err", 0, 0) => ClosureArg::ErrVariant,
        _ => return None,
    })
}

fn js_closure_param(method: &str, arg_pos: usize, param_idx: usize) -> Option<ClosureArg> {
    match (method, arg_pos, param_idx) {
        ("map" | "filter" | "forEach" | "find" | "some" | "every" | "flatMap" | "then", 0, 0) => {
            Some(ClosureArg::Elem)
        }
        ("sort", 0, 0 | 1) => Some(ClosureArg::Elem),
        _ => None,
    }
}

fn rust_wrapper_ctor(segs: &[&str]) -> Option<&'static str> {
    Some(match segs {
        ["Some"] => "Option",
        ["Ok"] => "Result",
        ["Box", "new" | "pin"] => "Box",
        ["Rc", "new"] => "Rc",
        ["Arc", "new"] => "Arc",
        ["RefCell", "new"] => "RefCell",
        ["Cell", "new"] => "Cell",
        ["Mutex", "new"] => "Mutex",
        ["RwLock", "new"] => "RwLock",
        _ => return None,
    })
}

fn rust_identity_call(segs: &[&str]) -> bool {
    matches!(
        segs,
        [.., "mem", "replace" | "take"] | ["Arc" | "Rc" | "Clone", "clone"]
    )
}

fn apply_builtin_ret(ret: BuiltinRet, recv: &Ty, args: &[Ty]) -> Ty {
    match ret {
        BuiltinRet::Same => recv.clone(),
        BuiltinRet::Arg(i) => args.get(i).cloned().unwrap_or(Ty::Unknown),
        BuiltinRet::Wrap(w, i) => Ty::generic(w, vec![args.get(i).cloned().unwrap_or(Ty::Unknown)]),
        BuiltinRet::Wrap2(outer, inner, i) => Ty::generic(
            outer,
            vec![Ty::generic(
                inner,
                vec![args.get(i).cloned().unwrap_or(Ty::Unknown)],
            )],
        ),
        BuiltinRet::WrapAll(w) => Ty::generic(w, args.to_vec()),
        BuiltinRet::WrapTuple(w) => {
            let tup = Ty::Tuple(args.to_vec());
            if w.is_empty() {
                tup
            } else {
                Ty::generic(w, vec![tup])
            }
        }
        BuiltinRet::Enumerate => Ty::generic(
            "Iter",
            vec![Ty::Tuple(vec![
                Ty::named("usize"),
                args.first().cloned().unwrap_or(Ty::Unknown),
            ])],
        ),
    }
}

fn apply_method_builtin(lang: LangId, recv: &Ty, method: &str) -> Ty {
    let mut cur = recv.unwrap_union();
    for _ in 0..MAX_DEREF_STEPS {
        let Ty::Named { name, args } = &cur else {
            return Ty::Unknown;
        };
        if let Some(ret) = builtin_method_ret(lang, name, method) {
            return apply_builtin_ret(ret, &cur, args);
        }
        if let Some(d) = deref_ret(lang, name) {
            let next = apply_builtin_ret(d, &cur, args).unwrap_union();
            if !next.is_unknown() && next != cur {
                cur = next;
                continue;
            }
        }
        break;
    }
    Ty::Unknown
}

fn apply_elem(lang: LangId, ty: &Ty) -> Ty {
    let mut cur = ty.unwrap_union();
    for _ in 0..MAX_DEREF_STEPS {
        let Ty::Named { name, args } = &cur else {
            return Ty::Unknown;
        };
        if let Some(ret) = elem_ret(lang, name) {
            return apply_builtin_ret(ret, &cur, args);
        }
        if let Some(d) = deref_ret(lang, name) {
            let next = apply_builtin_ret(d, &cur, args).unwrap_union();
            if !next.is_unknown() && next != cur {
                cur = next;
                continue;
            }
        }
        break;
    }
    Ty::Unknown
}

/// Single-file, on-the-fly receiver type and `super` base-class resolver.
pub struct LocalResolver<'a> {
    lang: LangId,
    tree: &'a Tree,
    src: &'a [u8],
    fields: HashMap<String, HashMap<String, Ty>>,
    fn_returns: HashMap<(Option<String>, String), Ty>,
    indexed: bool,
}

impl<'a> LocalResolver<'a> {
    /// Construct a resolver bound to an already-parsed syntax tree for one file.
    pub fn new(lang: LangId, tree: &'a Tree, src: &'a [u8]) -> Self {
        Self {
            lang,
            tree,
            src,
            fields: HashMap::new(),
            fn_returns: HashMap::new(),
            indexed: false,
        }
    }

    /// Resolve the receiver owner type or `super` base classes for the member
    /// access identifier at `[start..end]`.
    pub fn resolve_receiver(&mut self, start: usize, end: usize) -> ResolvedReceiver {
        let Some(node) = self.tree.root_node().descendant_for_byte_range(start, end) else {
            return ResolvedReceiver::NoMemberAst;
        };
        let Some(recv) = self.receiver_expr_for_member(node, start, end) else {
            return ResolvedReceiver::NoMemberAst;
        };
        if self.is_super_expr(recv) {
            let bases = self.super_bases(start);
            return if bases.is_empty() {
                ResolvedReceiver::UnresolvedMember
            } else {
                ResolvedReceiver::Super(bases)
            };
        }
        if !self.supports_type_inference() {
            return ResolvedReceiver::UnresolvedMember;
        }
        self.ensure_indexed();
        let ty = self.expr_type(recv, 0);
        match ty.resolve_owner(self.lang) {
            Some(ow) => ResolvedReceiver::Owner(ow),
            None => ResolvedReceiver::UnresolvedMember,
        }
    }

    /// Resolve a local identifier's inferred owner type at byte offset `pos`.
    pub fn resolve_ident_owner(&mut self, name: &str, pos: usize) -> Option<String> {
        if !self.supports_type_inference() || name.is_empty() {
            return None;
        }
        let anchor = self.tree.root_node().descendant_for_byte_range(pos, pos)?;
        if (name == "super" && self.lang != LangId::Ruby)
            || (self.lang == LangId::CSharp && name == "base")
            || (self.lang == LangId::Php && name == "parent")
        {
            return self.super_bases(pos).into_iter().next();
        }
        if matches!(name, "self" | "this" | "Self" | "cls") {
            return self.enclosing_type_name(anchor);
        }
        self.ensure_indexed();
        let ty = self.lookup_local(name, anchor, 0);
        ty.resolve_owner(self.lang)
    }

    /// Base class / supertype names of the type enclosing byte offset `pos`.
    pub fn super_bases(&self, pos: usize) -> Vec<String> {
        if self.lang == LangId::Ruby {
            return Vec::new();
        }
        let Some(mut cur) = self.tree.root_node().descendant_for_byte_range(pos, pos) else {
            return Vec::new();
        };
        for _ in 0..64 {
            let bases = self.type_node_bases(cur);
            if !bases.is_empty() || self.is_class_like_node(cur.kind()) {
                return bases;
            }
            match cur.parent() {
                Some(p) => cur = p,
                None => break,
            }
        }
        Vec::new()
    }

    fn supports_type_inference(&self) -> bool {
        matches!(
            self.lang,
            LangId::Rust
                | LangId::Go
                | LangId::Python
                | LangId::TypeScript
                | LangId::Tsx
                | LangId::JavaScript
        )
    }

    fn text(&self, n: Node<'_>) -> &'a str {
        self.src
            .get(n.start_byte()..n.end_byte())
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    fn is_class_like_node(&self, kind: &str) -> bool {
        matches!(
            kind,
            "class_definition"
                | "class_declaration"
                | "abstract_class_declaration"
                | "class"
                | "class_specifier"
                | "struct_specifier"
                | "record_declaration"
                | "impl_item"
        )
    }

    fn type_node_bases(&self, n: Node<'_>) -> Vec<String> {
        let mut out = Vec::new();
        match self.lang {
            LangId::Python if n.kind() == "class_definition" => {
                if let Some(supers) = n.child_by_field_name("superclasses") {
                    let mut c = supers.walk();
                    for ch in supers.named_children(&mut c) {
                        if ch.kind() == "keyword_argument" {
                            continue;
                        }
                        if let Some(name) = self.extract_base_name(ch)
                            && !matches!(name.as_str(), "object" | "Generic" | "Protocol" | "ABC")
                        {
                            out.push(name);
                        }
                    }
                }
            }
            LangId::TypeScript | LangId::Tsx | LangId::JavaScript
                if matches!(
                    n.kind(),
                    "class_declaration" | "abstract_class_declaration" | "class"
                ) =>
            {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "class_heritage" {
                        let mut c2 = ch.walk();
                        for clause in ch.named_children(&mut c2) {
                            if clause.kind() == "implements_clause" {
                                continue;
                            }
                            let target = if clause.kind() == "extends_clause" {
                                clause.named_child(0)
                            } else {
                                Some(clause)
                            };
                            if let Some(base) = target
                                && let Some(name) = self.extract_base_name(base)
                            {
                                out.push(name);
                            }
                        }
                    } else if ch.kind() == "extends_clause"
                        && let Some(base) = ch.named_child(0)
                        && let Some(name) = self.extract_base_name(base)
                    {
                        out.push(name);
                    }
                }
            }
            LangId::Java if n.kind() == "class_declaration" => {
                if let Some(sup) = n.child_by_field_name("superclass") {
                    let mut c = sup.walk();
                    for ch in sup.named_children(&mut c) {
                        if let Some(name) = self.extract_base_name(ch) {
                            out.push(name);
                        }
                    }
                }
            }
            LangId::Swift if n.kind() == "class_declaration" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "inheritance_specifier"
                        && let Some(base) = ch.named_child(0)
                        && let Some(name) = self.extract_base_name(base)
                    {
                        out.push(name);
                    }
                }
            }
            LangId::Kotlin if n.kind() == "class_declaration" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "delegation_specifiers" {
                        let mut c2 = ch.walk();
                        for spec in ch.named_children(&mut c2) {
                            if let Some(name) = self.extract_base_name(spec) {
                                out.push(name);
                            }
                        }
                    } else if ch.kind() == "delegation_specifier"
                        && let Some(name) = self.extract_base_name(ch)
                    {
                        out.push(name);
                    }
                }
            }
            LangId::CSharp if matches!(n.kind(), "class_declaration" | "record_declaration") => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "base_list" {
                        let mut c2 = ch.walk();
                        for base in ch.named_children(&mut c2) {
                            if let Some(name) = self.extract_base_name(base) {
                                out.push(name);
                            }
                        }
                    }
                }
            }
            LangId::Scala if n.kind() == "class_definition" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "extends_clause"
                        && let Some(base) = ch.named_child(0)
                        && let Some(name) = self.extract_base_name(base)
                    {
                        out.push(name);
                    }
                }
            }
            LangId::Php if n.kind() == "class_declaration" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "base_clause"
                        && let Some(base) = ch.named_child(0)
                        && let Some(name) = self.extract_base_name(base)
                    {
                        out.push(name);
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn extract_base_name(&self, mut n: Node<'_>) -> Option<String> {
        for _ in 0..6 {
            match n.kind() {
                "subscript" => {
                    n = n
                        .child_by_field_name("value")
                        .or_else(|| n.named_child(0))?;
                }
                "generic_type"
                | "generic_name"
                | "parameterized_type"
                | "user_type"
                | "delegation_specifier"
                | "constructor_invocation"
                | "type_arguments" => {
                    n = n.named_child(0)?;
                }
                "attribute"
                | "member_expression"
                | "scoped_type_identifier"
                | "qualified_name"
                | "scope_resolution" => {
                    let t = self.text(n);
                    let seg = last_type_segment(t);
                    return (!seg.is_empty()).then(|| seg.to_string());
                }
                _ => break,
            }
        }
        let raw = self.text(n).split(['<', '[', '(']).next()?.trim();
        let seg = last_type_segment(raw);
        (!seg.is_empty()).then(|| seg.to_string())
    }

    fn is_super_expr(&self, n: Node<'_>) -> bool {
        if self.lang == LangId::Ruby {
            return false;
        }
        let k = n.kind();
        if matches!(k, "super" | "super_expression" | "base_expression") {
            return true;
        }
        if k == "identifier" {
            let t = self.text(n);
            return t == "super" || (self.lang == LangId::CSharp && t == "base");
        }
        if self.lang == LangId::Php
            && matches!(k, "relative_scope" | "name")
            && self.text(n) == "parent"
        {
            return true;
        }
        if self.lang == LangId::Python && k == "call" {
            return n
                .child_by_field_name("function")
                .is_some_and(|f| f.kind() == "identifier" && self.text(f) == "super");
        }
        false
    }

    fn receiver_expr_for_member(
        &self,
        node: Node<'a>,
        start: usize,
        end: usize,
    ) -> Option<Node<'a>> {
        let mut cur = node.parent();
        for _ in 0..3 {
            let n = cur?;
            match n.kind() {
                "field_expression" => {
                    if let Some(f) = n.child_by_field_name("field")
                        && f.start_byte() <= start
                        && end <= f.end_byte()
                    {
                        return n.child_by_field_name("value");
                    }
                }
                "selector_expression" => {
                    if let Some(f) = n.child_by_field_name("field")
                        && f.start_byte() <= start
                        && end <= f.end_byte()
                    {
                        return n.child_by_field_name("operand");
                    }
                }
                "attribute" => {
                    if let Some(f) = n.child_by_field_name("attribute")
                        && f.start_byte() <= start
                        && end <= f.end_byte()
                    {
                        return n.child_by_field_name("object");
                    }
                }
                "member_expression" => {
                    if let Some(f) = n.child_by_field_name("property")
                        && f.start_byte() <= start
                        && end <= f.end_byte()
                    {
                        return n.child_by_field_name("object");
                    }
                }
                "method_invocation" => {
                    if let Some(f) = n.child_by_field_name("name")
                        && f.start_byte() <= start
                        && end <= f.end_byte()
                    {
                        return n.child_by_field_name("object");
                    }
                }
                "member_access_expression" => {
                    if let Some(f) = n.child_by_field_name("name")
                        && f.start_byte() <= start
                        && end <= f.end_byte()
                    {
                        return n.child_by_field_name("expression");
                    }
                }
                "scoped_call_expression" if self.lang == LangId::Php => {
                    if let Some(f) = n.child_by_field_name("name")
                        && f.start_byte() <= start
                        && end <= f.end_byte()
                    {
                        return n.child_by_field_name("scope");
                    }
                }
                "navigation_expression" => {
                    if let Some(first) = n.named_child(0)
                        && first.end_byte() <= start
                    {
                        return Some(first);
                    }
                }
                _ => {}
            }
            cur = n.parent();
        }
        None
    }

    fn enclosing_type_name(&self, anchor: Node<'_>) -> Option<String> {
        let mut cur = Some(anchor);
        for _ in 0..64 {
            let n = cur?;
            match (self.lang, n.kind()) {
                (LangId::Rust, "impl_item") => {
                    if let Some(ty) = n.child_by_field_name("type") {
                        return self.parse_rust_type(ty, 0).resolve_owner(LangId::Rust);
                    }
                }
                (LangId::Go, "method_declaration") => {
                    if let Some(recv) = n.child_by_field_name("receiver")
                        && let Some(decl) = recv.named_child(0)
                        && let Some(ty) = decl.child_by_field_name("type")
                    {
                        return self.parse_go_type(ty, 0).resolve_owner(LangId::Go);
                    }
                }
                (LangId::Python, "class_definition") => {
                    if let Some(nm) = n.child_by_field_name("name") {
                        return Some(self.text(nm).to_string());
                    }
                }
                (
                    LangId::TypeScript | LangId::Tsx | LangId::JavaScript,
                    "class_declaration" | "abstract_class_declaration" | "class",
                ) => {
                    if let Some(nm) = n.child_by_field_name("name") {
                        return Some(self.text(nm).to_string());
                    }
                }
                _ => {}
            }
            cur = n.parent();
        }
        None
    }

    fn ensure_indexed(&mut self) {
        if self.indexed {
            return;
        }
        self.indexed = true;
        let root = self.tree.root_node();
        match self.lang {
            LangId::Rust => self.index_rust(root, None),
            LangId::Go => self.index_go(root),
            LangId::Python => self.index_python(root),
            LangId::TypeScript | LangId::Tsx | LangId::JavaScript => self.index_ts(root),
            _ => {}
        }
    }

    fn index_rust(&mut self, root: Node<'a>, owner: Option<&str>) {
        let mut stack: Vec<(Node<'a>, Option<String>)> = vec![(root, owner.map(str::to_string))];
        while let Some((n, cur_owner)) = stack.pop() {
            match n.kind() {
                "struct_item" => {
                    if let Some(nm) = n.child_by_field_name("name") {
                        let sname = self.text(nm).to_string();
                        if let Some(body) = n.child_by_field_name("body") {
                            let mut fields = HashMap::new();
                            let mut c = body.walk();
                            let mut tuple_idx = 0usize;
                            for ch in body.named_children(&mut c) {
                                if ch.kind() == "field_declaration" {
                                    if let (Some(fnm), Some(fty)) = (
                                        ch.child_by_field_name("name"),
                                        ch.child_by_field_name("type"),
                                    ) {
                                        let ty = self.parse_rust_type(fty, 0);
                                        if !ty.is_unknown() {
                                            fields.insert(self.text(fnm).to_string(), ty);
                                        }
                                    }
                                } else if body.kind() == "ordered_field_declaration_list" {
                                    if matches!(
                                        ch.kind(),
                                        "visibility_modifier"
                                            | "attribute_item"
                                            | "line_comment"
                                            | "block_comment"
                                    ) {
                                        continue;
                                    }
                                    let ty = self.parse_rust_type(ch, 0);
                                    if !ty.is_unknown() {
                                        fields.insert(tuple_idx.to_string(), ty);
                                    }
                                    tuple_idx += 1;
                                }
                            }
                            if !fields.is_empty() {
                                self.fields.entry(sname).or_default().extend(fields);
                            }
                        }
                    }
                    continue;
                }
                "impl_item" => {
                    let impl_ty = n
                        .child_by_field_name("type")
                        .and_then(|t| self.parse_rust_type(t, 0).resolve_owner(LangId::Rust));
                    if let Some(body) = n.child_by_field_name("body") {
                        let mut c = body.walk();
                        for ch in body.named_children(&mut c) {
                            stack.push((ch, impl_ty.clone()));
                        }
                    }
                    continue;
                }
                "function_item" => {
                    if let (Some(nm), Some(ret)) = (
                        n.child_by_field_name("name"),
                        n.child_by_field_name("return_type"),
                    ) {
                        let mut ty = self.parse_rust_type(ret, 0);
                        if let Some(ow) = cur_owner.as_deref() {
                            ty = substitute_self(ty, ow, 0);
                        }
                        if !ty.is_unknown() {
                            self.fn_returns
                                .entry((cur_owner.clone(), self.text(nm).to_string()))
                                .or_insert(ty);
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                stack.push((ch, cur_owner.clone()));
            }
        }
    }

    fn index_go(&mut self, root: Node<'a>) {
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            match n.kind() {
                "type_spec" => {
                    if let (Some(nm), Some(ty)) =
                        (n.child_by_field_name("name"), n.child_by_field_name("type"))
                        && ty.kind() == "struct_type"
                    {
                        let sname = self.text(nm).to_string();
                        let mut fields = HashMap::new();
                        let mut c = ty.walk();
                        for part in ty.named_children(&mut c) {
                            if part.kind() == "field_declaration_list" {
                                let mut c2 = part.walk();
                                for fd in part.named_children(&mut c2) {
                                    if fd.kind() != "field_declaration" {
                                        continue;
                                    }
                                    let Some(ft) = fd.child_by_field_name("type") else {
                                        continue;
                                    };
                                    let parsed = self.parse_go_type(ft, 0);
                                    if parsed.is_unknown() {
                                        continue;
                                    }
                                    let mut c3 = fd.walk();
                                    let names: Vec<Node<'_>> =
                                        fd.children_by_field_name("name", &mut c3).collect();
                                    if names.is_empty() {
                                        if let Some(emb) = parsed.resolve_owner(LangId::Go) {
                                            fields.insert(emb, parsed);
                                        }
                                    } else {
                                        for fnm in names {
                                            fields
                                                .insert(self.text(fnm).to_string(), parsed.clone());
                                        }
                                    }
                                }
                            }
                        }
                        if !fields.is_empty() {
                            self.fields.entry(sname).or_default().extend(fields);
                        }
                    }
                    continue;
                }
                "method_declaration" => {
                    let owner = n
                        .child_by_field_name("receiver")
                        .and_then(|r| r.named_child(0))
                        .and_then(|d| d.child_by_field_name("type"))
                        .and_then(|t| self.parse_go_type(t, 0).resolve_owner(LangId::Go));
                    if let (Some(nm), Some(res)) = (
                        n.child_by_field_name("name"),
                        n.child_by_field_name("result"),
                    ) {
                        let ty = self.parse_go_result(res);
                        if !ty.is_unknown() {
                            self.fn_returns
                                .entry((owner, self.text(nm).to_string()))
                                .or_insert(ty);
                        }
                    }
                    continue;
                }
                "function_declaration" => {
                    if let (Some(nm), Some(res)) = (
                        n.child_by_field_name("name"),
                        n.child_by_field_name("result"),
                    ) {
                        let ty = self.parse_go_result(res);
                        if !ty.is_unknown() {
                            self.fn_returns
                                .entry((None, self.text(nm).to_string()))
                                .or_insert(ty);
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                stack.push(ch);
            }
        }
    }

    fn has_staticmethod_decorator(&self, fn_node: Node<'_>) -> bool {
        let Some(parent) = fn_node
            .parent()
            .filter(|p| p.kind() == "decorated_definition")
        else {
            return false;
        };
        let mut c = parent.walk();
        parent.named_children(&mut c).any(|ch| {
            ch.kind() == "decorator"
                && ch
                    .named_child(0)
                    .is_some_and(|expr| last_type_segment(self.text(expr)) == "staticmethod")
        })
    }

    fn index_python(&mut self, root: Node<'a>) {
        let mut classes: Vec<(String, Node<'a>)> = Vec::new();
        let mut stack: Vec<(Node<'a>, Option<String>)> = vec![(root, None)];
        while let Some((n, cur_owner)) = stack.pop() {
            match n.kind() {
                "class_definition" => {
                    if let (Some(nm), Some(body)) =
                        (n.child_by_field_name("name"), n.child_by_field_name("body"))
                    {
                        let cname = self.text(nm).to_string();
                        classes.push((cname.clone(), body));
                        let mut c = body.walk();
                        let kids: Vec<Node<'_>> = body.named_children(&mut c).collect();
                        for ch in kids.into_iter().rev() {
                            stack.push((ch, Some(cname.clone())));
                        }
                    }
                    continue;
                }
                "function_definition" => {
                    if let (Some(nm), Some(ret)) = (
                        n.child_by_field_name("name"),
                        n.child_by_field_name("return_type"),
                    ) {
                        let mut ty = self.parse_py_type(ret, 0);
                        if let Some(ow) = cur_owner.as_deref() {
                            ty = substitute_self(ty, ow, 0);
                        }
                        if !ty.is_unknown() {
                            self.fn_returns
                                .entry((cur_owner.clone(), self.text(nm).to_string()))
                                .or_insert(ty);
                        }
                    }
                    continue;
                }
                "decorated_definition" => {
                    if let Some(def) = n.child_by_field_name("definition") {
                        stack.push((def, cur_owner));
                    }
                    continue;
                }
                _ => {}
            }
            let mut c = n.walk();
            let kids: Vec<Node<'_>> = n.named_children(&mut c).collect();
            for ch in kids.into_iter().rev() {
                stack.push((ch, cur_owner.clone()));
            }
        }
        for (cname, body) in classes {
            self.index_python_class_fields(&cname, body);
        }
    }

    fn index_python_class_fields(&mut self, cname: &str, body: Node<'a>) {
        let mut methods: Vec<Node<'a>> = Vec::new();
        let mut c = body.walk();
        for stmt in body.named_children(&mut c) {
            let item = if stmt.kind() == "decorated_definition" {
                stmt.child_by_field_name("definition").unwrap_or(stmt)
            } else {
                stmt
            };
            match item.kind() {
                "function_definition" => {
                    if !self.has_staticmethod_decorator(item) {
                        methods.push(item);
                    }
                }
                "expression_statement" => {
                    if let Some(assign) = item.named_child(0)
                        && assign.kind() == "assignment"
                        && let Some(left) = assign.child_by_field_name("left")
                        && left.kind() == "identifier"
                    {
                        let fname = self.text(left).to_string();
                        let ty = assign
                            .child_by_field_name("type")
                            .map(|t| substitute_self(self.parse_py_type(t, 0), cname, 0))
                            .filter(|t| !t.is_unknown())
                            .or_else(|| {
                                assign
                                    .child_by_field_name("right")
                                    .filter(|r| r.kind() != "none")
                                    .map(|r| self.expr_type(r, 1))
                                    .filter(|t| !t.is_unknown())
                            });
                        if let Some(ty) = ty {
                            self.fields
                                .entry(cname.to_string())
                                .or_default()
                                .entry(fname)
                                .or_insert(ty);
                        }
                    }
                }
                _ => {}
            }
        }
        methods.sort_by_key(|m| {
            m.child_by_field_name("name")
                .is_none_or(|nm| self.text(nm) != "__init__")
        });
        for m in methods {
            let Some(params) = m.child_by_field_name("parameters") else {
                continue;
            };
            let Some(self_name) = self.python_first_param_name(params) else {
                continue;
            };
            let Some(mbody) = m.child_by_field_name("body") else {
                continue;
            };
            let mut work = vec![mbody];
            while let Some(node) = work.pop() {
                if matches!(node.kind(), "function_definition" | "class_definition") {
                    continue;
                }
                if node.kind() == "assignment"
                    && let Some(left) = node.child_by_field_name("left")
                    && left.kind() == "attribute"
                    && let (Some(obj), Some(attr)) = (
                        left.child_by_field_name("object"),
                        left.child_by_field_name("attribute"),
                    )
                    && obj.kind() == "identifier"
                    && self.text(obj) == self_name
                {
                    let fname = self.text(attr).to_string();
                    let annotated = node
                        .child_by_field_name("type")
                        .map(|t| substitute_self(self.parse_py_type(t, 0), cname, 0))
                        .filter(|t| !t.is_unknown());
                    let inferred = if annotated.is_none() {
                        node.child_by_field_name("right")
                            .filter(|r| r.kind() != "none")
                            .map(|r| self.expr_type(r, 1))
                            .filter(|t| !t.is_unknown())
                    } else {
                        None
                    };
                    if let Some(ty) = annotated.or(inferred) {
                        self.fields
                            .entry(cname.to_string())
                            .or_default()
                            .entry(fname)
                            .or_insert(ty);
                    }
                }
                let mut c2 = node.walk();
                let kids: Vec<Node<'_>> = node.named_children(&mut c2).collect();
                work.extend(kids.into_iter().rev());
            }
        }
    }

    fn index_ts(&mut self, root: Node<'a>) {
        let mut classes: Vec<(String, Node<'a>)> = Vec::new();
        let mut stack: Vec<(Node<'a>, Option<String>)> = vec![(root, None)];
        while let Some((n, cur_owner)) = stack.pop() {
            match n.kind() {
                "class_declaration" | "abstract_class_declaration" | "class" => {
                    if let (Some(nm), Some(body)) =
                        (n.child_by_field_name("name"), n.child_by_field_name("body"))
                    {
                        let cname = self.text(nm).to_string();
                        classes.push((cname.clone(), body));
                        let mut c = body.walk();
                        let kids: Vec<Node<'_>> = body.named_children(&mut c).collect();
                        for ch in kids.into_iter().rev() {
                            stack.push((ch, Some(cname.clone())));
                        }
                    }
                    continue;
                }
                "method_definition" => {
                    if let (Some(nm), Some(ret)) = (
                        n.child_by_field_name("name"),
                        n.child_by_field_name("return_type"),
                    ) {
                        let ty = self.parse_ts_type(ret, 0);
                        if !ty.is_unknown() {
                            self.fn_returns
                                .entry((cur_owner.clone(), self.text(nm).to_string()))
                                .or_insert(ty);
                        }
                    }
                    continue;
                }
                "function_declaration" => {
                    if let (Some(nm), Some(ret)) = (
                        n.child_by_field_name("name"),
                        n.child_by_field_name("return_type"),
                    ) {
                        let ty = self.parse_ts_type(ret, 0);
                        if !ty.is_unknown() {
                            self.fn_returns
                                .entry((None, self.text(nm).to_string()))
                                .or_insert(ty);
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let mut c = n.walk();
            let kids: Vec<Node<'_>> = n.named_children(&mut c).collect();
            for ch in kids.into_iter().rev() {
                stack.push((ch, cur_owner.clone()));
            }
        }
        for (cname, body) in classes {
            self.index_ts_class_fields(&cname, body);
        }
    }

    fn index_ts_class_fields(&mut self, cname: &str, body: Node<'a>) {
        let mut methods: Vec<Node<'a>> = Vec::new();
        let mut c = body.walk();
        for member in body.named_children(&mut c) {
            match member.kind() {
                "public_field_definition" | "field_definition" => {
                    if let Some(nm) = member.child_by_field_name("name") {
                        let fname = self.text(nm).to_string();
                        let ty = member
                            .child_by_field_name("type")
                            .map(|t| self.parse_ts_type(t, 0))
                            .filter(|t| !t.is_unknown())
                            .or_else(|| {
                                member
                                    .child_by_field_name("value")
                                    .filter(|v| !matches!(v.kind(), "null" | "undefined"))
                                    .map(|v| self.expr_type(v, 1))
                                    .filter(|t| !t.is_unknown())
                            });
                        if let Some(ty) = ty {
                            self.fields
                                .entry(cname.to_string())
                                .or_default()
                                .entry(fname)
                                .or_insert(ty);
                        }
                    }
                }
                "method_definition" => methods.push(member),
                _ => {}
            }
        }
        methods.sort_by_key(|m| {
            m.child_by_field_name("name")
                .is_none_or(|nm| self.text(nm) != "constructor")
        });
        for m in methods {
            let is_ctor = m
                .child_by_field_name("name")
                .is_some_and(|nm| self.text(nm) == "constructor");
            if is_ctor && let Some(ps) = m.child_by_field_name("parameters") {
                let mut pc = ps.walk();
                for p in ps.named_children(&mut pc) {
                    if !matches!(p.kind(), "required_parameter" | "optional_parameter") {
                        continue;
                    }
                    let mut pcc = p.walk();
                    let is_prop = p.children(&mut pcc).any(|ch| {
                        ch.kind() == "accessibility_modifier" || self.text(ch) == "readonly"
                    });
                    if is_prop
                        && let (Some(pat), Some(t)) = (
                            p.child_by_field_name("pattern"),
                            p.child_by_field_name("type"),
                        )
                        && pat.kind() == "identifier"
                    {
                        let ty = self.parse_ts_type(t, 0);
                        if !ty.is_unknown() {
                            let fname = self.text(pat).to_string();
                            self.fields
                                .entry(cname.to_string())
                                .or_default()
                                .entry(fname)
                                .or_insert(ty);
                        }
                    }
                }
            }
            let Some(mbody) = m.child_by_field_name("body") else {
                continue;
            };
            let mut work = vec![mbody];
            while let Some(node) = work.pop() {
                if matches!(
                    node.kind(),
                    "class_declaration" | "class" | "function_declaration" | "function_expression"
                ) {
                    continue;
                }
                if node.kind() == "assignment_expression"
                    && let (Some(left), Some(right)) = (
                        node.child_by_field_name("left"),
                        node.child_by_field_name("right"),
                    )
                    && left.kind() == "member_expression"
                    && let (Some(obj), Some(prop)) = (
                        left.child_by_field_name("object"),
                        left.child_by_field_name("property"),
                    )
                    && obj.kind() == "this"
                    && !matches!(right.kind(), "null" | "undefined")
                {
                    let ty = self.expr_type(right, 1);
                    if !ty.is_unknown() {
                        let fname = self.text(prop).to_string();
                        self.fields
                            .entry(cname.to_string())
                            .or_default()
                            .entry(fname)
                            .or_insert(ty);
                    }
                }
                let mut c2 = node.walk();
                let kids: Vec<Node<'_>> = node.named_children(&mut c2).collect();
                work.extend(kids.into_iter().rev());
            }
        }
    }

    fn lookup_field(&self, obj_ty: &Ty, field: &str) -> Ty {
        let mut cur = obj_ty.unwrap_union();
        for _ in 0..MAX_DEREF_STEPS {
            match &cur {
                Ty::Tuple(elems) => {
                    if let Ok(idx) = field.parse::<usize>() {
                        return elems.get(idx).cloned().unwrap_or(Ty::Unknown);
                    }
                    return Ty::Unknown;
                }
                Ty::Named { name, args } => {
                    let base = last_type_segment(name);
                    if let Some(ty) = self.fields.get(base).and_then(|fs| fs.get(field)).cloned() {
                        return ty;
                    }
                    if let Some(ret) = deref_ret(self.lang, name) {
                        let next = apply_builtin_ret(ret, &cur, args).unwrap_union();
                        if !next.is_unknown() && next != cur {
                            cur = next;
                            continue;
                        }
                    }
                    return Ty::Unknown;
                }
                _ => return Ty::Unknown,
            }
        }
        Ty::Unknown
    }

    fn expr_type(&self, n: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        match self.lang {
            LangId::Rust => self.rust_expr_type(n, depth + 1),
            LangId::Go => self.go_expr_type(n, depth + 1),
            LangId::Python => self.py_expr_type(n, depth + 1),
            LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
                self.ts_expr_type(n, depth + 1)
            }
            _ => Ty::Unknown,
        }
    }

    fn rust_expr_type(&self, n: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "self" => self
                .enclosing_type_name(n)
                .map(Ty::named)
                .unwrap_or(Ty::Unknown),
            "identifier" => {
                let name = self.text(n);
                if name == "self" {
                    return self
                        .enclosing_type_name(n)
                        .map(Ty::named)
                        .unwrap_or(Ty::Unknown);
                }
                self.lookup_local(name, n, depth)
            }
            "parenthesized_expression" => n
                .named_child(0)
                .map(|c| self.rust_expr_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "reference_expression" => n
                .child_by_field_name("value")
                .map(|c| self.rust_expr_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "unary_expression" => {
                let Some(val) = n.child_by_field_name("value") else {
                    return Ty::Unknown;
                };
                let t = self.rust_expr_type(val, depth + 1);
                if self.text(n).starts_with('*')
                    && let Ty::Named { ref name, ref args } = t
                    && let Some(ret) = deref_ret(LangId::Rust, name)
                {
                    let d = apply_builtin_ret(ret, &t, args);
                    if !d.is_unknown() {
                        return d;
                    }
                }
                t
            }
            "try_expression" => {
                let Some(inner) = n.named_child(0) else {
                    return Ty::Unknown;
                };
                let mut cur = self.rust_expr_type(inner, depth + 1).unwrap_union();
                for _ in 0..MAX_DEREF_STEPS {
                    match &cur {
                        Ty::Named { name, args }
                            if matches!(name.as_str(), "Option" | "Result" | "LockResult") =>
                        {
                            return args.first().cloned().unwrap_or(Ty::Unknown);
                        }
                        Ty::Named { name, args } => {
                            if let Some(ret) = deref_ret(LangId::Rust, name) {
                                let next = apply_builtin_ret(ret, &cur, args).unwrap_union();
                                if !next.is_unknown() && next != cur {
                                    cur = next;
                                    continue;
                                }
                            }
                            break;
                        }
                        _ => break,
                    }
                }
                cur
            }
            "await_expression" => {
                let Some(inner) = n.named_child(0) else {
                    return Ty::Unknown;
                };
                let t = self.rust_expr_type(inner, depth + 1);
                match &t {
                    Ty::Named { name, args } if name == "Future" || name == "BoxFuture" => {
                        args.first().cloned().unwrap_or(Ty::Unknown)
                    }
                    _ => t,
                }
            }
            "type_cast_expression" => n
                .child_by_field_name("type")
                .map(|t| self.parse_rust_type(t, 0))
                .unwrap_or(Ty::Unknown),
            "struct_expression" => {
                let Some(nm) = n.child_by_field_name("name") else {
                    return Ty::Unknown;
                };
                let ty = self.parse_rust_type(nm, 0);
                match self.enclosing_type_name(n) {
                    Some(ow) => substitute_self(ty, &ow, 0),
                    None => ty,
                }
            }
            "field_expression" => {
                let (Some(obj), Some(field)) = (
                    n.child_by_field_name("value"),
                    n.child_by_field_name("field"),
                ) else {
                    return Ty::Unknown;
                };
                let oty = self.rust_expr_type(obj, depth + 1);
                self.lookup_field(&oty, self.text(field))
            }
            "index_expression" => {
                let Some(obj) = n.named_child(0) else {
                    return Ty::Unknown;
                };
                let oty = self.rust_expr_type(obj, depth + 1);
                match &oty {
                    Ty::Named { name, args }
                        if matches!(
                            name.as_str(),
                            "HashMap" | "BTreeMap" | "IndexMap" | "FxHashMap"
                        ) =>
                    {
                        args.get(1).cloned().unwrap_or(Ty::Unknown)
                    }
                    _ => apply_elem(LangId::Rust, &oty),
                }
            }
            "call_expression" => self.rust_call_type(n, depth + 1),
            "block" => {
                let mut c = n.walk();
                let last = n
                    .named_children(&mut c)
                    .filter(|ch| !ch.kind().contains("comment"))
                    .last();
                match last {
                    Some(expr)
                        if !matches!(
                            expr.kind(),
                            "expression_statement" | "let_declaration" | "empty_statement"
                        ) =>
                    {
                        self.rust_expr_type(expr, depth + 1)
                    }
                    _ => Ty::Unknown,
                }
            }
            "array_expression" => {
                let elem = n
                    .named_child(0)
                    .map(|c| self.rust_expr_type(c, depth + 1))
                    .unwrap_or(Ty::Unknown);
                if elem.is_unknown() {
                    Ty::Unknown
                } else {
                    Ty::generic("array", vec![elem])
                }
            }
            "tuple_expression" => {
                let mut c = n.walk();
                let elems: Vec<Ty> = n
                    .named_children(&mut c)
                    .map(|ch| self.rust_expr_type(ch, depth + 1))
                    .collect();
                if elems.is_empty() {
                    Ty::Unknown
                } else {
                    Ty::Tuple(elems)
                }
            }
            "macro_invocation" => self.rust_vec_macro_type(n, depth + 1),
            _ => Ty::Unknown,
        }
    }

    fn rust_vec_macro_type(&self, n: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let is_vec = n
            .child_by_field_name("macro")
            .is_some_and(|m| self.text(m) == "vec");
        if !is_vec {
            return Ty::Unknown;
        }
        let mut c = n.walk();
        let Some(tt) = n.children(&mut c).find(|ch| ch.kind() == "token_tree") else {
            return Ty::Unknown;
        };
        let mut tc = tt.walk();
        let toks: Vec<Node<'_>> = tt.children(&mut tc).collect();
        let Some(&first) = toks.get(1) else {
            return Ty::Unknown;
        };
        let t = self.text(first);
        let next_kind = toks.get(2).map(|x| x.kind());
        let starts_delim = |idx: usize, delim: &str| {
            toks.get(idx).is_some_and(|x| {
                x.kind() == "token_tree" && x.child(0).is_some_and(|d| d.kind() == delim)
            })
        };
        let elem = if t == "Self" || is_camel_type_ident(t) {
            let resolved_ty = if t == "Self" {
                self.enclosing_type_name(n)
            } else {
                Some(t.to_string())
            };
            let Some(ty_name) = resolved_ty else {
                return Ty::Unknown;
            };
            if starts_delim(2, "{") || matches!(next_kind, Some("," | "]" | ";")) {
                Ty::named(ty_name)
            } else if next_kind == Some("::")
                && let Some(&mnode) = toks.get(3)
                && starts_delim(4, "(")
            {
                let mname = self.text(mnode);
                if let Some(ret) = self
                    .fn_returns
                    .get(&(Some(ty_name.clone()), mname.to_string()))
                {
                    ret.clone()
                } else if matches!(
                    mname,
                    "new"
                        | "default"
                        | "from"
                        | "clone"
                        | "with_capacity"
                        | "open"
                        | "create"
                        | "build"
                ) {
                    Ty::named(ty_name)
                } else {
                    Ty::Unknown
                }
            } else {
                Ty::Unknown
            }
        } else if first.kind() == "identifier" {
            if starts_delim(2, "(") {
                self.fn_returns
                    .get(&(None, t.to_string()))
                    .cloned()
                    .unwrap_or(Ty::Unknown)
            } else if matches!(next_kind, Some("," | "]" | ";")) {
                self.lookup_local(t, n, depth + 1)
            } else {
                Ty::Unknown
            }
        } else {
            Ty::Unknown
        };
        if elem.is_unknown() {
            Ty::Unknown
        } else {
            Ty::generic("Vec", vec![elem])
        }
    }

    fn rust_call_type(&self, call: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let Some(func) = call.child_by_field_name("function") else {
            return Ty::Unknown;
        };
        let args_node = call.child_by_field_name("arguments");
        let first_arg = args_node.and_then(|a| a.named_child(0));
        match func.kind() {
            "field_expression" => {
                let (Some(recv), Some(field)) = (
                    func.child_by_field_name("value"),
                    func.child_by_field_name("field"),
                ) else {
                    return Ty::Unknown;
                };
                let rty = self.rust_expr_type(recv, depth + 1);
                let mname = self.text(field);
                let built = apply_method_builtin(LangId::Rust, &rty, mname);
                if !built.is_unknown() {
                    return built;
                }
                if let Some(ow) = rty.resolve_owner(LangId::Rust)
                    && let Some(ret) = self.fn_returns.get(&(Some(ow), mname.to_string()))
                {
                    return ret.clone();
                }
                Ty::Unknown
            }
            "scoped_identifier" | "generic_function" | "identifier" => {
                let mut segs = Vec::new();
                let mut generic_args = Vec::new();
                self.collect_rust_path_segs(func, &mut segs, &mut generic_args, 0);
                if segs.is_empty() {
                    return Ty::Unknown;
                }
                if let Some(wrap) = rust_wrapper_ctor(&segs) {
                    let inner = first_arg
                        .map(|a| self.rust_expr_type(a, depth + 1))
                        .unwrap_or(Ty::Unknown);
                    return Ty::generic(wrap, vec![inner]);
                }
                if rust_identity_call(&segs) {
                    return first_arg
                        .map(|a| self.rust_expr_type(a, depth + 1))
                        .unwrap_or(Ty::Unknown);
                }
                if segs.len() >= 2 {
                    let method = *segs.last().unwrap_or(&"");
                    let raw_ty = segs[segs.len() - 2];
                    let owner = if raw_ty == "Self" {
                        self.enclosing_type_name(call)
                    } else if is_pascal_ident(raw_ty) {
                        Some(raw_ty.to_string())
                    } else {
                        None
                    };
                    if let Some(ow) = owner {
                        if let Some(ret) = self.fn_returns.get(&(Some(ow.clone()), method.into())) {
                            return ret.clone();
                        }
                        if matches!(
                            method,
                            "new"
                                | "default"
                                | "from"
                                | "clone"
                                | "with_capacity"
                                | "open"
                                | "create"
                                | "build"
                        ) {
                            return Ty::generic(ow, generic_args);
                        }
                        if method == "try_from" {
                            return Ty::generic("Result", vec![Ty::generic(ow, generic_args)]);
                        }
                    }
                } else if segs.len() == 1 {
                    let fname = segs[0];
                    if let Some(ret) = self.fn_returns.get(&(None, fname.to_string())) {
                        return ret.clone();
                    }
                    if is_pascal_ident(fname) {
                        return Ty::generic(fname, generic_args);
                    }
                }
                Ty::Unknown
            }
            _ => Ty::Unknown,
        }
    }

    fn collect_rust_path_segs(
        &self,
        n: Node<'a>,
        segs: &mut Vec<&'a str>,
        gargs: &mut Vec<Ty>,
        depth: u8,
    ) {
        if depth >= MAX_TYPE_DEPTH {
            return;
        }
        match n.kind() {
            "identifier" | "type_identifier" | "self" | "metavariable" => {
                segs.push(self.text(n));
            }
            "generic_function" => {
                if let Some(f) = n.child_by_field_name("function") {
                    self.collect_rust_path_segs(f, segs, gargs, depth + 1);
                }
                if let Some(ta) = n.child_by_field_name("type_arguments") {
                    let mut c = ta.walk();
                    for arg in ta.named_children(&mut c) {
                        if !matches!(arg.kind(), "lifetime") {
                            gargs.push(self.parse_rust_type(arg, depth + 1));
                        }
                    }
                }
            }
            "generic_type" => {
                if let Some(t) = n.child_by_field_name("type") {
                    self.collect_rust_path_segs(t, segs, gargs, depth + 1);
                }
                if let Some(ta) = n.child_by_field_name("type_arguments") {
                    let mut c = ta.walk();
                    for arg in ta.named_children(&mut c) {
                        if !matches!(arg.kind(), "lifetime") {
                            gargs.push(self.parse_rust_type(arg, depth + 1));
                        }
                    }
                }
            }
            "scoped_identifier" | "scoped_type_identifier" => {
                if let Some(p) = n.child_by_field_name("path") {
                    self.collect_rust_path_segs(p, segs, gargs, depth + 1);
                }
                if let Some(nm) = n.child_by_field_name("name") {
                    segs.push(self.text(nm));
                }
            }
            _ => {}
        }
    }

    fn parse_rust_type(&self, n: Node<'_>, depth: u8) -> Ty {
        if depth >= MAX_TYPE_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "reference_type" | "pointer_type" | "abstract_type" | "dynamic_type" => n
                .child_by_field_name("type")
                .or_else(|| n.named_child(0))
                .map(|c| self.parse_rust_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "type_identifier" | "primitive_type" => Ty::named(self.text(n)),
            "scoped_type_identifier" => n
                .child_by_field_name("name")
                .map(|nm| Ty::named(self.text(nm)))
                .unwrap_or(Ty::Unknown),
            "generic_type" => {
                let base = n
                    .child_by_field_name("type")
                    .map(|t| match self.parse_rust_type(t, depth + 1) {
                        Ty::Named { name, .. } => name,
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                let mut args = Vec::new();
                if let Some(ta) = n.child_by_field_name("type_arguments") {
                    let mut c = ta.walk();
                    for arg in ta.named_children(&mut c) {
                        if !matches!(arg.kind(), "lifetime") {
                            args.push(self.parse_rust_type(arg, depth + 1));
                        }
                    }
                }
                Ty::generic(base, args)
            }
            "array_type" => {
                let elem = n
                    .child_by_field_name("element")
                    .or_else(|| n.named_child(0))
                    .map(|e| self.parse_rust_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                Ty::generic("array", vec![elem])
            }
            "slice_type" => {
                let elem = n
                    .named_child(0)
                    .map(|e| self.parse_rust_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                Ty::generic("slice", vec![elem])
            }
            "tuple_type" => {
                let mut c = n.walk();
                let elems: Vec<Ty> = n
                    .named_children(&mut c)
                    .map(|ch| self.parse_rust_type(ch, depth + 1))
                    .collect();
                if elems.is_empty() {
                    Ty::Unknown
                } else {
                    Ty::Tuple(elems)
                }
            }
            "bounded_type" => n
                .named_child(0)
                .map(|c| self.parse_rust_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "type_binding" => n
                .child_by_field_name("type")
                .map(|t| self.parse_rust_type(t, depth + 1))
                .unwrap_or(Ty::Unknown),
            _ => Ty::Unknown,
        }
    }

    fn go_expr_type(&self, n: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "identifier" => self.lookup_local(self.text(n), n, depth),
            "parenthesized_expression" => n
                .named_child(0)
                .map(|c| self.go_expr_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "composite_literal" => n
                .child_by_field_name("type")
                .map(|t| self.parse_go_type(t, 0))
                .unwrap_or(Ty::Unknown),
            "unary_expression" => {
                let Some(op) = n.child_by_field_name("operand") else {
                    return Ty::Unknown;
                };
                let t = self.go_expr_type(op, depth + 1);
                if self.text(n).starts_with("<-") {
                    apply_elem(LangId::Go, &t)
                } else {
                    t
                }
            }
            "type_assertion_expression" => n
                .child_by_field_name("type")
                .map(|t| self.parse_go_type(t, 0))
                .unwrap_or(Ty::Unknown),
            "type_conversion_expression" => n
                .child_by_field_name("type")
                .map(|t| self.parse_go_type(t, 0))
                .unwrap_or(Ty::Unknown),
            "index_expression" => {
                let Some(op) = n.child_by_field_name("operand") else {
                    return Ty::Unknown;
                };
                let oty = self.go_expr_type(op, depth + 1);
                apply_elem(LangId::Go, &oty)
            }
            "selector_expression" => {
                let (Some(op), Some(field)) = (
                    n.child_by_field_name("operand"),
                    n.child_by_field_name("field"),
                ) else {
                    return Ty::Unknown;
                };
                let oty = self.go_expr_type(op, depth + 1);
                self.lookup_field(&oty, self.text(field))
            }
            "call_expression" => self.go_call_type(n, depth + 1),
            _ => Ty::Unknown,
        }
    }

    fn go_call_type(&self, call: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let Some(func) = call.child_by_field_name("function") else {
            return Ty::Unknown;
        };
        let args = call.child_by_field_name("arguments");
        match func.kind() {
            "identifier" => {
                let fname = self.text(func);
                if matches!(fname, "new" | "make")
                    && let Some(first) = args.and_then(|a| a.named_child(0))
                {
                    return self.parse_go_type(first, 0);
                }
                if let Some(ret) = self.fn_returns.get(&(None, fname.to_string())) {
                    return ret.clone();
                }
                Ty::Unknown
            }
            "selector_expression" => {
                let (Some(op), Some(field)) = (
                    func.child_by_field_name("operand"),
                    func.child_by_field_name("field"),
                ) else {
                    return Ty::Unknown;
                };
                let oty = self.go_expr_type(op, depth + 1);
                if let Some(ow) = oty.resolve_owner(LangId::Go)
                    && let Some(ret) = self.fn_returns.get(&(Some(ow), self.text(field).into()))
                {
                    return ret.clone();
                }
                Ty::Unknown
            }
            "parenthesized_expression" => func
                .named_child(0)
                .map(|t| self.parse_go_type(t, 0))
                .unwrap_or(Ty::Unknown),
            _ => Ty::Unknown,
        }
    }

    fn parse_go_type(&self, n: Node<'_>, depth: u8) -> Ty {
        if depth >= MAX_TYPE_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "pointer_type" => n
                .named_child(0)
                .map(|c| self.parse_go_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "type_identifier" => Ty::named(self.text(n)),
            "qualified_type" => n
                .child_by_field_name("name")
                .map(|nm| Ty::named(self.text(nm)))
                .unwrap_or(Ty::Unknown),
            "generic_type" => {
                let base = n
                    .child_by_field_name("type")
                    .map(|t| match self.parse_go_type(t, depth + 1) {
                        Ty::Named { name, .. } => name,
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                let mut args = Vec::new();
                if let Some(ta) = n.child_by_field_name("type_arguments") {
                    let mut c = ta.walk();
                    for arg in ta.named_children(&mut c) {
                        args.push(self.parse_go_type(arg, depth + 1));
                    }
                }
                Ty::generic(base, args)
            }
            "slice_type" => {
                let elem = n
                    .child_by_field_name("element")
                    .map(|e| self.parse_go_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                Ty::generic("slice", vec![elem])
            }
            "array_type" => {
                let elem = n
                    .child_by_field_name("element")
                    .map(|e| self.parse_go_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                Ty::generic("array", vec![elem])
            }
            "map_type" => {
                let k = n
                    .child_by_field_name("key")
                    .map(|e| self.parse_go_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                let v = n
                    .child_by_field_name("value")
                    .map(|e| self.parse_go_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                Ty::generic("map", vec![k, v])
            }
            "channel_type" => {
                let elem = n
                    .child_by_field_name("value")
                    .map(|e| self.parse_go_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                Ty::generic("chan", vec![elem])
            }
            "parenthesized_type" => n
                .named_child(0)
                .map(|c| self.parse_go_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            _ => Ty::Unknown,
        }
    }

    fn parse_go_result(&self, res: Node<'_>) -> Ty {
        if res.kind() == "parameter_list" {
            let mut c = res.walk();
            let params: Vec<Node<'_>> = res.named_children(&mut c).collect();
            if params.len() == 1 {
                return params[0]
                    .child_by_field_name("type")
                    .map(|t| self.parse_go_type(t, 0))
                    .unwrap_or(Ty::Unknown);
            }
            let tys: Vec<Ty> = params
                .iter()
                .filter_map(|p| {
                    p.child_by_field_name("type")
                        .map(|t| self.parse_go_type(t, 0))
                })
                .collect();
            return if tys.is_empty() {
                Ty::Unknown
            } else {
                Ty::Tuple(tys)
            };
        }
        self.parse_go_type(res, 0)
    }

    fn py_expr_type(&self, n: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "identifier" => self.lookup_local(self.text(n), n, depth),
            "parenthesized_expression" => n
                .named_child(0)
                .map(|c| self.py_expr_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "await" => n
                .named_child(0)
                .map(|c| self.py_expr_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "attribute" => {
                let (Some(obj), Some(attr)) = (
                    n.child_by_field_name("object"),
                    n.child_by_field_name("attribute"),
                ) else {
                    return Ty::Unknown;
                };
                let oty = self.py_expr_type(obj, depth + 1);
                self.lookup_field(&oty, self.text(attr))
            }
            "subscript" => {
                let Some(val) = n.child_by_field_name("value") else {
                    return Ty::Unknown;
                };
                let vty = self.py_expr_type(val, depth + 1);
                apply_method_builtin(LangId::Python, &vty, "__getitem__")
            }
            "list" | "set" => {
                let elem = n
                    .named_child(0)
                    .map(|c| self.py_expr_type(c, depth + 1))
                    .unwrap_or(Ty::Unknown);
                if elem.is_unknown() {
                    Ty::Unknown
                } else {
                    Ty::generic("list", vec![elem])
                }
            }
            "tuple" => {
                let mut c = n.walk();
                let elems: Vec<Ty> = n
                    .named_children(&mut c)
                    .map(|ch| self.py_expr_type(ch, depth + 1))
                    .collect();
                if elems.is_empty() {
                    Ty::Unknown
                } else {
                    Ty::Tuple(elems)
                }
            }
            "dictionary" => {
                let Some(pair) = n.named_child(0).filter(|p| p.kind() == "pair") else {
                    return Ty::Unknown;
                };
                let k = pair
                    .child_by_field_name("key")
                    .map(|e| self.py_expr_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                let v = pair
                    .child_by_field_name("value")
                    .map(|e| self.py_expr_type(e, depth + 1))
                    .unwrap_or(Ty::Unknown);
                if v.is_unknown() {
                    Ty::Unknown
                } else {
                    Ty::generic("dict", vec![k, v])
                }
            }
            "call" => self.py_call_type(n, depth + 1),
            _ => Ty::Unknown,
        }
    }

    fn py_call_type(&self, call: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let Some(func) = call.child_by_field_name("function") else {
            return Ty::Unknown;
        };
        let args = call.child_by_field_name("arguments");
        let first_arg = args.and_then(|a| a.named_child(0));
        match func.kind() {
            "identifier" => {
                let fname = self.text(func);
                match fname {
                    "next" => {
                        return first_arg
                            .map(|a| self.py_iter_elem_type(a, depth + 1))
                            .unwrap_or(Ty::Unknown);
                    }
                    "sorted" | "reversed" | "list" | "tuple" | "set" | "frozenset" | "iter" => {
                        return first_arg
                            .map(|a| self.py_expr_type(a, depth + 1))
                            .unwrap_or(Ty::Unknown);
                    }
                    _ => {}
                }
                if let Some(ret) = self.fn_returns.get(&(None, fname.to_string())) {
                    return ret.clone();
                }
                if is_pascal_ident(fname) {
                    return Ty::named(fname);
                }
                Ty::Unknown
            }
            "attribute" => {
                let (Some(obj), Some(attr)) = (
                    func.child_by_field_name("object"),
                    func.child_by_field_name("attribute"),
                ) else {
                    return Ty::Unknown;
                };
                let mname = self.text(attr);
                let oty = self.py_expr_type(obj, depth + 1);
                let built = apply_method_builtin(LangId::Python, &oty, mname);
                if !built.is_unknown() {
                    return built;
                }
                if let Some(ow) = oty.resolve_owner(LangId::Python)
                    && let Some(ret) = self.fn_returns.get(&(Some(ow), mname.to_string()))
                {
                    return ret.clone();
                }
                if oty.is_unknown() && is_pascal_ident(mname) {
                    return Ty::named(mname);
                }
                Ty::Unknown
            }
            _ => Ty::Unknown,
        }
    }

    fn py_iter_elem_type(&self, iter_expr: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        if iter_expr.kind() == "call"
            && let Some(func) = iter_expr.child_by_field_name("function")
            && func.kind() == "identifier"
            && let Some(args) = iter_expr.child_by_field_name("arguments")
        {
            let fname = self.text(func);
            let mut c = args.walk();
            let pos_args: Vec<Node<'_>> = args
                .named_children(&mut c)
                .filter(|a| a.kind() != "keyword_argument")
                .collect();
            match fname {
                "sorted" | "reversed" | "list" | "tuple" | "set" | "frozenset" | "iter" => {
                    if let Some(&a0) = pos_args.first() {
                        return self.py_iter_elem_type(a0, depth + 1);
                    }
                }
                "enumerate" => {
                    if let Some(&a0) = pos_args.first() {
                        let elem = self.py_iter_elem_type(a0, depth + 1);
                        return Ty::Tuple(vec![Ty::named("int"), elem]);
                    }
                }
                "zip" => {
                    let elems: Vec<Ty> = pos_args
                        .iter()
                        .map(|&a| self.py_iter_elem_type(a, depth + 1))
                        .collect();
                    if !elems.is_empty() {
                        return Ty::Tuple(elems);
                    }
                }
                _ => {}
            }
        }
        let ty = self.py_expr_type(iter_expr, depth + 1);
        apply_elem(LangId::Python, &ty)
    }

    fn parse_py_type(&self, n: Node<'_>, depth: u8) -> Ty {
        if depth >= MAX_TYPE_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "type" => n
                .named_child(0)
                .map(|c| self.parse_py_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "identifier" => Ty::named(self.text(n)),
            "attribute" => n
                .child_by_field_name("attribute")
                .map(|a| Ty::named(self.text(a)))
                .unwrap_or(Ty::Unknown),
            "none" => Ty::named("None"),
            "string" => {
                let raw = self.text(n).trim_matches(['"', '\'']);
                let seg = last_type_segment(raw);
                if !seg.is_empty() && seg.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    Ty::named(seg)
                } else {
                    Ty::Unknown
                }
            }
            "generic_type" | "subscript" => {
                let base_node = n.child_by_field_name("value").or_else(|| n.named_child(0));
                let Some(base_node) = base_node else {
                    return Ty::Unknown;
                };
                let base = match self.parse_py_type(base_node, depth + 1) {
                    Ty::Named { name, .. } => name,
                    _ => return Ty::Unknown,
                };
                let mut args = Vec::new();
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.id() == base_node.id() {
                        continue;
                    }
                    if ch.kind() == "type_parameter" || ch.kind() == "tuple" {
                        let mut c2 = ch.walk();
                        for sub in ch.named_children(&mut c2) {
                            args.push(self.parse_py_type(sub, depth + 1));
                        }
                    } else {
                        args.push(self.parse_py_type(ch, depth + 1));
                    }
                }
                match base.as_str() {
                    "Optional" => args.into_iter().next().unwrap_or(Ty::Unknown),
                    "Union" => Ty::Union(args),
                    "tuple" | "Tuple" => Ty::Tuple(args),
                    _ => Ty::generic(base, args),
                }
            }
            "binary_operator" | "union_type" => {
                let mut c = n.walk();
                let items: Vec<Ty> = n
                    .named_children(&mut c)
                    .map(|ch| self.parse_py_type(ch, depth + 1))
                    .collect();
                Ty::Union(items)
            }
            _ => Ty::Unknown,
        }
    }

    fn ts_expr_type(&self, n: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "this" => self
                .enclosing_type_name(n)
                .map(Ty::named)
                .unwrap_or(Ty::Unknown),
            "identifier" => self.lookup_local(self.text(n), n, depth),
            "parenthesized_expression" | "non_null_expression" => n
                .named_child(0)
                .map(|c| self.ts_expr_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "await_expression" => {
                let Some(inner) = n.named_child(0) else {
                    return Ty::Unknown;
                };
                let t = self.ts_expr_type(inner, depth + 1);
                match &t {
                    Ty::Named { name, args } if name == "Promise" => {
                        args.first().cloned().unwrap_or(Ty::Unknown)
                    }
                    _ => t,
                }
            }
            "as_expression" | "satisfies_expression" => n
                .child_by_field_name("type")
                .or_else(|| n.named_child(1))
                .map(|t| self.parse_ts_type(t, 0))
                .unwrap_or(Ty::Unknown),
            "new_expression" => {
                let Some(ctor) = n.child_by_field_name("constructor") else {
                    return Ty::Unknown;
                };
                let name = last_type_segment(self.text(ctor)).to_string();
                let mut args = Vec::new();
                if let Some(ta) = n.child_by_field_name("type_arguments") {
                    let mut c = ta.walk();
                    for arg in ta.named_children(&mut c) {
                        args.push(self.parse_ts_type(arg, 0));
                    }
                }
                Ty::generic(name, args)
            }
            "member_expression" => {
                let (Some(obj), Some(prop)) = (
                    n.child_by_field_name("object"),
                    n.child_by_field_name("property"),
                ) else {
                    return Ty::Unknown;
                };
                let oty = self.ts_expr_type(obj, depth + 1);
                self.lookup_field(&oty, self.text(prop))
            }
            "subscript_expression" => {
                let Some(obj) = n.child_by_field_name("object") else {
                    return Ty::Unknown;
                };
                let oty = self.ts_expr_type(obj, depth + 1);
                apply_elem(self.lang, &oty)
            }
            "array" => {
                let elem = n
                    .named_child(0)
                    .map(|c| self.ts_expr_type(c, depth + 1))
                    .unwrap_or(Ty::Unknown);
                if elem.is_unknown() {
                    Ty::Unknown
                } else {
                    Ty::generic("Array", vec![elem])
                }
            }
            "call_expression" => self.ts_call_type(n, depth + 1),
            _ => Ty::Unknown,
        }
    }

    fn ts_call_type(&self, call: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let Some(func) = call.child_by_field_name("function") else {
            return Ty::Unknown;
        };
        match func.kind() {
            "identifier" => self
                .fn_returns
                .get(&(None, self.text(func).to_string()))
                .cloned()
                .unwrap_or(Ty::Unknown),
            "member_expression" => {
                let (Some(obj), Some(prop)) = (
                    func.child_by_field_name("object"),
                    func.child_by_field_name("property"),
                ) else {
                    return Ty::Unknown;
                };
                let rty = self.ts_expr_type(obj, depth + 1);
                let mname = self.text(prop);
                let built = apply_method_builtin(self.lang, &rty, mname);
                if !built.is_unknown() {
                    return built;
                }
                if let Some(ow) = rty.resolve_owner(self.lang)
                    && let Some(ret) = self.fn_returns.get(&(Some(ow), mname.to_string()))
                {
                    return ret.clone();
                }
                Ty::Unknown
            }
            _ => Ty::Unknown,
        }
    }

    fn parse_ts_type(&self, n: Node<'_>, depth: u8) -> Ty {
        if depth >= MAX_TYPE_DEPTH {
            return Ty::Unknown;
        }
        match n.kind() {
            "type_annotation" => n
                .named_child(0)
                .map(|c| self.parse_ts_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "type_identifier" | "predefined_type" | "identifier" => Ty::named(self.text(n)),
            "nested_type_identifier" => n
                .child_by_field_name("name")
                .map(|nm| Ty::named(self.text(nm)))
                .unwrap_or(Ty::Unknown),
            "generic_type" => {
                let base = n
                    .child_by_field_name("name")
                    .map(|t| last_type_segment(self.text(t)).to_string())
                    .unwrap_or_default();
                let mut args = Vec::new();
                if let Some(ta) = n.child_by_field_name("type_arguments") {
                    let mut c = ta.walk();
                    for arg in ta.named_children(&mut c) {
                        args.push(self.parse_ts_type(arg, depth + 1));
                    }
                }
                Ty::generic(base, args)
            }
            "array_type" => {
                let elem = n
                    .named_child(0)
                    .map(|c| self.parse_ts_type(c, depth + 1))
                    .unwrap_or(Ty::Unknown);
                Ty::generic("Array", vec![elem])
            }
            "readonly_type" | "parenthesized_type" => n
                .named_child(0)
                .map(|c| self.parse_ts_type(c, depth + 1))
                .unwrap_or(Ty::Unknown),
            "union_type" => {
                let mut c = n.walk();
                let items: Vec<Ty> = n
                    .named_children(&mut c)
                    .map(|ch| self.parse_ts_type(ch, depth + 1))
                    .collect();
                Ty::Union(items)
            }
            "tuple_type" => {
                let mut c = n.walk();
                let elems: Vec<Ty> = n
                    .named_children(&mut c)
                    .map(|ch| self.parse_ts_type(ch, depth + 1))
                    .collect();
                if elems.is_empty() {
                    Ty::Unknown
                } else {
                    Ty::Tuple(elems)
                }
            }
            _ => Ty::Unknown,
        }
    }

    fn lookup_local(&self, name: &str, site: Node<'a>, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let mut child = site;
        let mut cur = site.parent();
        for _ in 0..48 {
            let Some(n) = cur else { break };
            let from_scope = match self.lang {
                LangId::Rust => self.rust_scope_binding(n, child, name, depth + 1),
                LangId::Go => self.go_scope_binding(n, child, name, depth + 1),
                LangId::Python => self.py_scope_binding(n, child, name, depth + 1),
                LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
                    self.ts_scope_binding(n, child, name, depth + 1)
                }
                _ => Lookup::NotFound,
            };
            match from_scope {
                Lookup::Typed(ty) => return ty,
                Lookup::Shadowed => return Ty::Unknown,
                Lookup::NotFound => {}
            }
            match self.sibling_binding_before(n, child, name, depth + 1) {
                Lookup::Typed(ty) => return ty,
                Lookup::Shadowed => return Ty::Unknown,
                Lookup::NotFound => {}
            }
            child = n;
            cur = n.parent();
        }
        Ty::Unknown
    }

    fn sibling_binding_before(
        &self,
        container: Node<'a>,
        child: Node<'a>,
        name: &str,
        depth: u8,
    ) -> Lookup {
        let mut c = container.walk();
        let sibs: Vec<Node<'_>> = container
            .named_children(&mut c)
            .take_while(|s| s.start_byte() < child.start_byte())
            .collect();
        for sib in sibs.into_iter().rev() {
            let res = match self.lang {
                LangId::Rust => self.rust_stmt_binding(sib, name, depth),
                LangId::Go => self.go_stmt_binding(sib, name, depth),
                LangId::Python => self.py_stmt_binding(sib, name, depth),
                LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
                    self.ts_stmt_binding(sib, name, depth)
                }
                _ => Lookup::NotFound,
            };
            if !matches!(res, Lookup::NotFound) {
                return res;
            }
        }
        Lookup::NotFound
    }

    fn rust_scope_binding(&self, n: Node<'a>, child: Node<'a>, name: &str, depth: u8) -> Lookup {
        if depth >= MAX_INFER_DEPTH {
            return Lookup::NotFound;
        }
        match n.kind() {
            "if_expression" | "while_expression" => {
                if let Some(cond) = n.child_by_field_name("condition")
                    && cond.id() != child.id()
                {
                    return self.rust_let_cond_binding(cond, name, depth);
                }
                Lookup::NotFound
            }
            "match_arm" => {
                if let Some(pat) = n.child_by_field_name("pattern")
                    && pat.id() != child.id()
                    && self.rust_pattern_mentions(pat, name)
                {
                    if let Some(match_expr) = n.parent().and_then(|b| b.parent())
                        && match_expr.kind() == "match_expression"
                        && let Some(val) = match_expr.child_by_field_name("value")
                    {
                        let vty = self.rust_expr_type(val, depth + 1);
                        return Lookup::from_ty(self.rust_pattern_binding(pat, &vty, name, 0));
                    }
                    return Lookup::Shadowed;
                }
                Lookup::NotFound
            }
            "for_expression" => {
                if let (Some(pat), Some(val)) = (
                    n.child_by_field_name("pattern"),
                    n.child_by_field_name("value"),
                ) && pat.id() != child.id()
                    && val.id() != child.id()
                    && self.rust_pattern_mentions(pat, name)
                {
                    let iter_ty = self.rust_expr_type(val, depth + 1);
                    let elem = apply_elem(LangId::Rust, &iter_ty);
                    return Lookup::from_ty(self.rust_pattern_binding(pat, &elem, name, 0));
                }
                Lookup::NotFound
            }
            "closure_expression" => {
                let Some(ps) = n.child_by_field_name("parameters") else {
                    return Lookup::NotFound;
                };
                if ps.id() == child.id() {
                    return Lookup::NotFound;
                }
                let mut c = ps.walk();
                for (idx, p) in ps.named_children(&mut c).enumerate() {
                    if p.kind() == "parameter" {
                        if let Some(pat) = p.child_by_field_name("pattern")
                            && self.rust_pattern_mentions(pat, name)
                        {
                            let parsed = p
                                .child_by_field_name("type")
                                .map(|ty| self.parse_rust_type(ty, 0))
                                .unwrap_or(Ty::Unknown);
                            return Lookup::from_ty(
                                self.rust_pattern_binding(pat, &parsed, name, 0),
                            );
                        }
                    } else if self.rust_pattern_mentions(p, name) {
                        let inferred = self.rust_closure_arg_type(n, idx, depth + 1);
                        return Lookup::from_ty(self.rust_pattern_binding(p, &inferred, name, 0));
                    }
                }
                Lookup::NotFound
            }
            "function_item" => {
                let Some(ps) = n.child_by_field_name("parameters") else {
                    return Lookup::NotFound;
                };
                if ps.id() == child.id() {
                    return Lookup::NotFound;
                }
                let mut c = ps.walk();
                for p in ps.named_children(&mut c) {
                    if p.kind() == "self_parameter" && name == "self" {
                        return Lookup::from_ty(
                            self.enclosing_type_name(n)
                                .map(Ty::named)
                                .unwrap_or(Ty::Unknown),
                        );
                    }
                    if p.kind() == "parameter"
                        && let Some(pat) = p.child_by_field_name("pattern")
                        && self.rust_pattern_mentions(pat, name)
                    {
                        let mut parsed = p
                            .child_by_field_name("type")
                            .map(|ty| self.parse_rust_type(ty, 0))
                            .unwrap_or(Ty::Unknown);
                        if let Some(ow) = self.enclosing_type_name(n) {
                            parsed = substitute_self(parsed, &ow, 0);
                        }
                        return Lookup::from_ty(self.rust_pattern_binding(pat, &parsed, name, 0));
                    }
                }
                Lookup::NotFound
            }
            _ => Lookup::NotFound,
        }
    }

    fn rust_closure_arg_type(&self, closure: Node<'a>, param_idx: usize, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let Some(args) = closure.parent() else {
            return Ty::Unknown;
        };
        if args.kind() != "arguments" {
            return Ty::Unknown;
        }
        let mut c = args.walk();
        let arg_pos = args
            .named_children(&mut c)
            .position(|a| a.id() == closure.id());
        let Some(arg_pos) = arg_pos else {
            return Ty::Unknown;
        };
        let Some(call) = args.parent().filter(|p| p.kind() == "call_expression") else {
            return Ty::Unknown;
        };
        let Some(func) = call
            .child_by_field_name("function")
            .filter(|f| f.kind() == "field_expression")
        else {
            return Ty::Unknown;
        };
        let (Some(recv), Some(field)) = (
            func.child_by_field_name("value"),
            func.child_by_field_name("field"),
        ) else {
            return Ty::Unknown;
        };
        let Some(ca) = rust_closure_param(self.text(field), arg_pos, param_idx) else {
            return Ty::Unknown;
        };
        let rty = self.rust_expr_type(recv, depth + 1);
        match ca {
            ClosureArg::Elem => apply_elem(LangId::Rust, &rty),
            ClosureArg::ErrVariant => rty.arg(1),
        }
    }

    fn rust_let_cond_binding(&self, cond: Node<'a>, name: &str, depth: u8) -> Lookup {
        if depth >= MAX_INFER_DEPTH {
            return Lookup::NotFound;
        }
        match cond.kind() {
            "let_condition" => {
                if let (Some(pat), Some(val)) = (
                    cond.child_by_field_name("pattern"),
                    cond.child_by_field_name("value"),
                ) && self.rust_pattern_mentions(pat, name)
                {
                    let vty = self.rust_expr_type(val, depth + 1);
                    return Lookup::from_ty(self.rust_pattern_binding(pat, &vty, name, 0));
                }
                Lookup::NotFound
            }
            "let_chain" => {
                let mut c = cond.walk();
                for ch in cond.named_children(&mut c) {
                    let hit = self.rust_let_cond_binding(ch, name, depth + 1);
                    if !matches!(hit, Lookup::NotFound) {
                        return hit;
                    }
                }
                Lookup::NotFound
            }
            _ => Lookup::NotFound,
        }
    }

    fn rust_stmt_binding(&self, stmt: Node<'a>, name: &str, depth: u8) -> Lookup {
        if stmt.kind() != "let_declaration" {
            return Lookup::NotFound;
        }
        let Some(pat) = stmt.child_by_field_name("pattern") else {
            return Lookup::NotFound;
        };
        if !self.rust_pattern_mentions(pat, name) {
            return Lookup::NotFound;
        }
        let ann = stmt
            .child_by_field_name("type")
            .map(|t| self.parse_rust_type(t, 0))
            .filter(|t| !t.is_unknown());
        let ty = ann.unwrap_or_else(|| {
            stmt.child_by_field_name("value")
                .map(|v| self.rust_expr_type(v, depth + 1))
                .unwrap_or(Ty::Unknown)
        });
        let ty = match self.enclosing_type_name(stmt) {
            Some(ow) => substitute_self(ty, &ow, 0),
            None => ty,
        };
        Lookup::from_ty(self.rust_pattern_binding(pat, &ty, name, 0))
    }

    fn rust_pattern_mentions(&self, pat: Node<'_>, name: &str) -> bool {
        let mut stack = vec![pat];
        let mut budget = 256usize;
        while let Some(n) = stack.pop() {
            if n.kind() == "identifier" && self.text(n) == name {
                return true;
            }
            budget = budget.saturating_sub(1);
            if budget == 0 {
                return false;
            }
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                stack.push(ch);
            }
        }
        false
    }

    fn rust_pattern_binding(&self, pat: Node<'_>, ty: &Ty, name: &str, depth: u8) -> Ty {
        if depth >= MAX_TYPE_DEPTH {
            return Ty::Unknown;
        }
        match pat.kind() {
            "identifier" => {
                if self.text(pat) == name {
                    ty.clone()
                } else {
                    Ty::Unknown
                }
            }
            "mut_pattern" | "ref_pattern" | "reference_pattern" | "match_pattern" => {
                let mut c = pat.walk();
                for ch in pat.named_children(&mut c) {
                    let hit = self.rust_pattern_binding(ch, ty, name, depth + 1);
                    if !hit.is_unknown() {
                        return hit;
                    }
                }
                Ty::Unknown
            }
            "tuple_pattern" => {
                let mut c = pat.walk();
                for (i, ch) in pat.named_children(&mut c).enumerate() {
                    let sub_ty = ty.arg(i);
                    let hit = self.rust_pattern_binding(ch, &sub_ty, name, depth + 1);
                    if !hit.is_unknown() {
                        return hit;
                    }
                }
                Ty::Unknown
            }
            "tuple_struct_pattern" => {
                let ctor = pat
                    .child_by_field_name("type")
                    .map(|t| last_type_segment(self.text(t)))
                    .unwrap_or("");
                let payload = match ctor {
                    "Some" | "Ok" | "Ready" | "Break" => ty.arg(0),
                    "Err" => ty.arg(1),
                    _ => Ty::Unknown,
                };
                let mut c = pat.walk();
                for ch in pat.named_children(&mut c) {
                    if pat
                        .child_by_field_name("type")
                        .is_some_and(|t| t.id() == ch.id())
                    {
                        continue;
                    }
                    let hit = self.rust_pattern_binding(ch, &payload, name, depth + 1);
                    if !hit.is_unknown() {
                        return hit;
                    }
                }
                Ty::Unknown
            }
            _ => Ty::Unknown,
        }
    }

    fn go_scope_binding(&self, n: Node<'a>, child: Node<'a>, name: &str, depth: u8) -> Lookup {
        if depth >= MAX_INFER_DEPTH {
            return Lookup::NotFound;
        }
        match n.kind() {
            "method_declaration" => {
                if let Some(recv) = n.child_by_field_name("receiver")
                    && recv.id() != child.id()
                    && let Some(decl) = recv.named_child(0)
                    && let Some(rn) = decl.child_by_field_name("name")
                    && self.text(rn) == name
                {
                    let ty = decl
                        .child_by_field_name("type")
                        .map(|rt| self.parse_go_type(rt, 0))
                        .unwrap_or(Ty::Unknown);
                    return Lookup::from_ty(ty);
                }
                if let Some(ps) = n.child_by_field_name("parameters")
                    && ps.id() != child.id()
                {
                    let res = self.go_param_list_binding(ps, name);
                    if !matches!(res, Lookup::NotFound) {
                        return res;
                    }
                }
                if let Some(res) = n.child_by_field_name("result")
                    && res.id() != child.id()
                    && res.kind() == "parameter_list"
                {
                    return self.go_param_list_binding(res, name);
                }
                Lookup::NotFound
            }
            "function_declaration" | "func_literal" => {
                if let Some(ps) = n.child_by_field_name("parameters")
                    && ps.id() != child.id()
                {
                    let res = self.go_param_list_binding(ps, name);
                    if !matches!(res, Lookup::NotFound) {
                        return res;
                    }
                }
                if let Some(res) = n.child_by_field_name("result")
                    && res.id() != child.id()
                    && res.kind() == "parameter_list"
                {
                    return self.go_param_list_binding(res, name);
                }
                Lookup::NotFound
            }
            "for_statement" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.id() == child.id() {
                        continue;
                    }
                    if ch.kind() == "range_clause" {
                        if let (Some(left), Some(right)) = (
                            ch.child_by_field_name("left"),
                            ch.child_by_field_name("right"),
                        ) {
                            let mut c2 = left.walk();
                            let names: Vec<Node<'_>> = left.named_children(&mut c2).collect();
                            if names.first().is_some_and(|x| self.text(*x) == name) {
                                let rty = self.go_expr_type(right, depth + 1);
                                let ty = match &rty {
                                    Ty::Named { name: k, args } if k == "map" || k == "chan" => {
                                        args.first().cloned().unwrap_or(Ty::Unknown)
                                    }
                                    _ => Ty::Unknown,
                                };
                                return Lookup::from_ty(ty);
                            }
                            if names.get(1).is_some_and(|x| self.text(*x) == name) {
                                let rty = self.go_expr_type(right, depth + 1);
                                return Lookup::from_ty(apply_elem(LangId::Go, &rty));
                            }
                        }
                    } else if ch.kind() == "for_clause"
                        && let Some(init) = ch.child_by_field_name("initializer")
                    {
                        let res = self.go_stmt_binding(init, name, depth);
                        if !matches!(res, Lookup::NotFound) {
                            return res;
                        }
                    }
                }
                Lookup::NotFound
            }
            "type_case" => {
                let Some(ts) = n.parent().filter(|p| p.kind() == "type_switch_statement") else {
                    return Lookup::NotFound;
                };
                let alias = ts
                    .child_by_field_name("alias")
                    .and_then(|a| a.named_child(0).or(Some(a)));
                if alias.is_some_and(|a| self.text(a) == name) {
                    let mut c = n.walk();
                    let types: Vec<Node<'_>> = n.children_by_field_name("type", &mut c).collect();
                    return if types.len() == 1 {
                        Lookup::from_ty(self.parse_go_type(types[0], 0))
                    } else {
                        Lookup::Shadowed
                    };
                }
                Lookup::NotFound
            }
            "if_statement" => {
                if let Some(init) = n.child_by_field_name("initializer")
                    && init.id() != child.id()
                {
                    return self.go_stmt_binding(init, name, depth);
                }
                Lookup::NotFound
            }
            _ => Lookup::NotFound,
        }
    }

    fn go_param_list_binding(&self, ps: Node<'_>, name: &str) -> Lookup {
        let mut c = ps.walk();
        for p in ps.named_children(&mut c) {
            let mut c2 = p.walk();
            if p.children_by_field_name("name", &mut c2)
                .any(|nm| self.text(nm) == name)
            {
                let Some(ty_node) = p.child_by_field_name("type") else {
                    return Lookup::Shadowed;
                };
                let ty = self.parse_go_type(ty_node, 0);
                let ty = if p.kind() == "variadic_parameter_declaration" {
                    Ty::generic("slice", vec![ty])
                } else {
                    ty
                };
                return Lookup::from_ty(ty);
            }
        }
        Lookup::NotFound
    }

    fn go_stmt_binding(&self, stmt: Node<'a>, name: &str, depth: u8) -> Lookup {
        match stmt.kind() {
            "short_var_declaration" => {
                let (Some(left), Some(right)) = (
                    stmt.child_by_field_name("left"),
                    stmt.child_by_field_name("right"),
                ) else {
                    return Lookup::NotFound;
                };
                let mut c1 = left.walk();
                let lnames: Vec<Node<'_>> = left.named_children(&mut c1).collect();
                let Some(idx) = lnames.iter().position(|x| self.text(*x) == name) else {
                    return Lookup::NotFound;
                };
                let mut c2 = right.walk();
                let rvals: Vec<Node<'_>> = right.named_children(&mut c2).collect();
                if rvals.len() == lnames.len() {
                    return Lookup::from_ty(self.go_expr_type(rvals[idx], depth + 1));
                }
                if rvals.len() == 1 {
                    let rty = self.go_expr_type(rvals[0], depth + 1);
                    let ty = match rty {
                        Ty::Tuple(elems) => elems.get(idx).cloned().unwrap_or(Ty::Unknown),
                        other if idx == 0 => other,
                        _ => Ty::Unknown,
                    };
                    return Lookup::from_ty(ty);
                }
                Lookup::Shadowed
            }
            "var_declaration" => {
                let mut c = stmt.walk();
                for spec in stmt.named_children(&mut c) {
                    if spec.kind() != "var_spec" {
                        continue;
                    }
                    let mut c2 = spec.walk();
                    let names: Vec<Node<'_>> =
                        spec.children_by_field_name("name", &mut c2).collect();
                    let Some(idx) = names.iter().position(|x| self.text(*x) == name) else {
                        continue;
                    };
                    if let Some(t) = spec.child_by_field_name("type") {
                        return Lookup::from_ty(self.parse_go_type(t, 0));
                    }
                    if let Some(vals) = spec.child_by_field_name("value") {
                        let mut c3 = vals.walk();
                        let rvals: Vec<Node<'_>> = vals.named_children(&mut c3).collect();
                        if let Some(&rv) = rvals.get(idx) {
                            return Lookup::from_ty(self.go_expr_type(rv, depth + 1));
                        }
                        if rvals.len() == 1 && idx == 0 {
                            return Lookup::from_ty(self.go_expr_type(rvals[0], depth + 1));
                        }
                    }
                    return Lookup::Shadowed;
                }
                Lookup::NotFound
            }
            _ => Lookup::NotFound,
        }
    }

    fn python_first_param_name(&self, params: Node<'_>) -> Option<&'a str> {
        let mut c = params.walk();
        for p in params.named_children(&mut c) {
            match p.kind() {
                "identifier" => return Some(self.text(p)),
                "typed_parameter" => {
                    if let Some(first) = p.named_child(0)
                        && first.kind() == "identifier"
                    {
                        return Some(self.text(first));
                    }
                }
                "default_parameter" | "typed_default_parameter" => {
                    if let Some(nm) = p.child_by_field_name("name") {
                        return Some(self.text(nm));
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn py_scope_binding(&self, n: Node<'a>, child: Node<'a>, name: &str, depth: u8) -> Lookup {
        if depth >= MAX_INFER_DEPTH {
            return Lookup::NotFound;
        }
        match n.kind() {
            "for_statement" | "for_in_clause" => {
                if let (Some(left), Some(right)) = (
                    n.child_by_field_name("left"),
                    n.child_by_field_name("right"),
                ) && left.id() != child.id()
                    && right.id() != child.id()
                    && self.py_target_mentions(left, name)
                {
                    let elem = self.py_iter_elem_type(right, depth + 1);
                    return Lookup::from_ty(self.py_target_binding(left, &elem, name, 0));
                }
                Lookup::NotFound
            }
            "except_clause" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.id() == child.id() {
                        continue;
                    }
                    if ch.kind() == "as_pattern"
                        && let (Some(val), Some(alias)) =
                            (ch.named_child(0), ch.child_by_field_name("alias"))
                    {
                        let target = alias.named_child(0).unwrap_or(alias);
                        if self.text(target) == name {
                            return Lookup::from_ty(self.parse_py_except_type(val));
                        }
                    }
                }
                if let (Some(val), Some(alias)) = (
                    n.child_by_field_name("value"),
                    n.child_by_field_name("alias"),
                ) && self.text(alias) == name
                {
                    return Lookup::from_ty(self.parse_py_except_type(val));
                }
                Lookup::NotFound
            }
            "with_statement" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.id() == child.id() || ch.kind() != "with_clause" {
                        continue;
                    }
                    let mut c2 = ch.walk();
                    for item in ch.named_children(&mut c2) {
                        if let Some(ap) = item.named_child(0).filter(|x| x.kind() == "as_pattern")
                            && let (Some(val), Some(alias)) =
                                (ap.named_child(0), ap.child_by_field_name("alias"))
                        {
                            let target = alias.named_child(0).unwrap_or(alias);
                            if self.text(target) == name {
                                return Lookup::from_ty(self.py_expr_type(val, depth + 1));
                            }
                        }
                    }
                }
                Lookup::NotFound
            }
            "lambda" => {
                if let Some(ps) = n.child_by_field_name("parameters")
                    && ps.id() != child.id()
                    && self.py_param_list_mentions(ps, name)
                {
                    return Lookup::Shadowed;
                }
                Lookup::NotFound
            }
            "function_definition" => {
                let Some(ps) = n.child_by_field_name("parameters") else {
                    return Lookup::NotFound;
                };
                if ps.id() == child.id() {
                    return Lookup::NotFound;
                }
                let is_static = self.has_staticmethod_decorator(n);
                if !is_static
                    && self.python_first_param_name(ps) == Some(name)
                    && let Some(cls) = self.enclosing_type_name(n)
                {
                    return Lookup::Typed(Ty::named(cls));
                }
                let mut c = ps.walk();
                for p in ps.named_children(&mut c) {
                    match p.kind() {
                        "identifier" if self.text(p) == name => return Lookup::Shadowed,
                        "list_splat_pattern" | "dictionary_splat_pattern" => {
                            if p.named_child(0).is_some_and(|x| self.text(x) == name) {
                                return Lookup::Shadowed;
                            }
                        }
                        "typed_parameter" => {
                            let param_id = p.named_child(0).map(|first| {
                                if matches!(
                                    first.kind(),
                                    "list_splat_pattern" | "dictionary_splat_pattern"
                                ) {
                                    first.named_child(0).unwrap_or(first)
                                } else {
                                    first
                                }
                            });
                            if param_id.is_some_and(|id| self.text(id) == name) {
                                let ty = p
                                    .child_by_field_name("type")
                                    .map(|t| self.parse_py_type(t, 0))
                                    .unwrap_or(Ty::Unknown);
                                return Lookup::from_ty(ty);
                            }
                        }
                        "typed_default_parameter" => {
                            if let Some(nm) = p.child_by_field_name("name")
                                && self.text(nm) == name
                            {
                                if let Some(ty) = p.child_by_field_name("type") {
                                    let parsed = self.parse_py_type(ty, 0);
                                    if !parsed.is_unknown() {
                                        return Lookup::Typed(parsed);
                                    }
                                }
                                if let Some(val) = p
                                    .child_by_field_name("value")
                                    .filter(|v| v.kind() != "none")
                                {
                                    return Lookup::from_ty(self.py_expr_type(val, depth + 1));
                                }
                                return Lookup::Shadowed;
                            }
                        }
                        "default_parameter" => {
                            if let Some(nm) = p.child_by_field_name("name")
                                && self.text(nm) == name
                            {
                                if let Some(val) = p
                                    .child_by_field_name("value")
                                    .filter(|v| v.kind() != "none")
                                {
                                    return Lookup::from_ty(self.py_expr_type(val, depth + 1));
                                }
                                return Lookup::Shadowed;
                            }
                        }
                        _ => {}
                    }
                }
                Lookup::NotFound
            }
            _ => Lookup::NotFound,
        }
    }

    fn py_param_list_mentions(&self, ps: Node<'_>, name: &str) -> bool {
        let mut c = ps.walk();
        for p in ps.named_children(&mut c) {
            match p.kind() {
                "identifier" if self.text(p) == name => return true,
                "default_parameter" | "typed_default_parameter"
                    if p.child_by_field_name("name")
                        .is_some_and(|nm| self.text(nm) == name) =>
                {
                    return true;
                }
                "list_splat_pattern" | "dictionary_splat_pattern"
                    if p.named_child(0).is_some_and(|x| self.text(x) == name) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    fn parse_py_except_type(&self, val: Node<'_>) -> Ty {
        if val.kind() == "tuple" {
            let mut c = val.walk();
            let items: Vec<Ty> = val
                .named_children(&mut c)
                .map(|ch| self.parse_py_type(ch, 0))
                .collect();
            Ty::Union(items)
        } else {
            self.parse_py_type(val, 0)
        }
    }

    fn py_stmt_binding(&self, stmt: Node<'a>, name: &str, depth: u8) -> Lookup {
        let assign = match stmt.kind() {
            "expression_statement" => stmt.named_child(0).filter(|c| c.kind() == "assignment"),
            "assignment" => Some(stmt),
            _ => None,
        };
        let Some(assign) = assign else {
            return Lookup::NotFound;
        };
        let Some(left) = assign.child_by_field_name("left") else {
            return Lookup::NotFound;
        };
        if !self.py_target_mentions(left, name) {
            return Lookup::NotFound;
        }
        if let Some(ty) = assign.child_by_field_name("type") {
            let parsed = self.parse_py_type(ty, 0);
            if !parsed.is_unknown() {
                return Lookup::from_ty(self.py_target_binding(left, &parsed, name, 0));
            }
        }
        let Some(right) = assign.child_by_field_name("right") else {
            return Lookup::Shadowed;
        };
        if right.kind() == "none" {
            return Lookup::NotFound;
        }
        let rty = self.py_expr_type(right, depth + 1);
        Lookup::from_ty(self.py_target_binding(left, &rty, name, 0))
    }

    fn py_target_mentions(&self, pat: Node<'_>, name: &str) -> bool {
        let mut stack = vec![pat];
        let mut budget = 256usize;
        while let Some(n) = stack.pop() {
            if n.kind() == "identifier" && self.text(n) == name {
                return true;
            }
            if n.kind() == "attribute" {
                continue;
            }
            budget = budget.saturating_sub(1);
            if budget == 0 {
                return false;
            }
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                stack.push(ch);
            }
        }
        false
    }

    fn py_target_binding(&self, pat: Node<'_>, ty: &Ty, name: &str, depth: u8) -> Ty {
        if depth >= MAX_TYPE_DEPTH {
            return Ty::Unknown;
        }
        match pat.kind() {
            "identifier" => {
                if self.text(pat) == name {
                    ty.clone()
                } else {
                    Ty::Unknown
                }
            }
            "pattern_list" | "tuple_pattern" | "list_pattern" | "tuple" | "list" => {
                let mut c = pat.walk();
                for (i, ch) in pat.named_children(&mut c).enumerate() {
                    let sub_ty = ty.arg(i);
                    let hit = self.py_target_binding(ch, &sub_ty, name, depth + 1);
                    if !hit.is_unknown() {
                        return hit;
                    }
                }
                Ty::Unknown
            }
            _ => Ty::Unknown,
        }
    }

    fn ts_scope_binding(&self, n: Node<'a>, child: Node<'a>, name: &str, depth: u8) -> Lookup {
        if depth >= MAX_INFER_DEPTH {
            return Lookup::NotFound;
        }
        match n.kind() {
            "for_in_statement" => {
                if let (Some(left), Some(right)) = (
                    n.child_by_field_name("left"),
                    n.child_by_field_name("right"),
                ) && left.id() != child.id()
                    && right.id() != child.id()
                {
                    let matches = (left.kind() == "identifier" && self.text(left) == name)
                        || left.named_child(0).is_some_and(|x| self.text(x) == name);
                    if matches {
                        let is_of = {
                            let mut c = n.walk();
                            n.children(&mut c).any(|ch| self.text(ch) == "of")
                        };
                        if is_of {
                            let rty = self.ts_expr_type(right, depth + 1);
                            return Lookup::from_ty(apply_elem(self.lang, &rty));
                        }
                        return Lookup::Shadowed;
                    }
                }
                Lookup::NotFound
            }
            "for_statement" => {
                if let Some(init) = n.child_by_field_name("initializer")
                    && init.id() != child.id()
                {
                    return self.ts_stmt_binding(init, name, depth);
                }
                Lookup::NotFound
            }
            "catch_clause" => {
                if let Some(p) = n.child_by_field_name("parameter")
                    && p.id() != child.id()
                    && self.text(p) == name
                {
                    return Lookup::Shadowed;
                }
                Lookup::NotFound
            }
            "arrow_function" | "function_expression" => {
                if let Some(p) = n.child_by_field_name("parameter")
                    && p.id() != child.id()
                    && self.text(p) == name
                {
                    return Lookup::from_ty(self.ts_closure_arg_type(n, 0, depth + 1));
                }
                if let Some(ps) = n.child_by_field_name("parameters")
                    && ps.id() != child.id()
                {
                    match self.ts_param_list_binding(ps, name, depth) {
                        Lookup::Typed(ty) => return Lookup::Typed(ty),
                        Lookup::Shadowed => {
                            let mut c = ps.walk();
                            for (idx, p) in ps.named_children(&mut c).enumerate() {
                                let pat = p.child_by_field_name("pattern").unwrap_or(p);
                                if pat.kind() == "identifier" && self.text(pat) == name {
                                    return Lookup::from_ty(self.ts_closure_arg_type(
                                        n,
                                        idx,
                                        depth + 1,
                                    ));
                                }
                            }
                            return Lookup::Shadowed;
                        }
                        Lookup::NotFound => {}
                    }
                }
                Lookup::NotFound
            }
            "method_definition" | "function_declaration" => {
                if let Some(ps) = n.child_by_field_name("parameters")
                    && ps.id() != child.id()
                {
                    return self.ts_param_list_binding(ps, name, depth);
                }
                Lookup::NotFound
            }
            _ => Lookup::NotFound,
        }
    }

    fn ts_closure_arg_type(&self, func: Node<'a>, param_idx: usize, depth: u8) -> Ty {
        if depth >= MAX_INFER_DEPTH {
            return Ty::Unknown;
        }
        let Some(args) = func.parent().filter(|p| p.kind() == "arguments") else {
            return Ty::Unknown;
        };
        let mut c = args.walk();
        let arg_pos = args
            .named_children(&mut c)
            .position(|a| a.id() == func.id());
        let Some(arg_pos) = arg_pos else {
            return Ty::Unknown;
        };
        let Some(call) = args.parent().filter(|p| p.kind() == "call_expression") else {
            return Ty::Unknown;
        };
        let Some(callee) = call
            .child_by_field_name("function")
            .filter(|f| f.kind() == "member_expression")
        else {
            return Ty::Unknown;
        };
        let (Some(obj), Some(prop)) = (
            callee.child_by_field_name("object"),
            callee.child_by_field_name("property"),
        ) else {
            return Ty::Unknown;
        };
        if js_closure_param(self.text(prop), arg_pos, param_idx).is_none() {
            return Ty::Unknown;
        }
        let oty = self.ts_expr_type(obj, depth + 1);
        apply_elem(self.lang, &oty)
    }

    fn ts_param_list_binding(&self, ps: Node<'a>, name: &str, depth: u8) -> Lookup {
        let mut c = ps.walk();
        for p in ps.named_children(&mut c) {
            let pat = p.child_by_field_name("pattern").unwrap_or(p);
            if pat.kind() == "identifier" && self.text(pat) == name {
                if let Some(ty) = p.child_by_field_name("type") {
                    let parsed = self.parse_ts_type(ty, 0);
                    if !parsed.is_unknown() {
                        return Lookup::Typed(parsed);
                    }
                }
                if let Some(val) = p
                    .child_by_field_name("value")
                    .filter(|v| !matches!(v.kind(), "null" | "undefined"))
                {
                    return Lookup::from_ty(self.ts_expr_type(val, depth + 1));
                }
                return Lookup::Shadowed;
            }
        }
        Lookup::NotFound
    }

    fn ts_stmt_binding(&self, stmt: Node<'a>, name: &str, depth: u8) -> Lookup {
        let inner = if stmt.kind() == "export_statement" {
            stmt.child_by_field_name("declaration").unwrap_or(stmt)
        } else {
            stmt
        };
        match inner.kind() {
            "lexical_declaration" | "variable_declaration" => {
                let mut c = inner.walk();
                for decl in inner.named_children(&mut c) {
                    if decl.kind() != "variable_declarator" {
                        continue;
                    }
                    let Some(nm) = decl.child_by_field_name("name") else {
                        continue;
                    };
                    if nm.kind() != "identifier" || self.text(nm) != name {
                        continue;
                    }
                    if let Some(ty) = decl.child_by_field_name("type") {
                        let parsed = self.parse_ts_type(ty, 0);
                        if !parsed.is_unknown() {
                            return Lookup::Typed(parsed);
                        }
                    }
                    if let Some(val) = decl
                        .child_by_field_name("value")
                        .filter(|v| !matches!(v.kind(), "null" | "undefined"))
                    {
                        return Lookup::from_ty(self.ts_expr_type(val, depth + 1));
                    }
                    return Lookup::Shadowed;
                }
                Lookup::NotFound
            }
            "expression_statement" => {
                if let Some(assign) = inner
                    .named_child(0)
                    .filter(|a| a.kind() == "assignment_expression")
                    && let (Some(left), Some(right)) = (
                        assign.child_by_field_name("left"),
                        assign.child_by_field_name("right"),
                    )
                    && left.kind() == "identifier"
                    && self.text(left) == name
                {
                    if matches!(right.kind(), "null" | "undefined") {
                        return Lookup::NotFound;
                    }
                    return Lookup::from_ty(self.ts_expr_type(right, depth + 1));
                }
                Lookup::NotFound
            }
            _ => Lookup::NotFound,
        }
    }
}

fn substitute_self(ty: Ty, owner: &str, depth: u8) -> Ty {
    if depth >= MAX_TYPE_DEPTH {
        return Ty::Unknown;
    }
    match ty {
        Ty::Named { name, args } => {
            let name = if name == "Self" {
                owner.to_string()
            } else {
                name
            };
            let args = args
                .into_iter()
                .map(|a| substitute_self(a, owner, depth + 1))
                .collect();
            Ty::Named { name, args }
        }
        Ty::Tuple(elems) => Ty::Tuple(
            elems
                .into_iter()
                .map(|a| substitute_self(a, owner, depth + 1))
                .collect(),
        ),
        Ty::Union(items) => Ty::Union(
            items
                .into_iter()
                .map(|a| substitute_self(a, owner, depth + 1))
                .collect(),
        ),
        Ty::Unknown => Ty::Unknown,
    }
}
