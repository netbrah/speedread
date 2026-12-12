//! On-the-fly single-file import resolution for `trace`.
//!
//! Parses import statements from an already-parsed `tree_sitter::Tree`,
//! resolves specifiers lazily via bounded upward manifest discovery and
//! direct `fs::metadata` probes, and caches only compact manifest metadata
//! in `Engine` keyed by canonical path and file stamp.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::Value;
use tree_sitter::{Node, Tree};

use crate::engine::Engine;
use crate::lang::LangId;
use crate::outline::{self, Kind};
use crate::source::Stamp;

/// Ceiling for cached manifest entries in `Engine` (strictly under 256 KiB).
pub const MANIFEST_CACHE_BYTES: usize = 240 * 1024;

const MAX_MANIFEST_FILE_BYTES: u64 = 128 * 1024;
const MAX_TSCONFIG_EXTENDS_DEPTH: usize = 8;
const MAX_TSCONFIG_VISITS: usize = 32;
const MAX_SPEC_RESOLVE_DEPTH: usize = 4;
const MAX_UPWARD_HOPS: usize = 64;
const MAX_BARREL_DEPTH: usize = 4;
const MAX_BARREL_FANOUT: usize = 16;
const MAX_WORKSPACE_GLOB_DEPTH: usize = 4;
const MAX_WORKSPACE_PACKAGES: usize = 512;
const MAX_VISITED_DIRS: usize = 512;
const MAX_AST_NODES: usize = 4096;

const JS_TS_EXTS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".d.ts", ".d.mts", ".d.cts",
];
const EXPORT_CONDITIONS: &[&str] = &[
    "node", "import", "module", "default", "require", "bun", "browser", "types",
];
const BUILT_TO_SOURCE_CONDITIONS: &[&str] =
    &["node", "import", "module", "default", "require", "types"];

const PYTHON_KNOWN_EXTERNALS: &[&str] = &[
    "abc",
    "aiohttp",
    "argparse",
    "array",
    "ast",
    "asyncio",
    "atexit",
    "base64",
    "binascii",
    "bisect",
    "boto3",
    "builtins",
    "bz2",
    "calendar",
    "click",
    "cmath",
    "codecs",
    "collections",
    "concurrent",
    "configparser",
    "contextlib",
    "contextvars",
    "copy",
    "csv",
    "ctypes",
    "dataclasses",
    "datetime",
    "decimal",
    "difflib",
    "dis",
    "django",
    "doctest",
    "email",
    "enum",
    "errno",
    "fastapi",
    "faulthandler",
    "fcntl",
    "filecmp",
    "fileinput",
    "flask",
    "fnmatch",
    "fractions",
    "ftplib",
    "functools",
    "gc",
    "getopt",
    "getpass",
    "gettext",
    "glob",
    "graphlib",
    "gzip",
    "hashlib",
    "heapq",
    "hmac",
    "html",
    "http",
    "httpx",
    "imaplib",
    "importlib",
    "inspect",
    "io",
    "ipaddress",
    "itertools",
    "json",
    "keyword",
    "linecache",
    "locale",
    "logging",
    "lzma",
    "marshal",
    "math",
    "mimetypes",
    "mmap",
    "multiprocessing",
    "netrc",
    "numbers",
    "numpy",
    "operator",
    "optparse",
    "os",
    "pandas",
    "pathlib",
    "pdb",
    "pickle",
    "pkgutil",
    "platform",
    "plistlib",
    "poplib",
    "posix",
    "posixpath",
    "pprint",
    "profile",
    "pstats",
    "pty",
    "pwd",
    "py_compile",
    "pydantic",
    "pydoc",
    "pytest",
    "queue",
    "quopri",
    "random",
    "re",
    "readline",
    "reprlib",
    "requests",
    "resource",
    "rich",
    "rlcompleter",
    "runpy",
    "sched",
    "scipy",
    "secrets",
    "select",
    "selectors",
    "shelve",
    "shlex",
    "shutil",
    "signal",
    "site",
    "smtplib",
    "socket",
    "socketserver",
    "sqlalchemy",
    "sqlite3",
    "ssl",
    "stat",
    "statistics",
    "string",
    "stringprep",
    "struct",
    "subprocess",
    "sys",
    "sysconfig",
    "syslog",
    "tarfile",
    "tempfile",
    "termios",
    "test",
    "textwrap",
    "threading",
    "time",
    "timeit",
    "tkinter",
    "token",
    "tokenize",
    "toml",
    "tomllib",
    "trace",
    "traceback",
    "tracemalloc",
    "tty",
    "turtle",
    "typer",
    "types",
    "typing",
    "unicodedata",
    "unittest",
    "urllib",
    "uuid",
    "venv",
    "warnings",
    "wave",
    "weakref",
    "webbrowser",
    "wsgiref",
    "xml",
    "xmlrpc",
    "yaml",
    "zipapp",
    "zipfile",
    "zipimport",
    "zlib",
    "zoneinfo",
];

const RUST_KNOWN_EXTERNALS: &[&str] = &[
    "actix_web",
    "anyhow",
    "axum",
    "bytes",
    "chrono",
    "clap",
    "criterion",
    "diesel",
    "env_logger",
    "futures",
    "hyper",
    "itertools",
    "libc",
    "log",
    "nix",
    "nom",
    "parking_lot",
    "proc_macro2",
    "proptest",
    "quote",
    "rand",
    "rayon",
    "regex",
    "reqwest",
    "serde",
    "serde_json",
    "sqlx",
    "syn",
    "tempfile",
    "thiserror",
    "tokio",
    "tracing",
    "uuid",
    "winapi",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ManifestKey {
    TsConfig(PathBuf, Stamp),
    PackageJson(PathBuf, Stamp),
    WorkspacePackages(PathBuf, Option<Stamp>, Option<Stamp>),
    GoMod(PathBuf, Stamp),
    CargoWorkspace(PathBuf, Stamp, Option<(PathBuf, Stamp)>),
}

type PathsEntry = (String, Vec<String>);
type BarrelMemo = HashMap<(PathBuf, String), Option<(PathBuf, Option<String>)>>;

#[derive(Clone, Debug)]
pub(crate) enum ManifestEntry {
    TsConfig(RawTsConfig),
    PackageJson(Box<PackageManifest>),
    WorkspacePackages(WorkspacePackages),
    GoMod(GoMod),
    CargoWorkspace(CargoWorkspace),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RawTsConfig {
    extends: Vec<String>,
    base_url: Option<String>,
    paths: Option<Vec<PathsEntry>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PackageManifest {
    name: Option<String>,
    dir: PathBuf,
    exports: Option<Value>,
    imports: Option<Value>,
    main: Option<String>,
    module: Option<String>,
    types: Option<String>,
    workspaces: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct WorkspacePackages {
    by_name: HashMap<String, PathBuf>,
}

#[derive(Clone, Debug)]
pub(crate) struct GoMod {
    dir: PathBuf,
    module_path: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CargoWorkspace {
    crates: HashMap<String, PathBuf>,
    deps: HashSet<String>,
}

impl ManifestEntry {
    fn heap_bytes(&self) -> usize {
        match self {
            ManifestEntry::TsConfig(c) => {
                let mut n = 96usize;
                for s in &c.extends {
                    n += s.len() + 24;
                }
                if let Some(b) = &c.base_url {
                    n += b.len() + 24;
                }
                if let Some(ps) = &c.paths {
                    for (k, vs) in ps {
                        n += k.len() + 48;
                        for v in vs {
                            n += v.len() + 24;
                        }
                    }
                }
                n
            }
            ManifestEntry::PackageJson(p) => {
                let mut n = 160 + p.dir.as_os_str().len();
                for s in [&p.name, &p.main, &p.module, &p.types]
                    .into_iter()
                    .flatten()
                {
                    n += s.len() + 24;
                }
                for w in &p.workspaces {
                    n += w.len() + 24;
                }
                if let Some(v) = &p.exports {
                    n += json_value_bytes(v, 0);
                }
                if let Some(v) = &p.imports {
                    n += json_value_bytes(v, 0);
                }
                n
            }
            ManifestEntry::WorkspacePackages(w) => {
                let mut n = 64usize;
                for (k, p) in &w.by_name {
                    n += k.len() + p.as_os_str().len() + 64;
                }
                n
            }
            ManifestEntry::GoMod(g) => 64 + g.dir.as_os_str().len() + g.module_path.len(),
            ManifestEntry::CargoWorkspace(c) => {
                let mut n = 64usize;
                for (k, p) in &c.crates {
                    n += k.len() + p.as_os_str().len() + 64;
                }
                for d in &c.deps {
                    n += d.len() + 32;
                }
                n
            }
        }
    }
}

fn json_value_bytes(v: &Value, depth: usize) -> usize {
    if depth >= 12 {
        return 32;
    }
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => 24,
        Value::String(s) => 24 + s.len(),
        Value::Array(a) => {
            24 + a
                .iter()
                .map(|x| json_value_bytes(x, depth + 1))
                .sum::<usize>()
        }
        Value::Object(o) => {
            48 + o
                .iter()
                .map(|(k, x)| 32 + k.len() + json_value_bytes(x, depth + 1))
                .sum::<usize>()
        }
    }
}

/// Attribution outcome for a call or reference resolved against file imports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportMatch {
    /// Unqualified symbol imported from a resolved workspace file.
    Symbol {
        path: PathBuf,
        symbol: Option<String>,
    },
    /// Qualified call through a workspace module/namespace resolving to a file.
    ModuleFile {
        path: PathBuf,
        symbol: Option<String>,
    },
    /// Qualified call through a workspace package/module directory.
    ModuleDir(PathBuf),
    /// Qualified call on an imported type/value symbol from a workspace file.
    OwnerFile { path: PathBuf, owner: String },
    /// Unqualified Go call in a file with resolved dot-imports.
    DotDirs(Vec<PathBuf>),
    /// Explicitly external stdlib, runtime builtin, or third-party dependency.
    External,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ResolvedTarget {
    File(PathBuf),
    Dir(PathBuf),
    External,
    Unresolved,
}

#[derive(Clone, Debug)]
enum JsImportKind {
    Named(String),
    Default,
    Namespace,
    DefaultOrNamespace,
}

#[derive(Clone, Debug)]
struct JsBinding {
    spec: String,
    kind: JsImportKind,
}

#[derive(Clone, Debug)]
enum PyBinding {
    Module {
        module: String,
    },
    From {
        dots: usize,
        module: String,
        name: String,
    },
}

#[derive(Clone, Debug)]
struct RustBinding {
    segs: Vec<String>,
    leading_colon: bool,
    scope_start: usize,
    scope_end: usize,
    mod_depth: usize,
}

#[derive(Clone, Debug)]
struct RustInlineMod {
    name: String,
    depth: usize,
    start: usize,
    end: usize,
}

#[derive(Clone, Debug)]
enum RawBindings {
    JsTs {
        by_local: HashMap<String, Vec<JsBinding>>,
    },
    Python {
        by_local: HashMap<String, Vec<PyBinding>>,
        dotted_modules: HashSet<String>,
        has_wildcard: bool,
    },
    Go {
        by_local: HashMap<String, String>,
        dot_imports: Vec<String>,
    },
    Rust {
        by_local: HashMap<String, Vec<RustBinding>>,
        inline_mods: Vec<RustInlineMod>,
        has_root_wildcard: bool,
    },
}

/// Per-file syntactic imports with lazy resolution and request-local memoization.
pub struct FileImports {
    lang: LangId,
    raw: RawBindings,
    spec_memo: HashMap<String, ResolvedTarget>,
    barrel_memo: BarrelMemo,
    py_roots: Option<Vec<PathBuf>>,
    go_mod: Option<Option<GoMod>>,
    ts_cfg: Option<EffectiveTsConfig>,
}

/// Site context for resolving a qualified call or member access against file imports.
#[derive(Clone, Copy, Debug)]
pub struct QualifiedSite<'a> {
    pub chain_segs: &'a [&'a str],
    pub member: &'a str,
    pub pos: usize,
    pub is_path: bool,
    pub competing: bool,
}

impl FileImports {
    /// Whether `lang` supports on-the-fly single-file import resolution.
    pub fn supported(lang: LangId) -> bool {
        matches!(
            lang,
            LangId::JavaScript
                | LangId::TypeScript
                | LangId::Tsx
                | LangId::Python
                | LangId::Go
                | LangId::Rust
        )
    }

    /// Extract syntactic import bindings from an already-parsed `tree_sitter::Tree`.
    pub fn parse(lang: LangId, tree: &Tree, data: &[u8]) -> Option<Self> {
        if !Self::supported(lang) {
            return None;
        }
        let raw = match lang {
            LangId::JavaScript | LangId::TypeScript | LangId::Tsx => {
                extract_js_ts_imports(tree, data)
            }
            LangId::Python => extract_python_imports(tree, data),
            LangId::Go => extract_go_imports(tree, data),
            LangId::Rust => extract_rust_imports(tree, data),
            _ => return None,
        };
        Some(Self {
            lang,
            raw,
            spec_memo: HashMap::new(),
            barrel_memo: HashMap::new(),
            py_roots: None,
            go_mod: None,
            ts_cfg: None,
        })
    }

    /// Resolve an unqualified symbol reference or call `name` at byte offset `pos`.
    pub fn resolve_unqualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        name: &str,
        pos: usize,
        competing: bool,
    ) -> Option<ImportMatch> {
        match self.lang {
            LangId::JavaScript | LangId::TypeScript | LangId::Tsx => {
                let bindings = match &self.raw {
                    RawBindings::JsTs { by_local } => by_local.get(name)?.clone(),
                    _ => return None,
                };
                self.resolve_js_unqualified(e, from_file, &bindings, competing)
            }
            LangId::Python => {
                let bindings = match &self.raw {
                    RawBindings::Python { by_local, .. } => by_local.get(name)?.clone(),
                    _ => return None,
                };
                self.resolve_py_unqualified(e, from_file, &bindings, competing)
            }
            LangId::Go => {
                if !competing {
                    return None;
                }
                let dots = match &self.raw {
                    RawBindings::Go { dot_imports, .. } if !dot_imports.is_empty() => {
                        dot_imports.clone()
                    }
                    _ => return None,
                };
                let mut dirs = Vec::new();
                for imp in dots {
                    if let ResolvedTarget::Dir(d) = self.resolve_go_import(e, from_file, &imp)
                        && !dirs.contains(&d)
                    {
                        dirs.push(d);
                    }
                }
                (!dirs.is_empty()).then_some(ImportMatch::DotDirs(dirs))
            }
            LangId::Rust => {
                let binding = self.rust_binding_at(name, pos)?;
                self.resolve_rust_unqualified(e, from_file, &binding, competing)
            }
            _ => None,
        }
    }

    /// Resolve a qualified call or reference described by `site`.
    pub fn resolve_qualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        site: QualifiedSite<'_>,
    ) -> Option<ImportMatch> {
        let root = *site.chain_segs.first()?;
        if root.is_empty() {
            return None;
        }
        match self.lang {
            LangId::JavaScript | LangId::TypeScript | LangId::Tsx => {
                let bindings = match &self.raw {
                    RawBindings::JsTs { by_local } => by_local.get(root)?.clone(),
                    _ => return None,
                };
                self.resolve_js_qualified(e, from_file, &bindings, site)
            }
            LangId::Python => self.resolve_py_qualified(e, from_file, site),
            LangId::Go => {
                if site.chain_segs.len() != 1 {
                    return None;
                }
                let imp = match &self.raw {
                    RawBindings::Go { by_local, .. } => by_local.get(root)?.clone(),
                    _ => return None,
                };
                match self.resolve_go_import(e, from_file, &imp) {
                    ResolvedTarget::External => Some(ImportMatch::External),
                    ResolvedTarget::Dir(d) if site.competing => Some(ImportMatch::ModuleDir(d)),
                    _ => None,
                }
            }
            LangId::Rust => self.resolve_rust_qualified(e, from_file, site),
            _ => None,
        }
    }
}

/// Strip JSONC comments (`//`, `/* ... */`) and trailing commas while preserving strings.
pub fn strip_jsonc(text: &str) -> String {
    let no_comments = scan_jsonc(text, true);
    scan_jsonc(&no_comments, false)
}

fn scan_jsonc(text: &str, strip_comments: bool) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let s = i;
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' {
                        i = (i + 2).min(b.len());
                    } else {
                        i += 1;
                    }
                }
                if i < b.len() {
                    i += 1;
                }
                out.push_str(&text[s..i]);
            }
            b'/' if strip_comments && b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if strip_comments && b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < b.len() { i + 2 } else { b.len() };
            }
            b',' if !strip_comments => {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if !matches!(b.get(j), Some(b'}' | b']')) {
                    out.push(',');
                }
                i += 1;
            }
            _ => {
                let s = i;
                i += 1;
                while i < b.len() && !matches!(b[i], b'"' | b'/' | b',') {
                    i += 1;
                }
                out.push_str(&text[s..i]);
            }
        }
    }
    out
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut prefix: Option<OsString> = None;
    let mut has_root = false;
    let mut parts: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => prefix = Some(p.as_os_str().to_os_string()),
            Component::RootDir => {
                has_root = true;
                parts.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::ParentDir) | None if !has_root => {
                    parts.push(Component::ParentDir);
                }
                _ => {}
            },
            Component::Normal(_) => parts.push(comp),
        }
    }
    let mut out = PathBuf::new();
    if let Some(p) = prefix {
        out.push(p);
    }
    if has_root {
        out.push(Component::RootDir.as_os_str());
    }
    for p in parts {
        out.push(p.as_os_str());
    }
    out
}

fn canon_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| normalize_path(path))
}

fn allowed_file_stamp(e: &Engine, path: &Path) -> Option<(PathBuf, Stamp)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_FILE_BYTES {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    if !e.ws.allowed(&canon) {
        return None;
    }
    Some((canon, Stamp::of(&meta)))
}

fn allowed_file(e: &Engine, path: &Path) -> Option<PathBuf> {
    if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    e.ws.allowed(&canon).then_some(canon)
}

fn allowed_dir(e: &Engine, path: &Path) -> Option<PathBuf> {
    if !fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    e.ws.allowed(&canon).then_some(canon)
}

fn node_text<'a>(n: Node<'_>, data: &'a [u8]) -> &'a str {
    data.get(n.start_byte()..n.end_byte())
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("")
}

fn unquote_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"')
            || (first == b'\'' && last == b'\'')
            || (first == b'`' && last == b'`')
        {
            return Some(trimmed[1..trimmed.len() - 1].to_string());
        }
    }
    None
}

fn is_js_declaration_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts")
}

fn append_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn probe_js_ts_file(e: &Engine, base: &Path) -> Option<PathBuf> {
    let norm = normalize_path(base);
    let name = norm
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();

    for (ext, remaps) in [
        (".js", &[".ts", ".tsx", ".js", ".d.ts"][..]),
        (".jsx", &[".tsx", ".jsx"][..]),
        (".mjs", &[".mts", ".mjs"][..]),
        (".cjs", &[".cts", ".cjs"][..]),
    ] {
        if let Some(stem_name) = name.strip_suffix(ext) {
            let parent = norm.parent().unwrap_or(Path::new(""));
            let stem_path = parent.join(stem_name);
            for remap in remaps {
                let cand = append_suffix(&stem_path, remap);
                if let Some(canon) = allowed_file(e, &cand) {
                    return Some(canon);
                }
            }
            return None;
        }
    }

    if let Some(canon) = allowed_file(e, &norm) {
        return Some(canon);
    }

    for ext in JS_TS_EXTS {
        let cand = append_suffix(&norm, ext);
        if let Some(canon) = allowed_file(e, &cand) {
            return Some(canon);
        }
    }

    if allowed_dir(e, &norm).is_some() {
        let idx = norm.join("index");
        for ext in JS_TS_EXTS {
            let cand = append_suffix(&idx, ext);
            if let Some(canon) = allowed_file(e, &cand) {
                return Some(canon);
            }
        }
    }
    None
}

fn bare_package_name_len(spec: &str) -> Option<usize> {
    if spec.is_empty() || spec.starts_with('.') || spec.starts_with('/') || spec.starts_with('#') {
        return None;
    }
    let mut parts = spec.split('/');
    let first = parts.next()?;
    if first.starts_with('@') {
        let second = parts.next()?;
        Some(first.len() + 1 + second.len())
    } else {
        Some(first.len())
    }
}

fn split_bare_specifier(spec: &str) -> Option<(&str, &str)> {
    let n = bare_package_name_len(spec)?;
    Some((&spec[..n], &spec[n..]))
}

fn is_valid_npm_segment(seg: &str) -> bool {
    let mut bytes = seg.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !matches!(first, b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

fn is_valid_npm_package_name(pkg_name: &str) -> bool {
    if let Some(rest) = pkg_name.strip_prefix('@') {
        let Some((scope, name)) = rest.split_once('/') else {
            return false;
        };
        is_valid_npm_segment(scope) && is_valid_npm_segment(name)
    } else {
        is_valid_npm_segment(pkg_name)
    }
}

#[derive(Clone, Debug, Default)]
struct EffectiveTsConfig {
    base_url_dir: Option<PathBuf>,
    paths_base: Option<PathBuf>,
    paths: Vec<PathsEntry>,
}

impl EffectiveTsConfig {
    fn is_empty(&self) -> bool {
        self.base_url_dir.is_none() && self.paths.is_empty()
    }

    fn path_candidates(&self, spec: &str) -> Vec<PathBuf> {
        let Some(base) = &self.paths_base else {
            return Vec::new();
        };
        if let Some((_, targets)) = self.paths.iter().find(|(k, _)| k == spec) {
            return targets
                .iter()
                .map(|t| normalize_path(&base.join(t)))
                .collect();
        }
        let mut best: Option<(usize, &str, &Vec<String>)> = None;
        for (k, targets) in &self.paths {
            let Some(star) = k.find('*') else { continue };
            let (pre, post) = (&k[..star], &k[star + 1..]);
            if spec.len() >= pre.len() + post.len()
                && spec.starts_with(pre)
                && spec.ends_with(post)
                && best.is_none_or(|(len, _, _)| pre.len() > len)
            {
                best = Some((
                    pre.len(),
                    &spec[pre.len()..spec.len() - post.len()],
                    targets,
                ));
            }
        }
        best.map(|(_, mid, targets)| {
            targets
                .iter()
                .map(|t| normalize_path(&base.join(t.replace('*', mid))))
                .collect()
        })
        .unwrap_or_default()
    }
}

fn load_raw_tsconfig(e: &Engine, path: &Path) -> Option<(PathBuf, RawTsConfig)> {
    let (canon, stamp) = allowed_file_stamp(e, path)?;
    let key = ManifestKey::TsConfig(canon.clone(), stamp);
    if let Some(entry) = e.manifest_get(&key)
        && let ManifestEntry::TsConfig(cfg) = entry.as_ref()
    {
        return Some((canon, cfg.clone()));
    }
    let text = fs::read_to_string(&canon).ok()?;
    let val: Value = serde_json::from_str(&strip_jsonc(&text)).ok()?;
    let extends = match val.get("extends") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    let co = val.get("compilerOptions");
    let base_url = co
        .and_then(|c| c.get("baseUrl"))
        .and_then(|b| b.as_str())
        .map(str::to_string);
    let paths = co
        .and_then(|c| c.get("paths"))
        .and_then(|p| p.as_object())
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    let targets = v
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    (k.clone(), targets)
                })
                .collect()
        });
    let raw = RawTsConfig {
        extends,
        base_url,
        paths,
    };
    let entry = Arc::new(ManifestEntry::TsConfig(raw.clone()));
    let cost = entry.heap_bytes();
    e.manifest_insert(key, entry, cost);
    Some((canon, raw))
}

fn resolve_extends_target(e: &Engine, from_dir: &Path, spec: &str) -> Option<PathBuf> {
    if !(spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == "..") {
        return None;
    }
    let cand = normalize_path(&from_dir.join(spec));
    if let Some(canon) = allowed_file(e, &cand) {
        return Some(canon);
    }
    if !spec.ends_with(".json") {
        let with_json = append_suffix(&cand, ".json");
        if let Some(canon) = allowed_file(e, &with_json) {
            return Some(canon);
        }
    }
    allowed_file(e, &cand.join("tsconfig.json"))
}

fn effective_tsconfig(
    e: &Engine,
    path: &Path,
    depth: usize,
    visits: &mut usize,
    visiting: &mut HashSet<PathBuf>,
) -> EffectiveTsConfig {
    if depth >= MAX_TSCONFIG_EXTENDS_DEPTH || *visits >= MAX_TSCONFIG_VISITS || e.limits.expired() {
        return EffectiveTsConfig::default();
    }
    *visits += 1;
    let Some((canon, raw)) = load_raw_tsconfig(e, path) else {
        return EffectiveTsConfig::default();
    };
    if !visiting.insert(canon.clone()) {
        return EffectiveTsConfig::default();
    }
    let dir = canon.parent().unwrap_or(Path::new("")).to_path_buf();
    let mut base_url_dir: Option<PathBuf> = None;
    let mut paths_decl: Option<(PathBuf, Vec<PathsEntry>)> = None;

    for ext in &raw.extends {
        if let Some(target) = resolve_extends_target(e, &dir, ext) {
            let parent_eff = effective_tsconfig(e, &target, depth + 1, visits, visiting);
            if parent_eff.base_url_dir.is_some() {
                base_url_dir = parent_eff.base_url_dir;
            }
            if !parent_eff.paths.is_empty() {
                paths_decl = Some((
                    parent_eff.paths_base.unwrap_or_else(|| dir.clone()),
                    parent_eff.paths,
                ));
            }
        }
    }

    if let Some(b) = &raw.base_url {
        base_url_dir = Some(normalize_path(&dir.join(b)));
    }
    if let Some(ps) = raw.paths {
        paths_decl = Some((dir, ps));
    }

    visiting.remove(&canon);

    let (paths_base, paths) = match paths_decl {
        Some((decl_dir, ps)) => (Some(base_url_dir.clone().unwrap_or(decl_dir)), ps),
        None => (None, Vec::new()),
    };
    EffectiveTsConfig {
        base_url_dir,
        paths_base,
        paths,
    }
}

fn discover_tsconfig(e: &Engine, from_file: &Path) -> EffectiveTsConfig {
    let stop_root = canon_or_self(&e.ws.lookup_root(from_file));
    let mut cur = from_file.parent().map(canon_or_self);
    let mut hops = 0usize;
    while let Some(dir) = cur {
        if !e.ws.allowed(&dir) {
            break;
        }
        for name in ["tsconfig.json", "jsconfig.json"] {
            let cand = dir.join(name);
            if allowed_file(e, &cand).is_some() {
                let mut visits = 0usize;
                let mut visiting = HashSet::new();
                let eff = effective_tsconfig(e, &cand, 0, &mut visits, &mut visiting);
                if !eff.is_empty() {
                    return eff;
                }
            }
        }
        if dir == stop_root || hops >= MAX_UPWARD_HOPS {
            break;
        }
        hops += 1;
        cur = dir.parent().map(Path::to_path_buf);
    }
    EffectiveTsConfig::default()
}

fn load_package_manifest(e: &Engine, pkg_json: &Path) -> Option<PackageManifest> {
    let (canon, stamp) = allowed_file_stamp(e, pkg_json)?;
    let key = ManifestKey::PackageJson(canon.clone(), stamp);
    if let Some(entry) = e.manifest_get(&key)
        && let ManifestEntry::PackageJson(pkg) = entry.as_ref()
    {
        return Some((**pkg).clone());
    }
    let text = fs::read_to_string(&canon).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let dir = canon.parent().unwrap_or(Path::new("")).to_path_buf();
    let workspaces = match val.get("workspaces") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(Value::Object(obj)) => obj
            .get("packages")
            .and_then(|p| p.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let manifest = PackageManifest {
        name: val.get("name").and_then(|v| v.as_str()).map(str::to_string),
        dir,
        exports: val.get("exports").cloned(),
        imports: val.get("imports").cloned(),
        main: val.get("main").and_then(|v| v.as_str()).map(str::to_string),
        module: val
            .get("module")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        types: val
            .get("types")
            .or_else(|| val.get("typings"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        workspaces,
    };
    let entry = Arc::new(ManifestEntry::PackageJson(Box::new(manifest.clone())));
    let cost = entry.heap_bytes();
    e.manifest_insert(key, entry, cost);
    Some(manifest)
}

fn nearest_package_manifest(e: &Engine, from_file: &Path) -> Option<PackageManifest> {
    let stop_root = canon_or_self(&e.ws.lookup_root(from_file));
    let mut cur = from_file.parent().map(canon_or_self);
    let mut hops = 0usize;
    while let Some(dir) = cur {
        if !e.ws.allowed(&dir) {
            break;
        }
        let cand = dir.join("package.json");
        if let Some(pkg) = load_package_manifest(e, &cand) {
            return Some(pkg);
        }
        if dir == stop_root || hops >= MAX_UPWARD_HOPS {
            break;
        }
        hops += 1;
        cur = dir.parent().map(Path::to_path_buf);
    }
    None
}

fn parse_pnpm_workspace_yaml(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_packages = false;
    let mut packages_indent = 0usize;
    for line in text.lines() {
        let stripped = strip_yaml_comment(line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        if !in_packages {
            if let Some(rest) = trimmed.strip_prefix("packages:") {
                in_packages = true;
                packages_indent = indent;
                let rest = rest.trim();
                if let Some(inner) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                    for part in inner.split(',') {
                        let pat = part.trim().trim_matches(|c| c == '\'' || c == '"');
                        if !pat.is_empty() {
                            out.push(pat.to_string());
                        }
                    }
                    in_packages = false;
                }
            }
            continue;
        }
        if indent <= packages_indent && !trimmed.starts_with('-') {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            let pat = rest.trim().trim_matches(|c| c == '\'' || c == '"');
            if !pat.is_empty() {
                out.push(pat.to_string());
            }
        }
    }
    out
}

fn strip_yaml_comment(line: &str) -> &str {
    let b = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (i, &ch) in b.iter().enumerate() {
        match ch {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
    }
    line
}

struct ExpandCtx<'a> {
    e: &'a Engine,
    root: &'a Path,
    neg_set: Option<&'a GlobSet>,
    visited_dirs: usize,
    out: Vec<String>,
}

impl ExpandCtx<'_> {
    fn is_negated(&self, rel: &str) -> bool {
        !rel.is_empty()
            && self
                .neg_set
                .is_some_and(|ns| ns.is_match(rel) || ns.is_match(format!("{rel}/")))
    }

    fn at_limit(&self) -> bool {
        self.out.len() >= MAX_WORKSPACE_PACKAGES
            || self.visited_dirs >= MAX_VISITED_DIRS
            || self.e.limits.expired()
    }
}

fn skip_workspace_dir_name(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "target" | "dist" | "build" | ".git")
}

fn sanitize_pattern_segments(raw: &str) -> Option<Vec<&str>> {
    let mut trimmed = raw.trim().trim_end_matches('/');
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in trimmed.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." {
            return None;
        }
        if seg == "**" && segs.last() == Some(&"**") {
            continue;
        }
        segs.push(seg);
    }
    (!segs.is_empty()).then_some(segs)
}

fn expand_dir_pattern(ctx: &mut ExpandCtx<'_>, rel: &str, segs: &[&str], depth: usize) {
    if ctx.at_limit() || depth > MAX_WORKSPACE_GLOB_DEPTH || ctx.is_negated(rel) {
        return;
    }
    let Some((seg, rest)) = segs.split_first() else {
        if !rel.is_empty() && allowed_dir(ctx.e, &ctx.root.join(rel)).is_some() {
            ctx.out.push(rel.to_string());
        }
        return;
    };
    if *seg == "**" {
        expand_dir_pattern(ctx, rel, rest, depth + 1);
        if ctx.at_limit() || depth >= MAX_WORKSPACE_GLOB_DEPTH {
            return;
        }
        let base = if rel.is_empty() {
            ctx.root.to_path_buf()
        } else {
            ctx.root.join(rel)
        };
        if allowed_dir(ctx.e, &base).is_none() {
            return;
        }
        ctx.visited_dirs += 1;
        let Ok(rd) = fs::read_dir(&base) else { return };
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|ent| ent.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|ent| ent.file_name().into_string().ok())
            .filter(|n| !skip_workspace_dir_name(n))
            .collect();
        names.sort();
        for n in names {
            if ctx.at_limit() {
                break;
            }
            let next_rel = if rel.is_empty() {
                n
            } else {
                format!("{rel}/{n}")
            };
            if ctx.is_negated(&next_rel) {
                continue;
            }
            expand_dir_pattern(ctx, &next_rel, segs, depth + 1);
        }
        return;
    }
    if !seg.contains(['*', '?', '[']) {
        let next_rel = if rel.is_empty() {
            (*seg).to_string()
        } else {
            format!("{rel}/{seg}")
        };
        if !ctx.is_negated(&next_rel) && allowed_dir(ctx.e, &ctx.root.join(&next_rel)).is_some() {
            expand_dir_pattern(ctx, &next_rel, rest, depth + 1);
        }
        return;
    }
    let Ok(matcher) = Glob::new(seg).map(|g| g.compile_matcher()) else {
        return;
    };
    let base = if rel.is_empty() {
        ctx.root.to_path_buf()
    } else {
        ctx.root.join(rel)
    };
    if allowed_dir(ctx.e, &base).is_none() {
        return;
    }
    ctx.visited_dirs += 1;
    let Ok(rd) = fs::read_dir(&base) else { return };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|ent| ent.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|ent| ent.file_name().into_string().ok())
        .filter(|n| !skip_workspace_dir_name(n))
        .collect();
    names.sort();
    for n in names {
        if ctx.at_limit() {
            break;
        }
        if matcher.is_match(&n) {
            let next_rel = if rel.is_empty() {
                n
            } else {
                format!("{rel}/{n}")
            };
            if ctx.is_negated(&next_rel) {
                continue;
            }
            expand_dir_pattern(ctx, &next_rel, rest, depth + 1);
        }
    }
}

fn is_js_workspace_root(e: &Engine, dir: &Path) -> bool {
    if allowed_file_stamp(e, &dir.join("pnpm-workspace.yaml")).is_some() {
        return true;
    }
    load_package_manifest(e, &dir.join("package.json"))
        .is_some_and(|pkg| !pkg.workspaces.is_empty())
}

fn find_js_workspace_root(e: &Engine, from_file: &Path) -> PathBuf {
    let lookup_root = canon_or_self(&e.ws.lookup_root(from_file));
    let mut cur = from_file.parent().map(canon_or_self);
    for _ in 0..32 {
        let Some(dir) = cur else { break };
        if dir == lookup_root || !e.ws.allowed(&dir) {
            break;
        }
        if is_js_workspace_root(e, &dir) {
            return dir;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
    let mut cur = Some(lookup_root.clone());
    for _ in 0..4 {
        let Some(dir) = cur else { break };
        if !e.ws.allowed(&dir) {
            break;
        }
        if is_js_workspace_root(e, &dir) {
            return dir;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
    lookup_root
}

fn load_workspace_packages(e: &Engine, from_file: &Path) -> WorkspacePackages {
    let root = find_js_workspace_root(e, from_file);
    if !e.ws.allowed(&root) {
        return WorkspacePackages::default();
    }
    let root_pkg_path = root.join("package.json");
    let pnpm_path = root.join("pnpm-workspace.yaml");
    let pkg_stamp = allowed_file_stamp(e, &root_pkg_path).map(|(_, s)| s);
    let pnpm_meta = allowed_file_stamp(e, &pnpm_path);
    let pnpm_stamp = pnpm_meta.as_ref().map(|(_, s)| *s);
    let key = ManifestKey::WorkspacePackages(root.clone(), pkg_stamp, pnpm_stamp);
    if let Some(entry) = e.manifest_get(&key)
        && let ManifestEntry::WorkspacePackages(ws) = entry.as_ref()
    {
        return ws.clone();
    }

    let mut patterns: Vec<String> = Vec::new();
    let mut by_name: HashMap<String, PathBuf> = HashMap::new();
    if let Some(root_pkg) = load_package_manifest(e, &root_pkg_path) {
        if let Some(name) = &root_pkg.name {
            by_name.insert(name.clone(), root_pkg.dir.clone());
        }
        patterns.extend(root_pkg.workspaces);
    }
    if let Some((pnpm_canon, _)) = pnpm_meta
        && let Ok(text) = fs::read_to_string(&pnpm_canon)
    {
        patterns.extend(parse_pnpm_workspace_yaml(&text));
    }

    let mut positives = Vec::new();
    let mut neg_builder = GlobSetBuilder::new();
    let mut has_neg = false;
    for raw in patterns {
        let p = raw.trim().trim_end_matches('/');
        if p.is_empty() {
            continue;
        }
        if let Some(neg) = p.strip_prefix('!') {
            let neg = neg.trim_start_matches("./");
            if let Ok(g) = Glob::new(neg) {
                neg_builder.add(g);
                has_neg = true;
            }
            if let Some(prefix) = neg.strip_suffix("/**")
                && let Ok(g) = Glob::new(prefix)
            {
                neg_builder.add(g);
                has_neg = true;
            }
        } else {
            positives.push(p.to_string());
        }
    }
    let neg_set = has_neg.then(|| neg_builder.build().ok()).flatten();

    let mut ctx = ExpandCtx {
        e,
        root: &root,
        neg_set: neg_set.as_ref(),
        visited_dirs: 0,
        out: Vec::new(),
    };
    for pat in &positives {
        if let Some(segs) = sanitize_pattern_segments(pat) {
            expand_dir_pattern(&mut ctx, "", &segs, 0);
        }
    }
    ctx.out.sort();
    ctx.out.dedup();
    for rel in ctx.out {
        let pkg_dir = root.join(&rel);
        if let Some(pkg) = load_package_manifest(e, &pkg_dir.join("package.json"))
            && let Some(name) = pkg.name
        {
            by_name.insert(name, pkg.dir);
        }
    }

    let ws = WorkspacePackages { by_name };
    let entry = Arc::new(ManifestEntry::WorkspacePackages(ws.clone()));
    let cost = entry.heap_bytes();
    e.manifest_insert(key, entry, cost);
    ws
}

fn pick_condition(v: &Value, depth: usize) -> Option<String> {
    if depth >= 8 {
        return None;
    }
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => arr.iter().find_map(|x| pick_condition(x, depth + 1)),
        Value::Object(obj) => EXPORT_CONDITIONS
            .iter()
            .find_map(|c| obj.get(*c).and_then(|x| pick_condition(x, depth + 1))),
        _ => None,
    }
}

fn pick_condition_prefer(v: &Value, cond: &str, depth: usize) -> Option<String> {
    if depth >= 8 {
        return None;
    }
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => arr
            .iter()
            .find_map(|x| pick_condition_prefer(x, cond, depth + 1)),
        Value::Object(obj) => obj
            .get(cond)
            .and_then(|x| pick_condition_prefer(x, cond, depth + 1))
            .or_else(|| pick_condition(v, depth + 1)),
        _ => None,
    }
}

fn map_lookup_with<F>(map: &Value, key: &str, pick: F) -> Option<String>
where
    F: Fn(&Value) -> Option<String>,
{
    let obj = map.as_object()?;
    if let Some(v) = obj.get(key) {
        return pick(v);
    }
    let mut best: Option<(usize, String)> = None;
    for (k, v) in obj {
        let Some(star) = k.find('*') else { continue };
        let (pre, post) = (&k[..star], &k[star + 1..]);
        if key.len() >= pre.len() + post.len()
            && key.starts_with(pre)
            && key.ends_with(post)
            && best.as_ref().is_none_or(|(len, _)| pre.len() > *len)
            && let Some(t) = pick(v)
        {
            let mid = &key[pre.len()..key.len() - post.len()];
            best = Some((pre.len(), t.replace('*', mid)));
        }
    }
    if let Some((_, t)) = best {
        return Some(t);
    }
    obj.iter()
        .filter(|(k, _)| k.ends_with('/') && key.starts_with(k.as_str()))
        .max_by_key(|(k, _)| k.len())
        .and_then(|(k, v)| pick(v).map(|t| format!("{t}{}", &key[k.len()..])))
}

fn exports_lookup(exports: &Value, key: &str) -> Option<String> {
    match exports {
        Value::String(s) => (key == ".").then(|| s.clone()),
        Value::Object(o) if o.keys().all(|k| !k.starts_with('.')) => {
            (key == ".").then(|| pick_condition(exports, 0)).flatten()
        }
        _ => map_lookup_with(exports, key, |v| pick_condition(v, 0)),
    }
}

fn exports_lookup_with(exports: &Value, key: &str, cond: &str) -> Option<String> {
    match exports {
        Value::String(s) => (key == ".").then(|| s.clone()),
        Value::Object(o) if o.keys().all(|k| !k.starts_with('.')) => (key == ".")
            .then(|| pick_condition_prefer(exports, cond, 0))
            .flatten(),
        _ => map_lookup_with(exports, key, |v| pick_condition_prefer(v, cond, 0)),
    }
}

fn remap_built_target(e: &Engine, pkg_dir: &Path, raw_target: &str) -> Option<PathBuf> {
    let cleaned = raw_target.trim_start_matches("./");
    let stem = [".d.ts", ".d.mts", ".d.cts", ".js", ".mjs", ".cjs", ".jsx"]
        .iter()
        .find_map(|ext| cleaned.strip_suffix(ext))
        .unwrap_or(cleaned);
    let segs: Vec<&str> = stem.split('/').filter(|s| !s.is_empty()).collect();
    let mut cands: Vec<String> = Vec::new();
    if let Some(i) = segs.iter().position(|&s| s == "src") {
        cands.push(segs[i..].join("/"));
    } else if let Some(i) = segs
        .iter()
        .position(|&s| matches!(s, "dist" | "build" | "lib" | "out"))
    {
        let max_skip = segs.len().saturating_sub(i + 1).min(3);
        for skip in 0..max_skip {
            let mut parts = Vec::with_capacity(segs.len());
            parts.extend_from_slice(&segs[..i]);
            parts.push("src");
            parts.extend_from_slice(&segs[i + 1 + skip..]);
            cands.push(parts.join("/"));
        }
    }
    let mut decl: Option<PathBuf> = None;
    for rel in cands {
        if let Some(p) = probe_js_ts_file(e, &pkg_dir.join(&rel)) {
            if is_js_declaration_path(&p) {
                decl.get_or_insert(p);
            } else {
                return Some(p);
            }
        }
    }
    if let Some(p) = probe_js_ts_file(e, &pkg_dir.join(cleaned)) {
        if !is_js_declaration_path(&p) {
            return Some(p);
        }
        decl.get_or_insert(p);
    }
    decl
}

fn built_to_source(e: &Engine, pkg_dir: &Path, exports: &Value, key: &str) -> Option<PathBuf> {
    let mut decl: Option<PathBuf> = None;
    for cond in BUILT_TO_SOURCE_CONDITIONS {
        let Some(target) = exports_lookup_with(exports, key, cond) else {
            continue;
        };
        if let Some(p) = remap_built_target(e, pkg_dir, &target) {
            if is_js_declaration_path(&p) {
                decl.get_or_insert(p);
            } else {
                return Some(p);
            }
        }
    }
    decl
}

fn resolve_in_package(e: &Engine, pkg: &PackageManifest, subpath: &str) -> ResolvedTarget {
    let key = if subpath.is_empty() {
        ".".to_string()
    } else {
        format!(".{subpath}")
    };
    if let Some(exports) = &pkg.exports {
        if let Some(p) = built_to_source(e, &pkg.dir, exports, &key)
            && !is_js_declaration_path(&p)
        {
            return ResolvedTarget::File(p);
        }
        if let Some(target) = exports_lookup(exports, &key)
            && let Some(p) = probe_js_ts_file(e, &pkg.dir.join(&target))
        {
            return ResolvedTarget::File(p);
        }
        if let Some(p) = built_to_source(e, &pkg.dir, exports, &key) {
            return ResolvedTarget::File(p);
        }
        return ResolvedTarget::Unresolved;
    }
    if key == "." {
        for entry in [&pkg.module, &pkg.main, &pkg.types].into_iter().flatten() {
            if let Some(p) = remap_built_target(e, &pkg.dir, entry)
                && !is_js_declaration_path(&p)
            {
                return ResolvedTarget::File(p);
            }
            if let Some(p) = probe_js_ts_file(e, &pkg.dir.join(entry))
                && !is_js_declaration_path(&p)
            {
                return ResolvedTarget::File(p);
            }
        }
        if let Some(p) = probe_js_ts_file(e, &pkg.dir.join("src/index"))
            .or_else(|| probe_js_ts_file(e, &pkg.dir.join("index")))
        {
            return ResolvedTarget::File(p);
        }
        return ResolvedTarget::Unresolved;
    }
    let rel = &key[2..];
    if let Some(p) = remap_built_target(e, &pkg.dir, rel)
        .or_else(|| probe_js_ts_file(e, &pkg.dir.join(rel)))
        .or_else(|| probe_js_ts_file(e, &pkg.dir.join("src").join(rel)))
    {
        return ResolvedTarget::File(p);
    }
    ResolvedTarget::Unresolved
}

fn resolve_js_specifier_uncached(
    e: &Engine,
    from_file: &Path,
    spec: &str,
    ts_cfg: &mut Option<EffectiveTsConfig>,
    depth: usize,
) -> ResolvedTarget {
    if spec.is_empty() || depth >= MAX_SPEC_RESOLVE_DEPTH {
        return ResolvedTarget::Unresolved;
    }
    if spec.starts_with("node:") || spec.starts_with("bun:") || spec.starts_with("deno:") {
        return ResolvedTarget::External;
    }
    if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
        let dir = from_file.parent().unwrap_or(Path::new(""));
        return match probe_js_ts_file(e, &dir.join(spec)) {
            Some(p) => ResolvedTarget::File(p),
            None => ResolvedTarget::Unresolved,
        };
    }
    if spec.starts_with('#') {
        if let Some(pkg) = nearest_package_manifest(e, from_file)
            && let Some(imports) = &pkg.imports
            && let Some(target) = map_lookup_with(imports, spec, |v| pick_condition(v, 0))
        {
            if target.starts_with('#') {
                return ResolvedTarget::Unresolved;
            }
            if target.starts_with('.') {
                if let Some(p) = remap_built_target(e, &pkg.dir, &target)
                    .or_else(|| probe_js_ts_file(e, &pkg.dir.join(&target)))
                {
                    return ResolvedTarget::File(p);
                }
            } else {
                return resolve_js_specifier_uncached(
                    e,
                    &pkg.dir.join("package.json"),
                    &target,
                    ts_cfg,
                    depth + 1,
                );
            }
        }
        return ResolvedTarget::Unresolved;
    }

    let cfg = ts_cfg.get_or_insert_with(|| discover_tsconfig(e, from_file));
    for cand in cfg.path_candidates(spec) {
        if let Some(p) = probe_js_ts_file(e, &cand) {
            return ResolvedTarget::File(p);
        }
    }
    if let Some(base_dir) = &cfg.base_url_dir
        && let Some(p) = probe_js_ts_file(e, &base_dir.join(spec))
    {
        return ResolvedTarget::File(p);
    }

    if let Some((pkg_name, subpath)) = split_bare_specifier(spec) {
        let ws_pkgs = load_workspace_packages(e, from_file);
        if let Some(pkg_dir) = ws_pkgs.by_name.get(pkg_name) {
            if let Some(pkg) = load_package_manifest(e, &pkg_dir.join("package.json")) {
                return resolve_in_package(e, &pkg, subpath);
            }
            return ResolvedTarget::Unresolved;
        }
        if is_valid_npm_package_name(pkg_name) {
            return ResolvedTarget::External;
        }
    }

    ResolvedTarget::Unresolved
}

#[derive(Clone, Debug)]
struct JsReExports {
    named: Vec<(String, String, String)>,
    namespaces: Vec<(String, String)>,
    stars: Vec<String>,
    local_reexports: Vec<(String, String)>,
    has_default_export: bool,
    direct_consts: HashSet<String>,
}

fn extract_js_reexports(tree: &Tree, data: &[u8]) -> JsReExports {
    let mut out = JsReExports {
        named: Vec::new(),
        namespaces: Vec::new(),
        stars: Vec::new(),
        local_reexports: Vec::new(),
        has_default_export: false,
        direct_consts: HashSet::new(),
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    for (idx, child) in root.named_children(&mut cursor).enumerate() {
        if idx >= MAX_AST_NODES {
            break;
        }
        if child.kind() != "export_statement" {
            continue;
        }
        let source = child
            .child_by_field_name("source")
            .and_then(|s| unquote_string(node_text(s, data)));

        if let Some(spec) = source {
            let mut has_star = false;
            let mut has_clause = false;
            let mut c = child.walk();
            for ch in child.children(&mut c) {
                match ch.kind() {
                    "export_clause" => {
                        has_clause = true;
                        let mut sc = ch.walk();
                        for sp in ch.named_children(&mut sc) {
                            if sp.kind() != "export_specifier" {
                                continue;
                            }
                            let Some(orig_node) = sp.child_by_field_name("name") else {
                                continue;
                            };
                            let orig = unquote_string(node_text(orig_node, data))
                                .unwrap_or_else(|| node_text(orig_node, data).to_string());
                            let exported = sp
                                .child_by_field_name("alias")
                                .map(|a| {
                                    unquote_string(node_text(a, data))
                                        .unwrap_or_else(|| node_text(a, data).to_string())
                                })
                                .unwrap_or_else(|| orig.clone());
                            out.named.push((exported, orig, spec.clone()));
                        }
                    }
                    "namespace_export" => {
                        has_clause = true;
                        let mut nc = ch.walk();
                        if let Some(id) = ch
                            .named_children(&mut nc)
                            .find(|n| matches!(n.kind(), "identifier" | "string"))
                        {
                            let alias = unquote_string(node_text(id, data))
                                .unwrap_or_else(|| node_text(id, data).to_string());
                            out.namespaces.push((alias, spec.clone()));
                        }
                    }
                    "*" => has_star = true,
                    _ => {}
                }
            }
            if has_star && !has_clause {
                out.stars.push(spec);
            }
        } else {
            let mut c = child.walk();
            for ch in child.children(&mut c) {
                match ch.kind() {
                    "default" => out.has_default_export = true,
                    "export_clause" => {
                        let mut sc = ch.walk();
                        for sp in ch.named_children(&mut sc) {
                            if sp.kind() != "export_specifier" {
                                continue;
                            }
                            let Some(orig_node) = sp.child_by_field_name("name") else {
                                continue;
                            };
                            let orig = node_text(orig_node, data).to_string();
                            let exported = sp
                                .child_by_field_name("alias")
                                .map(|a| node_text(a, data).to_string())
                                .unwrap_or_else(|| orig.clone());
                            out.local_reexports.push((exported, orig));
                        }
                    }
                    "lexical_declaration" | "variable_declaration" => {
                        let mut dc = ch.walk();
                        for decl in ch.named_children(&mut dc) {
                            if decl.kind() == "variable_declarator"
                                && let Some(name_node) = decl.child_by_field_name("name")
                                && name_node.kind() == "identifier"
                            {
                                out.direct_consts
                                    .insert(node_text(name_node, data).to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

enum BarrelOutcome {
    Found(PathBuf, Option<String>),
    NotBarrel,
    CapOrCycle,
}

fn chase_js_barrel(
    e: &Engine,
    file: &Path,
    sym: Option<&str>,
    depth: usize,
    visiting: &mut HashSet<(PathBuf, String)>,
    memo: &mut BarrelMemo,
) -> BarrelOutcome {
    let Ok(canon) = fs::canonicalize(file) else {
        return BarrelOutcome::CapOrCycle;
    };
    if !e.ws.allowed(&canon) {
        return BarrelOutcome::CapOrCycle;
    }
    let sym_key = sym.unwrap_or("default").to_string();
    let memo_key = (canon.clone(), sym_key);
    if let Some(cached) = memo.get(&memo_key) {
        return match cached {
            Some((p, s)) => BarrelOutcome::Found(p.clone(), s.clone()),
            None => BarrelOutcome::CapOrCycle,
        };
    }
    if e.limits.expired() {
        return BarrelOutcome::CapOrCycle;
    }
    if !visiting.insert(memo_key.clone()) {
        return BarrelOutcome::CapOrCycle;
    }

    let Ok(src) = e.load_text(&canon) else {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    };
    let Some(lang) = src.lang else {
        visiting.remove(&memo_key);
        return BarrelOutcome::NotBarrel;
    };

    if let Some(name) = sym
        && let Some(o) = e.outline(&src)
        && o.symbols
            .iter()
            .any(|s| s.name == name && s.parent.is_none())
    {
        visiting.remove(&memo_key);
        let res = (canon, Some(name.to_string()));
        memo.insert(memo_key, Some(res.clone()));
        return BarrelOutcome::Found(res.0, res.1);
    }

    let Some(tree) = outline::parse_tree_bounded(lang, &src.data, Some(&e.limits)) else {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    };
    let reexp = extract_js_reexports(&tree, &src.data);

    match sym {
        None if reexp.has_default_export => {
            visiting.remove(&memo_key);
            let res = (canon, None);
            memo.insert(memo_key, Some(res.clone()));
            return BarrelOutcome::Found(res.0, res.1);
        }
        Some(name) if reexp.direct_consts.contains(name) => {
            visiting.remove(&memo_key);
            let res = (canon, Some(name.to_string()));
            memo.insert(memo_key, Some(res.clone()));
            return BarrelOutcome::Found(res.0, res.1);
        }
        _ => {}
    }

    let is_barrel = !reexp.named.is_empty()
        || !reexp.stars.is_empty()
        || !reexp.namespaces.is_empty()
        || !reexp.local_reexports.is_empty();
    if !is_barrel {
        visiting.remove(&memo_key);
        return BarrelOutcome::NotBarrel;
    }
    if depth >= MAX_BARREL_DEPTH {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    }

    let mut local_ts_cfg = None;
    let wanted = sym.unwrap_or("default");

    for (exported, orig, spec) in &reexp.named {
        if exported != wanted {
            continue;
        }
        if let ResolvedTarget::File(next_file) =
            resolve_js_specifier_uncached(e, &canon, spec, &mut local_ts_cfg, 0)
        {
            let next_sym = (orig != "default").then_some(orig.as_str());
            let outcome = chase_js_barrel(e, &next_file, next_sym, depth + 1, visiting, memo);
            visiting.remove(&memo_key);
            return match outcome {
                BarrelOutcome::Found(p, s) => {
                    memo.insert(memo_key, Some((p.clone(), s.clone())));
                    BarrelOutcome::Found(p, s)
                }
                BarrelOutcome::NotBarrel => {
                    let s = next_sym.map(str::to_string);
                    memo.insert(memo_key, Some((next_file.clone(), s.clone())));
                    BarrelOutcome::Found(next_file, s)
                }
                BarrelOutcome::CapOrCycle => BarrelOutcome::CapOrCycle,
            };
        }
    }

    for (alias, spec) in &reexp.namespaces {
        if alias != wanted {
            continue;
        }
        if let ResolvedTarget::File(next_file) =
            resolve_js_specifier_uncached(e, &canon, spec, &mut local_ts_cfg, 0)
        {
            visiting.remove(&memo_key);
            memo.insert(memo_key, Some((next_file.clone(), None)));
            return BarrelOutcome::Found(next_file, None);
        }
    }

    for (exported, local) in &reexp.local_reexports {
        if exported != wanted {
            continue;
        }
        if let RawBindings::JsTs { by_local } = extract_js_ts_imports(&tree, &src.data)
            && let Some(bindings) = by_local.get(local)
        {
            for b in bindings {
                if let ResolvedTarget::File(next_file) =
                    resolve_js_specifier_uncached(e, &canon, &b.spec, &mut local_ts_cfg, 0)
                {
                    let next_sym = match &b.kind {
                        JsImportKind::Named(orig) => Some(orig.as_str()),
                        JsImportKind::Default | JsImportKind::DefaultOrNamespace => None,
                        JsImportKind::Namespace => {
                            visiting.remove(&memo_key);
                            memo.insert(memo_key, Some((next_file.clone(), None)));
                            return BarrelOutcome::Found(next_file, None);
                        }
                    };
                    let outcome =
                        chase_js_barrel(e, &next_file, next_sym, depth + 1, visiting, memo);
                    if let BarrelOutcome::Found(p, s) = outcome {
                        visiting.remove(&memo_key);
                        memo.insert(memo_key, Some((p.clone(), s.clone())));
                        return BarrelOutcome::Found(p, s);
                    }
                    if matches!(outcome, BarrelOutcome::NotBarrel) {
                        visiting.remove(&memo_key);
                        let s = next_sym.map(str::to_string);
                        memo.insert(memo_key, Some((next_file.clone(), s.clone())));
                        return BarrelOutcome::Found(next_file, s);
                    }
                }
            }
        }
    }

    if let Some(name) = sym {
        for spec in reexp.stars.iter().take(MAX_BARREL_FANOUT) {
            if let ResolvedTarget::File(next_file) =
                resolve_js_specifier_uncached(e, &canon, spec, &mut local_ts_cfg, 0)
            {
                let outcome = chase_js_barrel(e, &next_file, Some(name), depth + 1, visiting, memo);
                if let BarrelOutcome::Found(p, s) = outcome {
                    visiting.remove(&memo_key);
                    memo.insert(memo_key, Some((p.clone(), s.clone())));
                    return BarrelOutcome::Found(p, s);
                }
            }
        }
    }

    visiting.remove(&memo_key);
    if visiting.is_empty() {
        memo.insert(memo_key, None);
    }
    BarrelOutcome::CapOrCycle
}

fn cjs_class_owner_in_file(
    e: &Engine,
    path: &Path,
    local_name: &str,
    member: &str,
) -> Option<String> {
    if !e.ws.allowed(path) {
        return None;
    }
    let src = e.load_text(path).ok()?;
    let o = e.outline(&src)?;
    if o.symbols
        .iter()
        .any(|s| s.name == member && s.parent.is_none())
    {
        return None;
    }
    for (idx, s) in o.symbols.iter().enumerate() {
        if !s.kind.is_type_like() || s.parent.is_some() {
            continue;
        }
        let has_member = o
            .symbols
            .iter()
            .any(|m| m.parent == Some(idx as u32) && m.name == member);
        if s.name == local_name && (has_member || s.kind == Kind::Class) {
            return Some(s.name.clone());
        }
        if has_member {
            return Some(s.name.clone());
        }
    }
    None
}

impl FileImports {
    fn resolve_js_spec(&mut self, e: &Engine, from_file: &Path, spec: &str) -> ResolvedTarget {
        if let Some(hit) = self.spec_memo.get(spec) {
            return hit.clone();
        }
        let target = resolve_js_specifier_uncached(e, from_file, spec, &mut self.ts_cfg, 0);
        self.spec_memo.insert(spec.to_string(), target.clone());
        target
    }

    fn resolve_js_unqualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        bindings: &[JsBinding],
        competing: bool,
    ) -> Option<ImportMatch> {
        let mut saw_external = false;
        for b in bindings {
            let target = self.resolve_js_spec(e, from_file, &b.spec);
            match target {
                ResolvedTarget::External => saw_external = true,
                ResolvedTarget::File(path) => {
                    let sym = match &b.kind {
                        JsImportKind::Named(orig) => Some(orig.as_str()),
                        JsImportKind::Default | JsImportKind::DefaultOrNamespace => None,
                        JsImportKind::Namespace => {
                            if competing {
                                return Some(ImportMatch::Symbol { path, symbol: None });
                            }
                            continue;
                        }
                    };
                    let mut visiting = HashSet::new();
                    match chase_js_barrel(e, &path, sym, 0, &mut visiting, &mut self.barrel_memo) {
                        BarrelOutcome::Found(p, s) => {
                            return Some(ImportMatch::Symbol { path: p, symbol: s });
                        }
                        BarrelOutcome::NotBarrel if competing => {
                            return Some(ImportMatch::Symbol {
                                path,
                                symbol: sym.map(str::to_string),
                            });
                        }
                        BarrelOutcome::NotBarrel | BarrelOutcome::CapOrCycle => {}
                    }
                }
                ResolvedTarget::Dir(d) if competing => {
                    return Some(ImportMatch::ModuleDir(d));
                }
                ResolvedTarget::Dir(_) | ResolvedTarget::Unresolved => {}
            }
        }
        saw_external.then_some(ImportMatch::External)
    }

    fn resolve_js_qualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        bindings: &[JsBinding],
        site: QualifiedSite<'_>,
    ) -> Option<ImportMatch> {
        let mut saw_external = false;
        for b in bindings {
            let target = self.resolve_js_spec(e, from_file, &b.spec);
            match target {
                ResolvedTarget::External => saw_external = true,
                ResolvedTarget::File(path) if site.competing && site.chain_segs.len() == 1 => {
                    match &b.kind {
                        JsImportKind::Namespace => {
                            let mut visiting = HashSet::new();
                            match chase_js_barrel(
                                e,
                                &path,
                                Some(site.member),
                                0,
                                &mut visiting,
                                &mut self.barrel_memo,
                            ) {
                                BarrelOutcome::Found(p, s) => {
                                    return Some(ImportMatch::ModuleFile { path: p, symbol: s });
                                }
                                BarrelOutcome::NotBarrel => {
                                    return Some(ImportMatch::ModuleFile { path, symbol: None });
                                }
                                BarrelOutcome::CapOrCycle => {}
                            }
                        }
                        JsImportKind::DefaultOrNamespace => {
                            if let Some(owner) =
                                cjs_class_owner_in_file(e, &path, site.chain_segs[0], site.member)
                            {
                                return Some(ImportMatch::OwnerFile { path, owner });
                            }
                            let mut visiting = HashSet::new();
                            match chase_js_barrel(
                                e,
                                &path,
                                Some(site.member),
                                0,
                                &mut visiting,
                                &mut self.barrel_memo,
                            ) {
                                BarrelOutcome::Found(p, s) => {
                                    return Some(ImportMatch::ModuleFile { path: p, symbol: s });
                                }
                                BarrelOutcome::NotBarrel => {
                                    return Some(ImportMatch::ModuleFile { path, symbol: None });
                                }
                                BarrelOutcome::CapOrCycle => {}
                            }
                        }
                        JsImportKind::Named(orig) => {
                            let mut visiting = HashSet::new();
                            match chase_js_barrel(
                                e,
                                &path,
                                Some(orig),
                                0,
                                &mut visiting,
                                &mut self.barrel_memo,
                            ) {
                                BarrelOutcome::Found(p, s) => {
                                    return Some(ImportMatch::OwnerFile {
                                        path: p,
                                        owner: s.unwrap_or_else(|| orig.clone()),
                                    });
                                }
                                BarrelOutcome::NotBarrel => {
                                    return Some(ImportMatch::OwnerFile {
                                        path,
                                        owner: orig.clone(),
                                    });
                                }
                                BarrelOutcome::CapOrCycle => {}
                            }
                        }
                        JsImportKind::Default => {
                            let mut visiting = HashSet::new();
                            match chase_js_barrel(
                                e,
                                &path,
                                None,
                                0,
                                &mut visiting,
                                &mut self.barrel_memo,
                            ) {
                                BarrelOutcome::Found(p, _) => {
                                    let owner = cjs_class_owner_in_file(
                                        e,
                                        &p,
                                        site.chain_segs[0],
                                        site.member,
                                    )
                                    .unwrap_or_else(|| site.chain_segs[0].to_string());
                                    return Some(ImportMatch::OwnerFile { path: p, owner });
                                }
                                BarrelOutcome::NotBarrel => {
                                    let owner = cjs_class_owner_in_file(
                                        e,
                                        &path,
                                        site.chain_segs[0],
                                        site.member,
                                    )
                                    .unwrap_or_else(|| site.chain_segs[0].to_string());
                                    return Some(ImportMatch::OwnerFile { path, owner });
                                }
                                BarrelOutcome::CapOrCycle => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        saw_external.then_some(ImportMatch::External)
    }
}

fn extract_js_ts_imports(tree: &Tree, data: &[u8]) -> RawBindings {
    let mut by_local: HashMap<String, Vec<JsBinding>> = HashMap::new();
    let root = tree.root_node();
    let mut cursor = root.walk();
    for (idx, child) in root.named_children(&mut cursor).enumerate() {
        if idx >= MAX_AST_NODES {
            break;
        }
        match child.kind() {
            "import_statement" => extract_js_import_stmt(child, data, &mut by_local),
            "import_alias" => extract_ts_import_alias(child, data, &mut by_local),
            "lexical_declaration" | "variable_declaration" => {
                extract_cjs_require_decl(child, data, &mut by_local);
            }
            "export_statement" => {
                let mut ec = child.walk();
                for inner in child.named_children(&mut ec) {
                    if matches!(inner.kind(), "lexical_declaration" | "variable_declaration") {
                        extract_cjs_require_decl(inner, data, &mut by_local);
                    }
                }
            }
            _ => {}
        }
    }
    RawBindings::JsTs { by_local }
}

fn push_js_binding(map: &mut HashMap<String, Vec<JsBinding>>, local: String, b: JsBinding) {
    if !local.is_empty() {
        map.entry(local).or_default().push(b);
    }
}

fn extract_js_import_stmt(stmt: Node<'_>, data: &[u8], out: &mut HashMap<String, Vec<JsBinding>>) {
    let mut c = stmt.walk();
    for ch in stmt.named_children(&mut c) {
        if ch.kind() == "import_require_clause" {
            extract_ts_import_require(ch, data, out);
            return;
        }
    }
    let Some(spec) = stmt
        .child_by_field_name("source")
        .and_then(|s| unquote_string(node_text(s, data)))
    else {
        return;
    };
    let mut c = stmt.walk();
    let Some(clause) = stmt
        .named_children(&mut c)
        .find(|n| n.kind() == "import_clause")
    else {
        return;
    };
    let mut cc = clause.walk();
    for part in clause.named_children(&mut cc) {
        match part.kind() {
            "identifier" => {
                push_js_binding(
                    out,
                    node_text(part, data).to_string(),
                    JsBinding {
                        spec: spec.clone(),
                        kind: JsImportKind::Default,
                    },
                );
            }
            "namespace_import" => {
                let mut nc = part.walk();
                if let Some(id) = part
                    .named_children(&mut nc)
                    .find(|n| n.kind() == "identifier")
                {
                    push_js_binding(
                        out,
                        node_text(id, data).to_string(),
                        JsBinding {
                            spec: spec.clone(),
                            kind: JsImportKind::Namespace,
                        },
                    );
                }
            }
            "named_imports" => {
                let mut ic = part.walk();
                for sp in part.named_children(&mut ic) {
                    if sp.kind() != "import_specifier" {
                        continue;
                    }
                    let Some(orig_node) = sp.child_by_field_name("name") else {
                        continue;
                    };
                    let orig = unquote_string(node_text(orig_node, data))
                        .unwrap_or_else(|| node_text(orig_node, data).to_string());
                    let local = sp
                        .child_by_field_name("alias")
                        .map(|a| node_text(a, data).to_string())
                        .unwrap_or_else(|| orig.clone());
                    let kind = if orig == "default" {
                        JsImportKind::Default
                    } else {
                        JsImportKind::Named(orig)
                    };
                    push_js_binding(
                        out,
                        local,
                        JsBinding {
                            spec: spec.clone(),
                            kind,
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

fn extract_ts_import_require(
    clause: Node<'_>,
    data: &[u8],
    out: &mut HashMap<String, Vec<JsBinding>>,
) {
    let mut local = None;
    let mut spec = None;
    let mut c = clause.walk();
    for ch in clause.named_children(&mut c) {
        match ch.kind() {
            "identifier" if local.is_none() => local = Some(node_text(ch, data).to_string()),
            "string" if spec.is_none() => spec = unquote_string(node_text(ch, data)),
            _ => {}
        }
    }
    if let (Some(local), Some(spec)) = (local, spec) {
        push_js_binding(
            out,
            local,
            JsBinding {
                spec,
                kind: JsImportKind::DefaultOrNamespace,
            },
        );
    }
}

fn extract_ts_import_alias(node: Node<'_>, data: &[u8], out: &mut HashMap<String, Vec<JsBinding>>) {
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        if ch.kind() == "import_require_clause" {
            extract_ts_import_require(ch, data, out);
            return;
        }
    }
}

fn require_call_spec(n: Node<'_>, data: &[u8]) -> Option<String> {
    if n.kind() != "call_expression" {
        return None;
    }
    let func = n.child_by_field_name("function")?;
    if node_text(func, data) != "require" {
        return None;
    }
    let args = n.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let mut named = args.named_children(&mut c);
    let first = named.next()?;
    if named.next().is_some() || first.kind() != "string" {
        return None;
    }
    unquote_string(node_text(first, data))
}

fn extract_cjs_require_decl(
    decl: Node<'_>,
    data: &[u8],
    out: &mut HashMap<String, Vec<JsBinding>>,
) {
    let mut c = decl.walk();
    for ch in decl.named_children(&mut c) {
        if ch.kind() != "variable_declarator" {
            continue;
        }
        let Some(lhs) = ch.child_by_field_name("name") else {
            continue;
        };
        let Some(rhs) = ch.child_by_field_name("value") else {
            continue;
        };
        if let Some(spec) = require_call_spec(rhs, data) {
            match lhs.kind() {
                "identifier" => push_js_binding(
                    out,
                    node_text(lhs, data).to_string(),
                    JsBinding {
                        spec,
                        kind: JsImportKind::DefaultOrNamespace,
                    },
                ),
                "object_pattern" => {
                    let mut oc = lhs.walk();
                    for item in lhs.named_children(&mut oc) {
                        match item.kind() {
                            "shorthand_property_identifier_pattern" => {
                                let name = node_text(item, data).to_string();
                                push_js_binding(
                                    out,
                                    name.clone(),
                                    JsBinding {
                                        spec: spec.clone(),
                                        kind: JsImportKind::Named(name),
                                    },
                                );
                            }
                            "pair_pattern" => {
                                let Some(key) = item.child_by_field_name("key") else {
                                    continue;
                                };
                                let Some(val) = item.child_by_field_name("value") else {
                                    continue;
                                };
                                if val.kind() != "identifier" {
                                    continue;
                                }
                                let orig = unquote_string(node_text(key, data))
                                    .unwrap_or_else(|| node_text(key, data).to_string());
                                push_js_binding(
                                    out,
                                    node_text(val, data).to_string(),
                                    JsBinding {
                                        spec: spec.clone(),
                                        kind: JsImportKind::Named(orig),
                                    },
                                );
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        } else if rhs.kind() == "member_expression"
            && lhs.kind() == "identifier"
            && let Some(obj) = rhs.child_by_field_name("object")
            && let Some(prop) = rhs.child_by_field_name("property")
            && let Some(spec) = require_call_spec(obj, data)
        {
            push_js_binding(
                out,
                node_text(lhs, data).to_string(),
                JsBinding {
                    spec,
                    kind: JsImportKind::Named(node_text(prop, data).to_string()),
                },
            );
        }
    }
}

fn is_known_python_external(top: &str) -> bool {
    PYTHON_KNOWN_EXTERNALS.binary_search(&top).is_ok()
}

fn extract_python_imports(tree: &Tree, data: &[u8]) -> RawBindings {
    let mut by_local: HashMap<String, Vec<PyBinding>> = HashMap::new();
    let mut dotted_modules: HashSet<String> = HashSet::new();
    let mut has_wildcard = false;
    let mut visited = 0usize;
    let mut stack = vec![(tree.root_node(), 0usize)];
    while let Some((n, depth)) = stack.pop() {
        visited += 1;
        if visited > MAX_AST_NODES || depth > 16 {
            continue;
        }
        match n.kind() {
            "import_statement" => {
                let mut c = n.walk();
                for item in n.children_by_field_name("name", &mut c) {
                    match item.kind() {
                        "aliased_import" => {
                            let Some(mod_n) = item.child_by_field_name("name") else {
                                continue;
                            };
                            let Some(alias_n) = item.child_by_field_name("alias") else {
                                continue;
                            };
                            let module = compact_ws(node_text(mod_n, data));
                            let alias = node_text(alias_n, data).to_string();
                            if !alias.is_empty() && !module.is_empty() {
                                by_local
                                    .entry(alias)
                                    .or_default()
                                    .push(PyBinding::Module { module });
                            }
                        }
                        "dotted_name" => {
                            let module = compact_ws(node_text(item, data));
                            if let Some(top) = module.split('.').next()
                                && !top.is_empty()
                            {
                                dotted_modules.insert(module.clone());
                                by_local.entry(top.to_string()).or_default().push(
                                    PyBinding::Module {
                                        module: top.to_string(),
                                    },
                                );
                            }
                        }
                        _ => {}
                    }
                }
                continue;
            }
            "import_from_statement" => {
                let Some(mod_node) = n.child_by_field_name("module_name") else {
                    continue;
                };
                let raw_mod = compact_ws(node_text(mod_node, data));
                let dots = raw_mod.bytes().take_while(|&b| b == b'.').count();
                let module = raw_mod[dots..].to_string();
                let mut wc = n.walk();
                for ch in n.named_children(&mut wc) {
                    if ch.kind() == "wildcard_import" {
                        has_wildcard = true;
                    }
                }
                let mut c = n.walk();
                for item in n.children_by_field_name("name", &mut c) {
                    let (orig, local) = if item.kind() == "aliased_import" {
                        let Some(orig_n) = item.child_by_field_name("name") else {
                            continue;
                        };
                        let Some(alias_n) = item.child_by_field_name("alias") else {
                            continue;
                        };
                        (
                            node_text(orig_n, data).to_string(),
                            node_text(alias_n, data).to_string(),
                        )
                    } else {
                        let name = node_text(item, data).to_string();
                        (name.clone(), name)
                    };
                    if orig == "*" {
                        has_wildcard = true;
                    } else if !local.is_empty() {
                        by_local.entry(local).or_default().push(PyBinding::From {
                            dots,
                            module: module.clone(),
                            name: orig,
                        });
                    }
                }
                continue;
            }
            "function_definition" | "class_definition" => continue,
            _ => {}
        }
        if matches!(
            n.kind(),
            "module"
                | "block"
                | "if_statement"
                | "elif_clause"
                | "else_clause"
                | "try_statement"
                | "except_clause"
                | "finally_clause"
                | "with_statement"
                | "match_statement"
                | "case_clause"
        ) {
            let mut c = n.walk();
            let kids: Vec<Node<'_>> = n.named_children(&mut c).collect();
            for ch in kids.into_iter().rev() {
                stack.push((ch, depth + 1));
            }
        }
    }
    RawBindings::Python {
        by_local,
        dotted_modules,
        has_wildcard,
    }
}

fn compact_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn probe_py_module(e: &Engine, base: &Path) -> Option<PathBuf> {
    let norm = normalize_path(base);
    for ext in [".py", ".pyi"] {
        let cand = append_suffix(&norm, ext);
        if let Some(canon) = allowed_file(e, &cand)
            && cand.file_name() == canon.file_name()
        {
            return Some(canon);
        }
    }
    if let Some(dir_canon) = allowed_dir(e, &norm)
        && norm.file_name() == dir_canon.file_name()
    {
        for init in ["__init__.py", "__init__.pyi"] {
            let cand = dir_canon.join(init);
            if let Some(canon) = allowed_file(e, &cand) {
                return Some(canon);
            }
        }
    }
    None
}

fn derive_py_roots(e: &Engine, from_file: &Path) -> Vec<PathBuf> {
    let stop_root = canon_or_self(&e.ws.lookup_root(from_file));
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if let Some(c) = allowed_dir(e, &p)
            && !roots.contains(&c)
        {
            roots.push(c);
        }
    };

    if let Some(start_dir) = from_file.parent().map(canon_or_self) {
        let mut cur = start_dir.clone();
        let mut hops = 0usize;
        let mut walked_pkg = false;
        while hops < MAX_UPWARD_HOPS
            && e.ws.allowed(&cur)
            && (allowed_file(e, &cur.join("__init__.py")).is_some()
                || allowed_file(e, &cur.join("__init__.pyi")).is_some())
        {
            walked_pkg = true;
            if cur == stop_root {
                break;
            }
            let Some(parent) = cur.parent() else { break };
            if !e.ws.allowed(parent) {
                break;
            }
            cur = parent.to_path_buf();
            hops += 1;
        }
        if walked_pkg {
            push_unique(cur);
        }
        push_unique(start_dir);
    }
    push_unique(stop_root.join("src"));
    push_unique(stop_root);
    roots
}

fn chase_py_reexport(
    e: &Engine,
    file: &Path,
    sym: &str,
    depth: usize,
    visiting: &mut HashSet<(PathBuf, String)>,
    memo: &mut BarrelMemo,
) -> BarrelOutcome {
    let Ok(canon) = fs::canonicalize(file) else {
        return BarrelOutcome::CapOrCycle;
    };
    if !e.ws.allowed(&canon) {
        return BarrelOutcome::CapOrCycle;
    }
    let memo_key = (canon.clone(), sym.to_string());
    if let Some(hit) = memo.get(&memo_key) {
        return match hit {
            Some((p, s)) => BarrelOutcome::Found(p.clone(), s.clone()),
            None => BarrelOutcome::CapOrCycle,
        };
    }
    if e.limits.expired() || !visiting.insert(memo_key.clone()) {
        return BarrelOutcome::CapOrCycle;
    }
    let Ok(src) = e.load_text(&canon) else {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    };
    if let Some(o) = e.outline(&src)
        && o.symbols
            .iter()
            .any(|s| s.name == sym && s.parent.is_none())
    {
        visiting.remove(&memo_key);
        let res = (canon, Some(sym.to_string()));
        memo.insert(memo_key, Some(res.clone()));
        return BarrelOutcome::Found(res.0, res.1);
    }
    if depth >= MAX_BARREL_DEPTH {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    }
    let Some(tree) = outline::parse_tree_bounded(LangId::Python, &src.data, Some(&e.limits)) else {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    };
    let RawBindings::Python {
        by_local,
        has_wildcard,
        ..
    } = extract_python_imports(&tree, &src.data)
    else {
        visiting.remove(&memo_key);
        return BarrelOutcome::NotBarrel;
    };
    let Some(bindings) = by_local.get(sym) else {
        visiting.remove(&memo_key);
        return if has_wildcard {
            BarrelOutcome::CapOrCycle
        } else {
            BarrelOutcome::NotBarrel
        };
    };
    let roots = derive_py_roots(e, &canon);
    for b in bindings {
        if let PyBinding::From { dots, module, name } = b
            && let Some((next_file, next_sym)) =
                resolve_py_from_target(e, &canon, &roots, *dots, module, name)
        {
            let outcome = match next_sym {
                Some(ns) => chase_py_reexport(e, &next_file, &ns, depth + 1, visiting, memo),
                None => BarrelOutcome::Found(next_file.clone(), None),
            };
            visiting.remove(&memo_key);
            return match outcome {
                BarrelOutcome::Found(p, s) => {
                    memo.insert(memo_key, Some((p.clone(), s.clone())));
                    BarrelOutcome::Found(p, s)
                }
                BarrelOutcome::NotBarrel => BarrelOutcome::NotBarrel,
                BarrelOutcome::CapOrCycle => BarrelOutcome::CapOrCycle,
            };
        }
    }
    visiting.remove(&memo_key);
    if visiting.is_empty() {
        memo.insert(memo_key, None);
    }
    BarrelOutcome::CapOrCycle
}

fn resolve_py_from_target(
    e: &Engine,
    from_file: &Path,
    roots: &[PathBuf],
    dots: usize,
    module: &str,
    name: &str,
) -> Option<(PathBuf, Option<String>)> {
    if dots > 0 {
        let mut dir = from_file.parent().map(canon_or_self)?;
        if !e.ws.allowed(&dir) {
            return None;
        }
        for _ in 1..dots {
            if !dir.pop() || !e.ws.allowed(&dir) {
                return None;
            }
        }
        if module.is_empty() {
            if let Some(sub) = probe_py_module(e, &dir.join(name)) {
                return Some((sub, None));
            }
            for init in ["__init__.py", "__init__.pyi"] {
                if let Some(canon) = allowed_file(e, &dir.join(init)) {
                    return Some((canon, Some(name.to_string())));
                }
            }
            return None;
        }
        let mod_base = dir.join(module.replace('.', "/"));
        if allowed_dir(e, &mod_base).is_some()
            && let Some(sub) = probe_py_module(e, &mod_base.join(name))
        {
            return Some((sub, None));
        }
        if let Some(mod_file) = probe_py_module(e, &mod_base) {
            return Some((mod_file, Some(name.to_string())));
        }
        return None;
    }

    let rel = module.replace('.', "/");
    for root in roots {
        let mod_base = root.join(&rel);
        if allowed_dir(e, &mod_base).is_some()
            && let Some(sub) = probe_py_module(e, &mod_base.join(name))
        {
            return Some((sub, None));
        }
        if let Some(mod_file) = probe_py_module(e, &mod_base) {
            return Some((mod_file, Some(name.to_string())));
        }
    }
    None
}

fn resolve_py_module_path(e: &Engine, roots: &[PathBuf], module: &str) -> ResolvedTarget {
    let rel = module.replace('.', "/");
    for root in roots {
        let cand = root.join(&rel);
        if let Some(p) = probe_py_module(e, &cand) {
            return ResolvedTarget::File(p);
        }
        if let Some(d) = allowed_dir(e, &cand) {
            return ResolvedTarget::Dir(d);
        }
    }
    let top = module.split('.').next().unwrap_or("");
    if is_known_python_external(top) {
        ResolvedTarget::External
    } else {
        ResolvedTarget::Unresolved
    }
}

impl FileImports {
    fn ensure_py_roots(&mut self, e: &Engine, from_file: &Path) -> Vec<PathBuf> {
        self.py_roots
            .get_or_insert_with(|| derive_py_roots(e, from_file))
            .clone()
    }

    fn resolve_py_unqualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        bindings: &[PyBinding],
        competing: bool,
    ) -> Option<ImportMatch> {
        let roots = self.ensure_py_roots(e, from_file);
        let mut saw_external = false;
        for b in bindings {
            match b {
                PyBinding::Module { module } => match resolve_py_module_path(e, &roots, module) {
                    ResolvedTarget::External => saw_external = true,
                    ResolvedTarget::File(p) if competing => {
                        return Some(ImportMatch::Symbol {
                            path: p,
                            symbol: None,
                        });
                    }
                    ResolvedTarget::Dir(d) if competing => {
                        return Some(ImportMatch::ModuleDir(d));
                    }
                    _ => {}
                },
                PyBinding::From { dots, module, name } => {
                    if let Some((path, sym)) =
                        resolve_py_from_target(e, from_file, &roots, *dots, module, name)
                    {
                        if let Some(orig) = sym {
                            let mut visiting = HashSet::new();
                            match chase_py_reexport(
                                e,
                                &path,
                                &orig,
                                0,
                                &mut visiting,
                                &mut self.barrel_memo,
                            ) {
                                BarrelOutcome::Found(p, s) => {
                                    return Some(ImportMatch::Symbol { path: p, symbol: s });
                                }
                                BarrelOutcome::NotBarrel if competing => {
                                    return Some(ImportMatch::Symbol {
                                        path,
                                        symbol: Some(orig),
                                    });
                                }
                                BarrelOutcome::NotBarrel | BarrelOutcome::CapOrCycle => {}
                            }
                        } else if competing {
                            return Some(ImportMatch::Symbol { path, symbol: None });
                        }
                    } else if *dots == 0 {
                        let top = module.split('.').next().unwrap_or("");
                        if is_known_python_external(top) {
                            saw_external = true;
                        }
                    }
                }
            }
        }
        saw_external.then_some(ImportMatch::External)
    }

    fn resolve_py_qualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        site: QualifiedSite<'_>,
    ) -> Option<ImportMatch> {
        let roots = self.ensure_py_roots(e, from_file);
        let (bindings, has_exact_dotted) = match &self.raw {
            RawBindings::Python {
                by_local,
                dotted_modules,
                ..
            } => {
                let joined = site.chain_segs.join(".");
                (
                    by_local
                        .get(site.chain_segs[0])
                        .cloned()
                        .unwrap_or_default(),
                    site.chain_segs.len() > 1 && dotted_modules.contains(&joined),
                )
            }
            _ => return None,
        };

        if has_exact_dotted {
            let joined = site.chain_segs.join(".");
            match resolve_py_module_path(e, &roots, &joined) {
                ResolvedTarget::External => return Some(ImportMatch::External),
                ResolvedTarget::File(path) if site.competing => {
                    let mut visiting = HashSet::new();
                    match chase_py_reexport(
                        e,
                        &path,
                        site.member,
                        0,
                        &mut visiting,
                        &mut self.barrel_memo,
                    ) {
                        BarrelOutcome::Found(p, s) => {
                            return Some(ImportMatch::ModuleFile { path: p, symbol: s });
                        }
                        BarrelOutcome::NotBarrel => {
                            return Some(ImportMatch::ModuleFile { path, symbol: None });
                        }
                        BarrelOutcome::CapOrCycle => return None,
                    }
                }
                ResolvedTarget::Dir(d) if site.competing => {
                    return Some(ImportMatch::ModuleDir(d));
                }
                _ => {}
            }
        }

        let mut saw_external = false;
        for b in &bindings {
            match b {
                PyBinding::Module { module } => {
                    let full = if site.chain_segs.len() > 1 {
                        format!("{module}.{}", site.chain_segs[1..].join("."))
                    } else {
                        module.clone()
                    };
                    match resolve_py_module_path(e, &roots, &full) {
                        ResolvedTarget::External => {
                            if matches!(
                                resolve_py_module_path(e, &roots, module),
                                ResolvedTarget::External
                            ) {
                                saw_external = true;
                            }
                        }
                        ResolvedTarget::File(path) if site.competing => {
                            let mut visiting = HashSet::new();
                            match chase_py_reexport(
                                e,
                                &path,
                                site.member,
                                0,
                                &mut visiting,
                                &mut self.barrel_memo,
                            ) {
                                BarrelOutcome::Found(p, s) => {
                                    return Some(ImportMatch::ModuleFile { path: p, symbol: s });
                                }
                                BarrelOutcome::NotBarrel => {
                                    return Some(ImportMatch::ModuleFile { path, symbol: None });
                                }
                                BarrelOutcome::CapOrCycle => {}
                            }
                        }
                        ResolvedTarget::Dir(d) if site.competing => {
                            return Some(ImportMatch::ModuleDir(d));
                        }
                        _ => {}
                    }
                }
                PyBinding::From { dots, module, name } => {
                    if let Some((path, sym)) =
                        resolve_py_from_target(e, from_file, &roots, *dots, module, name)
                    {
                        if site.competing && site.chain_segs.len() == 1 {
                            match sym {
                                None => {
                                    let mut visiting = HashSet::new();
                                    match chase_py_reexport(
                                        e,
                                        &path,
                                        site.member,
                                        0,
                                        &mut visiting,
                                        &mut self.barrel_memo,
                                    ) {
                                        BarrelOutcome::Found(p, s) => {
                                            return Some(ImportMatch::ModuleFile {
                                                path: p,
                                                symbol: s,
                                            });
                                        }
                                        BarrelOutcome::NotBarrel => {
                                            return Some(ImportMatch::ModuleFile {
                                                path,
                                                symbol: None,
                                            });
                                        }
                                        BarrelOutcome::CapOrCycle => {}
                                    }
                                }
                                Some(orig) => {
                                    let mut visiting = HashSet::new();
                                    match chase_py_reexport(
                                        e,
                                        &path,
                                        &orig,
                                        0,
                                        &mut visiting,
                                        &mut self.barrel_memo,
                                    ) {
                                        BarrelOutcome::Found(p, s) => {
                                            return Some(ImportMatch::OwnerFile {
                                                path: p,
                                                owner: s.unwrap_or(orig),
                                            });
                                        }
                                        BarrelOutcome::NotBarrel => {
                                            return Some(ImportMatch::OwnerFile {
                                                path,
                                                owner: orig,
                                            });
                                        }
                                        BarrelOutcome::CapOrCycle => {}
                                    }
                                }
                            }
                        }
                    } else if *dots == 0 {
                        let top = module.split('.').next().unwrap_or("");
                        if is_known_python_external(top) {
                            saw_external = true;
                        }
                    }
                }
            }
        }
        saw_external.then_some(ImportMatch::External)
    }
}

fn extract_go_imports(tree: &Tree, data: &[u8]) -> RawBindings {
    let mut by_local: HashMap<String, String> = HashMap::new();
    let mut dot_imports: Vec<String> = Vec::new();
    let root = tree.root_node();
    let mut cursor = root.walk();
    for (idx, child) in root.named_children(&mut cursor).enumerate() {
        if idx >= MAX_AST_NODES {
            break;
        }
        if child.kind() != "import_declaration" {
            continue;
        }
        let mut stack = vec![child];
        while let Some(n) = stack.pop() {
            if n.kind() == "import_spec" {
                let Some(path_node) = n.child_by_field_name("path") else {
                    continue;
                };
                let Some(imp_path) = unquote_string(node_text(path_node, data)) else {
                    continue;
                };
                if let Some(name_node) = n.child_by_field_name("name") {
                    let alias = node_text(name_node, data);
                    if alias == "_" {
                        continue;
                    }
                    if alias == "." {
                        dot_imports.push(imp_path);
                        continue;
                    }
                    by_local.insert(alias.to_string(), imp_path);
                } else if let Some(local) = go_default_package_name(&imp_path) {
                    by_local.insert(local.to_string(), imp_path);
                }
                continue;
            }
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                stack.push(ch);
            }
        }
    }
    RawBindings::Go {
        by_local,
        dot_imports,
    }
}

fn go_default_package_name(import_path: &str) -> Option<&str> {
    let mut parts = import_path.rsplit('/');
    let last = parts.next()?;
    if last.starts_with('v')
        && last.len() >= 2
        && last[1..].bytes().all(|b| b.is_ascii_digit())
        && let Some(prev) = parts.next()
    {
        return Some(prev);
    }
    (!last.is_empty()).then_some(last)
}

fn discover_go_mod(e: &Engine, from_file: &Path) -> Option<GoMod> {
    let stop_root = canon_or_self(&e.ws.lookup_root(from_file));
    let mut cur = from_file.parent().map(canon_or_self);
    let mut hops = 0usize;
    while let Some(dir) = cur {
        if !e.ws.allowed(&dir) {
            break;
        }
        let cand = dir.join("go.mod");
        if let Some((canon, stamp)) = allowed_file_stamp(e, &cand) {
            let key = ManifestKey::GoMod(canon.clone(), stamp);
            if let Some(entry) = e.manifest_get(&key)
                && let ManifestEntry::GoMod(gm) = entry.as_ref()
            {
                return Some(gm.clone());
            }
            if let Ok(text) = fs::read_to_string(&canon)
                && let Some(module_path) = parse_go_mod_module(&text)
            {
                let gm = GoMod {
                    dir: canon.parent().unwrap_or(Path::new("")).to_path_buf(),
                    module_path,
                };
                let entry = Arc::new(ManifestEntry::GoMod(gm.clone()));
                let cost = entry.heap_bytes();
                e.manifest_insert(key, entry, cost);
                return Some(gm);
            }
        }
        if dir == stop_root || hops >= MAX_UPWARD_HOPS {
            break;
        }
        hops += 1;
        cur = dir.parent().map(Path::to_path_buf);
    }
    None
}

fn parse_go_mod_module(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or(line).trim();
        if let Some(rest) = line.strip_prefix("module")
            && rest.starts_with(char::is_whitespace)
        {
            let tok = rest.split_whitespace().next()?;
            let cleaned = tok.trim_matches('"');
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn has_go_work(e: &Engine, from_dir: &Path, stop_root: &Path) -> bool {
    allowed_file(e, &from_dir.join("go.work")).is_some()
        || allowed_file(e, &stop_root.join("go.work")).is_some()
}

impl FileImports {
    fn resolve_go_import(&mut self, e: &Engine, from_file: &Path, imp: &str) -> ResolvedTarget {
        if let Some(hit) = self.spec_memo.get(imp) {
            return hit.clone();
        }
        let go_mod = self
            .go_mod
            .get_or_insert_with(|| discover_go_mod(e, from_file))
            .clone();
        let stop_root = canon_or_self(&e.ws.lookup_root(from_file));
        let target = match go_mod {
            Some(gm) => {
                if imp == gm.module_path {
                    allowed_dir(e, &gm.dir)
                        .map(ResolvedTarget::Dir)
                        .unwrap_or(ResolvedTarget::Unresolved)
                } else if let Some(sub) = imp.strip_prefix(&gm.module_path)
                    && let Some(sub) = sub.strip_prefix('/')
                {
                    let dir = normalize_path(&gm.dir.join(sub));
                    allowed_dir(e, &dir)
                        .map(ResolvedTarget::Dir)
                        .unwrap_or(ResolvedTarget::Unresolved)
                } else {
                    let first = imp.split('/').next().unwrap_or("");
                    if !first.contains('.') {
                        ResolvedTarget::External
                    } else if has_go_work(e, &gm.dir, &stop_root) {
                        ResolvedTarget::Unresolved
                    } else {
                        ResolvedTarget::External
                    }
                }
            }
            None => {
                let local = normalize_path(&stop_root.join(imp));
                if let Some(d) = allowed_dir(e, &local) {
                    ResolvedTarget::Dir(d)
                } else if is_known_go_stdlib(imp) {
                    ResolvedTarget::External
                } else {
                    ResolvedTarget::Unresolved
                }
            }
        };
        self.spec_memo.insert(imp.to_string(), target.clone());
        target
    }
}

fn is_known_go_stdlib(imp: &str) -> bool {
    let top = imp.split('/').next().unwrap_or(imp);
    matches!(
        top,
        "archive"
            | "bufio"
            | "bytes"
            | "cmp"
            | "compress"
            | "container"
            | "context"
            | "crypto"
            | "database"
            | "debug"
            | "embed"
            | "encoding"
            | "errors"
            | "expvar"
            | "flag"
            | "fmt"
            | "go"
            | "hash"
            | "html"
            | "image"
            | "index"
            | "io"
            | "iter"
            | "log"
            | "maps"
            | "math"
            | "mime"
            | "net"
            | "os"
            | "path"
            | "plugin"
            | "reflect"
            | "regexp"
            | "runtime"
            | "slices"
            | "sort"
            | "strconv"
            | "strings"
            | "structs"
            | "sync"
            | "syscall"
            | "testing"
            | "text"
            | "time"
            | "unicode"
            | "unique"
            | "unsafe"
    )
}

fn is_known_rust_external(crate_name: &str) -> bool {
    RUST_KNOWN_EXTERNALS.binary_search(&crate_name).is_ok()
}

fn extract_rust_imports(tree: &Tree, data: &[u8]) -> RawBindings {
    let mut by_local: HashMap<String, Vec<RustBinding>> = HashMap::new();
    let mut inline_mods: Vec<RustInlineMod> = Vec::new();
    let mut has_root_wildcard = false;
    let mut fn_blocks: Vec<(Node<'_>, usize)> = Vec::new();

    let root = tree.root_node();
    let mut visited = 0usize;
    let mut stack = vec![(root, 0usize, (0usize, data.len()), 0usize)];
    while let Some((n, depth, scope, mod_depth)) = stack.pop() {
        visited += 1;
        if visited > MAX_AST_NODES || depth > 16 {
            continue;
        }
        match n.kind() {
            "use_declaration" => {
                if let Some(arg) = n.child_by_field_name("argument") {
                    let mut ctx = RustUseCtx {
                        data,
                        prefix: Vec::new(),
                        scope,
                        mod_depth,
                        has_wildcard: false,
                        out: &mut by_local,
                    };
                    collect_rust_use_tree(arg, false, 0, &mut ctx);
                    if mod_depth == 0 && ctx.has_wildcard {
                        has_root_wildcard = true;
                    }
                }
                continue;
            }
            "extern_crate_declaration" => {
                if let Some(name_n) = n.child_by_field_name("name") {
                    let crate_name = node_text(name_n, data).to_string();
                    let alias = n
                        .child_by_field_name("alias")
                        .map(|a| node_text(a, data).to_string())
                        .unwrap_or_else(|| crate_name.clone());
                    if !alias.is_empty() && alias != "_" {
                        by_local.entry(alias).or_default().push(RustBinding {
                            segs: vec![crate_name],
                            leading_colon: true,
                            scope_start: scope.0,
                            scope_end: scope.1,
                            mod_depth,
                        });
                    }
                }
                continue;
            }
            "mod_item" => {
                if let Some(body) = n.child_by_field_name("body")
                    && body.kind() == "declaration_list"
                {
                    let name = n
                        .child_by_field_name("name")
                        .map(|id| node_text(id, data).to_string())
                        .unwrap_or_default();
                    let next_mod_depth = mod_depth + 1;
                    if !name.is_empty() {
                        inline_mods.push(RustInlineMod {
                            name,
                            depth: next_mod_depth,
                            start: body.start_byte(),
                            end: body.end_byte(),
                        });
                    }
                    stack.push((
                        body,
                        depth + 1,
                        (body.start_byte(), body.end_byte()),
                        next_mod_depth,
                    ));
                }
                continue;
            }
            "function_item" => {
                if let Some(body) = n.child_by_field_name("body")
                    && body.kind() == "block"
                {
                    fn_blocks.push((body, mod_depth));
                }
                continue;
            }
            "impl_item" => {
                if let Some(body) = n.child_by_field_name("body")
                    && body.kind() == "declaration_list"
                {
                    let mut ic = body.walk();
                    for ch in body.named_children(&mut ic) {
                        if ch.kind() == "function_item"
                            && let Some(fb) = ch.child_by_field_name("body")
                            && fb.kind() == "block"
                        {
                            fn_blocks.push((fb, mod_depth));
                        }
                    }
                }
                continue;
            }
            "source_file" | "declaration_list" => {
                let mut c = n.walk();
                let kids: Vec<Node<'_>> = n.named_children(&mut c).collect();
                for ch in kids.into_iter().rev() {
                    stack.push((ch, depth + 1, scope, mod_depth));
                }
            }
            _ => {}
        }
    }

    let mut fn_scanned = 0usize;
    for (block, mod_depth) in fn_blocks {
        let scope = (block.start_byte(), block.end_byte());
        let mut c = block.walk();
        for ch in block.named_children(&mut c) {
            fn_scanned += 1;
            if fn_scanned > MAX_AST_NODES {
                break;
            }
            if ch.kind() == "use_declaration"
                && let Some(arg) = ch.child_by_field_name("argument")
            {
                let mut ctx = RustUseCtx {
                    data,
                    prefix: Vec::new(),
                    scope,
                    mod_depth,
                    has_wildcard: false,
                    out: &mut by_local,
                };
                collect_rust_use_tree(arg, false, 0, &mut ctx);
            }
        }
        if fn_scanned > MAX_AST_NODES {
            break;
        }
    }

    RawBindings::Rust {
        by_local,
        inline_mods,
        has_root_wildcard,
    }
}

fn flatten_rust_path(n: Node<'_>, data: &[u8], out: &mut Vec<String>, depth: usize) -> bool {
    if depth >= 16 {
        return false;
    }
    match n.kind() {
        "identifier" | "crate" | "self" | "super" | "metavariable" => {
            let t = node_text(n, data);
            if !t.is_empty() {
                out.push(t.to_string());
            }
            false
        }
        "scoped_identifier" => {
            let leading = match n.child_by_field_name("path") {
                Some(p) => flatten_rust_path(p, data, out, depth + 1),
                None => true,
            };
            if let Some(name) = n.child_by_field_name("name") {
                let t = node_text(name, data);
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
            leading
        }
        _ => false,
    }
}

struct RustUseCtx<'a> {
    data: &'a [u8],
    prefix: Vec<String>,
    scope: (usize, usize),
    mod_depth: usize,
    has_wildcard: bool,
    out: &'a mut HashMap<String, Vec<RustBinding>>,
}

fn collect_rust_use_tree(n: Node<'_>, leading_colon: bool, depth: usize, ctx: &mut RustUseCtx<'_>) {
    if depth >= 16 {
        return;
    }
    match n.kind() {
        "identifier" | "crate" | "self" | "super" => {
            let name = node_text(n, ctx.data);
            if name == "self" {
                if let Some(local) = ctx.prefix.last().cloned() {
                    ctx.out.entry(local).or_default().push(RustBinding {
                        segs: ctx.prefix.clone(),
                        leading_colon,
                        scope_start: ctx.scope.0,
                        scope_end: ctx.scope.1,
                        mod_depth: ctx.mod_depth,
                    });
                }
            } else if !name.is_empty() && name != "_" {
                let mut segs = ctx.prefix.clone();
                segs.push(name.to_string());
                ctx.out
                    .entry(name.to_string())
                    .or_default()
                    .push(RustBinding {
                        segs,
                        leading_colon,
                        scope_start: ctx.scope.0,
                        scope_end: ctx.scope.1,
                        mod_depth: ctx.mod_depth,
                    });
            }
        }
        "scoped_identifier" => {
            let mut segs = ctx.prefix.clone();
            let lc = flatten_rust_path(n, ctx.data, &mut segs, 0) || leading_colon;
            if let Some(local) = segs.last().cloned()
                && local != "_"
            {
                ctx.out.entry(local).or_default().push(RustBinding {
                    segs,
                    leading_colon: lc,
                    scope_start: ctx.scope.0,
                    scope_end: ctx.scope.1,
                    mod_depth: ctx.mod_depth,
                });
            }
        }
        "use_as_clause" => {
            let Some(path_n) = n.child_by_field_name("path") else {
                return;
            };
            let Some(alias_n) = n.child_by_field_name("alias") else {
                return;
            };
            let alias = node_text(alias_n, ctx.data);
            if alias.is_empty() || alias == "_" {
                return;
            }
            let mut segs = ctx.prefix.clone();
            let lc = flatten_rust_path(path_n, ctx.data, &mut segs, 0) || leading_colon;
            if segs.last().is_some_and(|s| s == "self") {
                segs.pop();
            }
            if !segs.is_empty() {
                ctx.out
                    .entry(alias.to_string())
                    .or_default()
                    .push(RustBinding {
                        segs,
                        leading_colon: lc,
                        scope_start: ctx.scope.0,
                        scope_end: ctx.scope.1,
                        mod_depth: ctx.mod_depth,
                    });
            }
        }
        "use_list" => {
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                collect_rust_use_tree(ch, leading_colon, depth + 1, ctx);
            }
        }
        "scoped_use_list" => {
            let saved = ctx.prefix.len();
            let lc = match n.child_by_field_name("path") {
                Some(p) => flatten_rust_path(p, ctx.data, &mut ctx.prefix, 0) || leading_colon,
                None => true,
            };
            if let Some(list) = n.child_by_field_name("list") {
                collect_rust_use_tree(list, lc, depth + 1, ctx);
            }
            ctx.prefix.truncate(saved);
        }
        "use_wildcard" => {
            ctx.has_wildcard = true;
        }
        _ => {}
    }
}

fn load_cargo_workspace(e: &Engine, from_file: &Path) -> Option<CargoWorkspace> {
    let stop_root = canon_or_self(&e.ws.lookup_root(from_file));
    let mut cur = from_file.parent().map(canon_or_self);
    let mut hops = 0usize;
    let mut cargo_tomls = Vec::new();
    while let Some(dir) = cur {
        if !e.ws.allowed(&dir) {
            break;
        }
        let cand = dir.join("Cargo.toml");
        if let Some(stamped) = allowed_file_stamp(e, &cand) {
            cargo_tomls.push(stamped);
        }
        if dir == stop_root || hops >= MAX_UPWARD_HOPS {
            break;
        }
        hops += 1;
        cur = dir.parent().map(Path::to_path_buf);
    }
    let (root_canon, root_stamp) = cargo_tomls.last()?.clone();
    let local_meta = (cargo_tomls.len() > 1).then(|| cargo_tomls[0].clone());
    let key = ManifestKey::CargoWorkspace(root_canon.clone(), root_stamp, local_meta.clone());
    if let Some(entry) = e.manifest_get(&key)
        && let ManifestEntry::CargoWorkspace(cw) = entry.as_ref()
    {
        return Some(cw.clone());
    }

    let mut crates: HashMap<String, PathBuf> = HashMap::new();
    let mut deps: HashSet<String> = HashSet::new();
    let root_dir = root_canon.parent().unwrap_or(Path::new(""));
    if let Ok(text) = fs::read_to_string(&root_canon) {
        if let Some(name) = parse_cargo_crate_name(&text) {
            let src = root_dir.join("src");
            let crate_dir = allowed_dir(e, &src).unwrap_or_else(|| root_dir.to_path_buf());
            crates.insert(name, crate_dir);
        }
        parse_cargo_dependencies(&text, &mut deps);
        let members = parse_cargo_workspace_members(&text);
        let mut ctx = ExpandCtx {
            e,
            root: root_dir,
            neg_set: None,
            visited_dirs: 0,
            out: Vec::new(),
        };
        for pat in &members {
            if let Some(segs) = sanitize_pattern_segments(pat) {
                expand_dir_pattern(&mut ctx, "", &segs, 0);
            }
        }
        ctx.out.sort();
        ctx.out.dedup();
        for rel in ctx.out {
            let mdir = root_dir.join(&rel);
            if let Some((mcanon, _)) = allowed_file_stamp(e, &mdir.join("Cargo.toml"))
                && let Ok(mtext) = fs::read_to_string(&mcanon)
                && let Some(name) = parse_cargo_crate_name(&mtext)
            {
                let src = mdir.join("src");
                let crate_dir = allowed_dir(e, &src).unwrap_or_else(|| canon_or_self(&mdir));
                crates.insert(name, crate_dir);
            }
        }
    }
    if let Some((local_canon, _)) = local_meta
        && let Ok(ltext) = fs::read_to_string(&local_canon)
    {
        parse_cargo_dependencies(&ltext, &mut deps);
        if let Some(name) = parse_cargo_crate_name(&ltext) {
            let ldir = local_canon.parent().unwrap_or(Path::new(""));
            let src = ldir.join("src");
            let crate_dir = allowed_dir(e, &src).unwrap_or_else(|| ldir.to_path_buf());
            crates.insert(name, crate_dir);
        }
    }
    for k in crates.keys() {
        deps.remove(k);
    }
    let cw = CargoWorkspace { crates, deps };
    let entry = Arc::new(ManifestEntry::CargoWorkspace(cw.clone()));
    let cost = entry.heap_bytes();
    e.manifest_insert(key, entry, cost);
    Some(cw)
}

fn parse_cargo_crate_name(text: &str) -> Option<String> {
    let mut section = "";
    let mut pkg_name: Option<String> = None;
    let mut lib_name: Option<String> = None;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line.trim_matches(|c| c == '[' || c == ']').trim();
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.trim() == "name"
            && let Some(val) = unquote_string(v.trim())
        {
            let ident = val.replace('-', "_");
            match section {
                "lib" => lib_name = Some(ident),
                "package" => pkg_name = Some(ident),
                _ => {}
            }
        }
    }
    lib_name.or(pkg_name)
}

fn is_cargo_dep_section(section: &str) -> bool {
    matches!(
        section,
        "dependencies" | "dev-dependencies" | "build-dependencies" | "workspace.dependencies"
    ) || section.ends_with(".dependencies")
        || section.ends_with(".dev-dependencies")
        || section.ends_with(".build-dependencies")
}

fn parse_cargo_dependencies(text: &str, deps: &mut HashSet<String>) {
    let mut section = "";
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line.trim_matches(|c| c == '[' || c == ']').trim();
            for prefix in [
                "dependencies.",
                "dev-dependencies.",
                "build-dependencies.",
                "workspace.dependencies.",
            ] {
                if let Some(rest) = section.strip_prefix(prefix) {
                    let dep = rest
                        .split('.')
                        .next()
                        .unwrap_or("")
                        .trim_matches(|c| c == '"' || c == '\'');
                    if !dep.is_empty() {
                        deps.insert(dep.replace('-', "_"));
                    }
                }
            }
            continue;
        }
        if !is_cargo_dep_section(section) {
            continue;
        }
        if let Some((k, _)) = line.split_once('=') {
            let key = k
                .trim()
                .split('.')
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == '"' || c == '\'');
            if !key.is_empty() && !key.starts_with('[') {
                deps.insert(key.replace('-', "_"));
            }
        }
    }
}

fn parse_cargo_workspace_members(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_workspace = false;
    let mut in_members = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_workspace = line.trim_matches(|c| c == '[' || c == ']').trim() == "workspace";
            in_members = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        let scan = if !in_members {
            if let Some((k, v)) = line.split_once('=')
                && k.trim() == "members"
            {
                in_members = true;
                v.trim()
            } else {
                continue;
            }
        } else {
            line
        };
        let bytes = scan.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if matches!(bytes[i], b'"' | b'\'') {
                let quote = bytes[i];
                let start = i + 1;
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else {
                        i += 1;
                    }
                }
                if i < bytes.len() {
                    let s = &scan[start..i];
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        if scan.contains(']') {
            in_members = false;
        }
    }
    out
}

fn rust_crate_src_root(e: &Engine, from_file: &Path) -> PathBuf {
    let stop_root = canon_or_self(&e.ws.lookup_root(from_file));
    let mut cur = from_file.parent().map(canon_or_self);
    let mut hops = 0usize;
    while let Some(dir) = cur {
        if !e.ws.allowed(&dir) {
            break;
        }
        if allowed_file(e, &dir.join("Cargo.toml")).is_some() {
            return allowed_dir(e, &dir.join("src")).unwrap_or(dir);
        }
        if dir.file_name().and_then(|s| s.to_str()) == Some("src") {
            return dir;
        }
        if dir == stop_root || hops >= MAX_UPWARD_HOPS {
            break;
        }
        hops += 1;
        cur = dir.parent().map(Path::to_path_buf);
    }
    allowed_dir(e, &stop_root.join("src")).unwrap_or(stop_root)
}

fn rust_child_mod_dir(from_file: &Path) -> PathBuf {
    let parent = from_file.parent().unwrap_or(Path::new(""));
    let fname = from_file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if matches!(fname, "mod.rs" | "lib.rs" | "main.rs") {
        parent.to_path_buf()
    } else {
        let stem = from_file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        parent.join(stem)
    }
}

fn probe_rust_mod_file(e: &Engine, dir: &Path, seg: &str) -> Option<PathBuf> {
    let rs_cand = dir.join(format!("{seg}.rs"));
    if let Some(canon) = allowed_file(e, &rs_cand)
        && rs_cand.file_name() == canon.file_name()
    {
        return Some(canon);
    }
    let sub_dir = dir.join(seg);
    if let Some(dir_canon) = allowed_dir(e, &sub_dir)
        && sub_dir.file_name() == dir_canon.file_name()
    {
        return allowed_file(e, &dir_canon.join("mod.rs"));
    }
    None
}

enum RustTarget {
    ModuleFile(PathBuf),
    SymbolInFile { path: PathBuf, symbol: String },
    InlineOwner { path: PathBuf, owner: String },
    External,
    Unresolved,
}

fn resolve_rust_rel_segments(e: &Engine, base_dir: &Path, segs: &[&str]) -> RustTarget {
    if segs.is_empty() {
        for root_file in ["mod.rs", "lib.rs", "main.rs"] {
            if let Some(canon) = allowed_file(e, &base_dir.join(root_file)) {
                return RustTarget::ModuleFile(canon);
            }
        }
        return RustTarget::Unresolved;
    }
    let mut dir = base_dir.to_path_buf();
    let mut last_file: Option<PathBuf> = None;
    for (idx, seg) in segs.iter().enumerate() {
        if let Some(mod_file) = probe_rust_mod_file(e, &dir, seg) {
            if idx + 1 == segs.len() {
                return RustTarget::ModuleFile(mod_file);
            }
            last_file = Some(mod_file);
            dir = dir.join(seg);
            continue;
        }
        if idx + 1 == segs.len() {
            if let Some(f) = last_file {
                return RustTarget::SymbolInFile {
                    path: f,
                    symbol: (*seg).to_string(),
                };
            }
            if idx == 0 {
                for root_file in ["mod.rs", "lib.rs", "main.rs"] {
                    if let Some(canon) = allowed_file(e, &base_dir.join(root_file)) {
                        return RustTarget::SymbolInFile {
                            path: canon,
                            symbol: (*seg).to_string(),
                        };
                    }
                }
            }
        }
        return RustTarget::Unresolved;
    }
    RustTarget::Unresolved
}

fn file_defines_top_symbol(e: &Engine, path: &Path, sym: &str) -> bool {
    if !e.ws.allowed(path) {
        return false;
    }
    let Ok(src) = e.load_text(path) else {
        return false;
    };
    e.outline(&src).is_some_and(|o| {
        o.symbols
            .iter()
            .any(|s| s.name == sym && s.parent.is_none())
    })
}

struct RustResolveCtx<'a> {
    mod_depth: usize,
    inline_mods: &'a [RustInlineMod],
}

fn resolve_rust_in_same_file(
    e: &Engine,
    from_file: &Path,
    rest: &[&str],
    target_depth: usize,
    inline_mods: &[RustInlineMod],
) -> RustTarget {
    let Some(canon_from) = allowed_file(e, from_file) else {
        return RustTarget::Unresolved;
    };
    if rest.is_empty() {
        return RustTarget::ModuleFile(canon_from);
    }
    if target_depth == 0 {
        let child_dir = rust_child_mod_dir(&canon_from);
        if probe_rust_mod_file(e, &child_dir, rest[0]).is_some() {
            return resolve_rust_rel_segments(e, &child_dir, rest);
        }
    }
    let child_depth = target_depth + 1;
    let is_inline_mod = inline_mods
        .iter()
        .any(|m| m.depth == child_depth && m.name == rest[0]);
    if is_inline_mod {
        if rest.len() == 1 {
            return RustTarget::InlineOwner {
                path: canon_from,
                owner: rest[0].to_string(),
            };
        }
        return RustTarget::InlineOwner {
            path: canon_from,
            owner: rest[rest.len() - 2].to_string(),
        };
    }
    if rest.len() == 1 {
        return RustTarget::SymbolInFile {
            path: canon_from,
            symbol: rest[0].to_string(),
        };
    }
    RustTarget::Unresolved
}

fn resolve_rust_segments(
    e: &Engine,
    from_file: &Path,
    segs: &[&str],
    leading_colon: bool,
    rctx: RustResolveCtx<'_>,
) -> RustTarget {
    let Some(&first) = segs.first() else {
        return RustTarget::Unresolved;
    };
    let is_std_crate = matches!(first, "std" | "core" | "alloc" | "proc_macro" | "test");
    match first {
        "crate" => {
            let src_root = rust_crate_src_root(e, from_file);
            resolve_rust_rel_segments(e, &src_root, &segs[1..])
        }
        "self" => {
            resolve_rust_in_same_file(e, from_file, &segs[1..], rctx.mod_depth, rctx.inline_mods)
        }
        "super" => {
            let super_count = segs.iter().take_while(|&&s| s == "super").count();
            let rest = &segs[super_count..];
            if super_count <= rctx.mod_depth {
                let target_depth = rctx.mod_depth - super_count;
                return resolve_rust_in_same_file(
                    e,
                    from_file,
                    rest,
                    target_depth,
                    rctx.inline_mods,
                );
            }
            let file_supers = super_count - rctx.mod_depth;
            let fname = from_file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let Some(mut dir) = from_file.parent().map(canon_or_self) else {
                return RustTarget::Unresolved;
            };
            if !e.ws.allowed(&dir) {
                return RustTarget::Unresolved;
            }
            let pops = if matches!(fname, "mod.rs" | "lib.rs" | "main.rs") {
                file_supers
            } else {
                file_supers.saturating_sub(1)
            };
            for _ in 0..pops {
                if !dir.pop() || !e.ws.allowed(&dir) {
                    return RustTarget::Unresolved;
                }
            }
            resolve_rust_rel_segments(e, &dir, rest)
        }
        _ => {
            let cw = load_cargo_workspace(e, from_file);
            if let Some(cw) = &cw
                && let Some(src_root) = cw.crates.get(first)
            {
                return resolve_rust_rel_segments(e, src_root, &segs[1..]);
            }
            if !leading_colon {
                if let Some(canon_from) = allowed_file(e, from_file) {
                    let same = resolve_rust_in_same_file(
                        e,
                        &canon_from,
                        segs,
                        rctx.mod_depth,
                        rctx.inline_mods,
                    );
                    if matches!(
                        same,
                        RustTarget::InlineOwner { .. } | RustTarget::ModuleFile(_)
                    ) || matches!(&same, RustTarget::SymbolInFile { path, .. } if *path != canon_from)
                    {
                        return same;
                    }
                }
                let parent = from_file.parent().unwrap_or(Path::new(""));
                let child_dir = rust_child_mod_dir(from_file);
                let src_root = rust_crate_src_root(e, from_file);
                for base in [child_dir.as_path(), parent, src_root.as_path()] {
                    if probe_rust_mod_file(e, base, first).is_none() {
                        continue;
                    }
                    let strict = is_std_crate || base == src_root.as_path();
                    match resolve_rust_rel_segments(e, base, segs) {
                        RustTarget::SymbolInFile { path, symbol }
                            if !strict || file_defines_top_symbol(e, &path, &symbol) =>
                        {
                            return RustTarget::SymbolInFile { path, symbol };
                        }
                        RustTarget::ModuleFile(path) if !strict => {
                            return RustTarget::ModuleFile(path);
                        }
                        _ => {}
                    }
                }
            }
            if is_std_crate
                || cw.as_ref().is_some_and(|w| w.deps.contains(first))
                || is_known_rust_external(first)
                || leading_colon
            {
                RustTarget::External
            } else {
                RustTarget::Unresolved
            }
        }
    }
}

fn chase_rust_reexport(
    e: &Engine,
    file: &Path,
    sym: &str,
    depth: usize,
    visiting: &mut HashSet<(PathBuf, String)>,
    memo: &mut BarrelMemo,
) -> BarrelOutcome {
    let Ok(canon) = fs::canonicalize(file) else {
        return BarrelOutcome::CapOrCycle;
    };
    if !e.ws.allowed(&canon) {
        return BarrelOutcome::CapOrCycle;
    }
    let memo_key = (canon.clone(), sym.to_string());
    if let Some(hit) = memo.get(&memo_key) {
        return match hit {
            Some((p, s)) => BarrelOutcome::Found(p.clone(), s.clone()),
            None => BarrelOutcome::CapOrCycle,
        };
    }
    if e.limits.expired() || !visiting.insert(memo_key.clone()) {
        return BarrelOutcome::CapOrCycle;
    }
    let Ok(src) = e.load_text(&canon) else {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    };
    if let Some(o) = e.outline(&src)
        && o.symbols
            .iter()
            .any(|s| s.name == sym && s.parent.is_none())
    {
        visiting.remove(&memo_key);
        let res = (canon, Some(sym.to_string()));
        memo.insert(memo_key, Some(res.clone()));
        return BarrelOutcome::Found(res.0, res.1);
    }
    if depth >= MAX_BARREL_DEPTH {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    }
    let Some(tree) = outline::parse_tree_bounded(LangId::Rust, &src.data, Some(&e.limits)) else {
        visiting.remove(&memo_key);
        return BarrelOutcome::CapOrCycle;
    };
    let RawBindings::Rust {
        by_local,
        inline_mods,
        has_root_wildcard,
    } = extract_rust_imports(&tree, &src.data)
    else {
        visiting.remove(&memo_key);
        return BarrelOutcome::NotBarrel;
    };
    let Some(bindings) = by_local.get(sym) else {
        visiting.remove(&memo_key);
        return if has_root_wildcard {
            BarrelOutcome::CapOrCycle
        } else {
            BarrelOutcome::NotBarrel
        };
    };
    for b in bindings {
        if b.mod_depth != 0 || b.scope_start != 0 {
            continue;
        }
        let seg_refs: Vec<&str> = b.segs.iter().map(String::as_str).collect();
        let rctx = RustResolveCtx {
            mod_depth: 0,
            inline_mods: &inline_mods,
        };
        if let RustTarget::SymbolInFile { path, symbol } =
            resolve_rust_segments(e, &canon, &seg_refs, b.leading_colon, rctx)
        {
            let outcome = chase_rust_reexport(e, &path, &symbol, depth + 1, visiting, memo);
            visiting.remove(&memo_key);
            return match outcome {
                BarrelOutcome::Found(p, s) => {
                    memo.insert(memo_key, Some((p.clone(), s.clone())));
                    BarrelOutcome::Found(p, s)
                }
                BarrelOutcome::NotBarrel => BarrelOutcome::NotBarrel,
                BarrelOutcome::CapOrCycle => BarrelOutcome::CapOrCycle,
            };
        }
    }
    visiting.remove(&memo_key);
    if visiting.is_empty() {
        memo.insert(memo_key, None);
    }
    BarrelOutcome::CapOrCycle
}

impl FileImports {
    fn rust_inline_mods(&self) -> &[RustInlineMod] {
        match &self.raw {
            RawBindings::Rust { inline_mods, .. } => inline_mods,
            _ => &[],
        }
    }

    fn rust_inline_depth_at(&self, pos: usize) -> usize {
        self.rust_inline_mods()
            .iter()
            .filter(|m| pos >= m.start && pos <= m.end)
            .map(|m| m.depth)
            .max()
            .unwrap_or(0)
    }

    fn rust_binding_at(&self, name: &str, pos: usize) -> Option<RustBinding> {
        let RawBindings::Rust { by_local, .. } = &self.raw else {
            return None;
        };
        let list = by_local.get(name)?;
        list.iter()
            .filter(|b| pos >= b.scope_start && pos <= b.scope_end)
            .min_by_key(|b| b.scope_end.saturating_sub(b.scope_start))
            .cloned()
    }

    fn resolve_rust_unqualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        binding: &RustBinding,
        competing: bool,
    ) -> Option<ImportMatch> {
        let segs: Vec<&str> = binding.segs.iter().map(String::as_str).collect();
        let rctx = RustResolveCtx {
            mod_depth: binding.mod_depth,
            inline_mods: self.rust_inline_mods(),
        };
        match resolve_rust_segments(e, from_file, &segs, binding.leading_colon, rctx) {
            RustTarget::External => Some(ImportMatch::External),
            RustTarget::InlineOwner { path, owner } if competing => {
                Some(ImportMatch::OwnerFile { path, owner })
            }
            RustTarget::SymbolInFile { path, symbol } => {
                let mut visiting = HashSet::new();
                match chase_rust_reexport(
                    e,
                    &path,
                    &symbol,
                    0,
                    &mut visiting,
                    &mut self.barrel_memo,
                ) {
                    BarrelOutcome::Found(p, s) => Some(ImportMatch::Symbol { path: p, symbol: s }),
                    BarrelOutcome::NotBarrel if competing => Some(ImportMatch::Symbol {
                        path,
                        symbol: Some(symbol),
                    }),
                    BarrelOutcome::NotBarrel | BarrelOutcome::CapOrCycle => None,
                }
            }
            RustTarget::ModuleFile(path) if competing => {
                Some(ImportMatch::Symbol { path, symbol: None })
            }
            _ => None,
        }
    }

    fn resolve_rust_qualified(
        &mut self,
        e: &Engine,
        from_file: &Path,
        site: QualifiedSite<'_>,
    ) -> Option<ImportMatch> {
        let root = site.chain_segs[0];
        let site_depth = self.rust_inline_depth_at(site.pos);
        if site.is_path && matches!(root, "std" | "core" | "alloc" | "proc_macro" | "test") {
            let mut full: Vec<&str> = site.chain_segs.to_vec();
            full.push(site.member);
            let rctx = RustResolveCtx {
                mod_depth: site_depth,
                inline_mods: self.rust_inline_mods(),
            };
            return match resolve_rust_segments(e, from_file, &full, false, rctx) {
                RustTarget::External => Some(ImportMatch::External),
                RustTarget::SymbolInFile { path, symbol } if site.competing => {
                    Some(ImportMatch::ModuleFile {
                        path,
                        symbol: Some(symbol),
                    })
                }
                _ => None,
            };
        }
        if site.is_path && matches!(root, "crate" | "self" | "super") {
            if !site.competing {
                return None;
            }
            let mut full: Vec<&str> = site.chain_segs.to_vec();
            full.push(site.member);
            let rctx = RustResolveCtx {
                mod_depth: site_depth,
                inline_mods: self.rust_inline_mods(),
            };
            match resolve_rust_segments(e, from_file, &full, false, rctx) {
                RustTarget::InlineOwner { path, owner } => {
                    return Some(ImportMatch::OwnerFile { path, owner });
                }
                RustTarget::SymbolInFile { path, symbol } => {
                    let mut visiting = HashSet::new();
                    match chase_rust_reexport(
                        e,
                        &path,
                        &symbol,
                        0,
                        &mut visiting,
                        &mut self.barrel_memo,
                    ) {
                        BarrelOutcome::Found(p, s) => {
                            return Some(ImportMatch::ModuleFile { path: p, symbol: s });
                        }
                        BarrelOutcome::NotBarrel => {
                            return Some(ImportMatch::ModuleFile {
                                path,
                                symbol: Some(symbol),
                            });
                        }
                        BarrelOutcome::CapOrCycle => return None,
                    }
                }
                RustTarget::ModuleFile(path) => {
                    return Some(ImportMatch::ModuleFile { path, symbol: None });
                }
                _ => {
                    let rctx = RustResolveCtx {
                        mod_depth: site_depth,
                        inline_mods: self.rust_inline_mods(),
                    };
                    if let RustTarget::SymbolInFile { path, symbol } =
                        resolve_rust_segments(e, from_file, site.chain_segs, false, rctx)
                    {
                        return Some(ImportMatch::OwnerFile {
                            path,
                            owner: symbol,
                        });
                    }
                    return None;
                }
            }
        }

        let Some(binding) = self.rust_binding_at(root, site.pos) else {
            if site.is_path {
                let mut full: Vec<&str> = site.chain_segs.to_vec();
                full.push(site.member);
                let rctx = RustResolveCtx {
                    mod_depth: site_depth,
                    inline_mods: self.rust_inline_mods(),
                };
                match resolve_rust_segments(e, from_file, &full, false, rctx) {
                    RustTarget::External => return Some(ImportMatch::External),
                    RustTarget::InlineOwner { path, owner } if site.competing => {
                        return Some(ImportMatch::OwnerFile { path, owner });
                    }
                    RustTarget::SymbolInFile { path, symbol } if site.competing => {
                        return Some(ImportMatch::ModuleFile {
                            path,
                            symbol: Some(symbol),
                        });
                    }
                    RustTarget::ModuleFile(path) if site.competing => {
                        return Some(ImportMatch::ModuleFile { path, symbol: None });
                    }
                    _ => {}
                }
            }
            return None;
        };
        let mut full_owned = binding.segs.clone();
        for &seg in &site.chain_segs[1..] {
            full_owned.push(seg.to_string());
        }
        let full_refs: Vec<&str> = full_owned.iter().map(String::as_str).collect();
        let rctx = RustResolveCtx {
            mod_depth: binding.mod_depth,
            inline_mods: self.rust_inline_mods(),
        };
        match resolve_rust_segments(e, from_file, &full_refs, binding.leading_colon, rctx) {
            RustTarget::External => Some(ImportMatch::External),
            RustTarget::InlineOwner { path, owner } if site.competing => {
                Some(ImportMatch::OwnerFile { path, owner })
            }
            RustTarget::ModuleFile(path) if site.competing => {
                let mut visiting = HashSet::new();
                match chase_rust_reexport(
                    e,
                    &path,
                    site.member,
                    0,
                    &mut visiting,
                    &mut self.barrel_memo,
                ) {
                    BarrelOutcome::Found(p, s) => {
                        Some(ImportMatch::ModuleFile { path: p, symbol: s })
                    }
                    BarrelOutcome::NotBarrel => {
                        Some(ImportMatch::ModuleFile { path, symbol: None })
                    }
                    BarrelOutcome::CapOrCycle => None,
                }
            }
            RustTarget::SymbolInFile { path, symbol } if site.competing => {
                Some(ImportMatch::OwnerFile {
                    path,
                    owner: symbol,
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::workspace::Workspace;

    fn mk_engine(dir: &Path) -> Engine {
        let ws = Workspace::new(vec![dir.to_path_buf()], false, false).unwrap();
        Engine::new(ws, Config::default())
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("speedread-imports-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn jsonc_stripping_preserves_strings_and_drops_comments_and_trailing_commas() {
        let raw = r#"{
            // line comment with "quotes"
            "url": "https://example.com//a/*b*/",
            /* block comment
               spanning lines */
            "arr": [1, 2, 3,],
            "obj": { "k": "v,", },
        }"#;
        let stripped = strip_jsonc(raw);
        let val: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(val["url"], "https://example.com//a/*b*/");
        assert_eq!(val["arr"].as_array().unwrap().len(), 3);
        assert_eq!(val["obj"]["k"], "v,");
    }

    #[test]
    fn jsonc_unclosed_block_comment_does_not_panic() {
        let raw = r#"{"a": 1} /* unterminated"#;
        let val: Value = serde_json::from_str(&strip_jsonc(raw)).unwrap();
        assert_eq!(val["a"], 1);
    }

    #[test]
    fn normalize_path_handles_leading_parent_and_root_clamping() {
        assert_eq!(normalize_path(Path::new("/a/../../b")), PathBuf::from("/b"));
        assert_eq!(
            normalize_path(Path::new("../../a/b/../c")),
            PathBuf::from("../../a/c")
        );
        assert_eq!(
            normalize_path(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
    }

    #[test]
    fn cyclic_subpath_imports_do_not_overflow_stack() {
        let dir = temp_dir("cyclic-hash-imports");
        fs::write(
            dir.join("package.json"),
            r##"{
  "name": "cycle-pkg",
  "imports": {
    "#a": "#b",
    "#b": "#a",
    "#loop": "#loop"
  }
}"##,
        )
        .unwrap();
        let app = dir.join("src/app.ts");
        fs::create_dir_all(app.parent().unwrap()).unwrap();
        fs::write(&app, "").unwrap();
        let e = mk_engine(&dir);
        let mut ts_cfg = None;
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "#a", &mut ts_cfg, 0),
            ResolvedTarget::Unresolved
        );
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "#loop", &mut ts_cfg, 0),
            ResolvedTarget::Unresolved
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cyclic_tsconfig_extends_terminates_cleanly() {
        let dir = temp_dir("cyclic-tsconfig");
        fs::write(
            dir.join("tsconfig.a.json"),
            r#"{"extends": "./tsconfig.b.json"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("tsconfig.b.json"),
            r#"{"extends": "./tsconfig.a.json"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("tsconfig.json"),
            r#"{"extends": "./tsconfig.a.json"}"#,
        )
        .unwrap();
        let e = mk_engine(&dir);
        let mut visits = 0;
        let mut visiting = HashSet::new();
        let eff = effective_tsconfig(
            &e,
            &dir.join("tsconfig.json"),
            0,
            &mut visits,
            &mut visiting,
        );
        assert!(eff.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cyclic_barrel_reexports_terminate_cleanly() {
        let dir = temp_dir("cyclic-barrel");
        fs::write(dir.join("a.ts"), "export * from \"./b\";\n").unwrap();
        fs::write(dir.join("b.ts"), "export * from \"./a\";\n").unwrap();
        let e = mk_engine(&dir);
        let mut visiting = HashSet::new();
        let mut memo = HashMap::new();
        let outcome = chase_js_barrel(
            &e,
            &dir.join("a.ts"),
            Some("missing"),
            0,
            &mut visiting,
            &mut memo,
        );
        assert!(matches!(outcome, BarrelOutcome::CapOrCycle));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pnpm_workspace_yaml_parser_handles_quotes_comments_and_negations() {
        let yaml = "\
packages:
  - 'packages/*' # core packages
  - \"apps/*\"
  - tooling/*
  - '!**/fixtures/**'
ignored:
  - nope/*
";
        assert_eq!(
            parse_pnpm_workspace_yaml(yaml),
            vec!["packages/*", "apps/*", "tooling/*", "!**/fixtures/**"]
        );
    }

    #[test]
    fn cargo_workspace_members_supports_single_and_double_quotes() {
        let toml = "\
[workspace]
members = [
    'crates/*',
    \"tools/cli\",
]
";
        assert_eq!(
            parse_cargo_workspace_members(toml),
            vec!["crates/*", "tools/cli"]
        );
    }

    #[test]
    fn manifest_cache_ceiling_is_strictly_under_256_kib() {
        const { assert!(MANIFEST_CACHE_BYTES < 256 * 1024) };
    }

    #[test]
    fn known_external_tables_are_strictly_sorted() {
        assert!(
            PYTHON_KNOWN_EXTERNALS.windows(2).all(|w| w[0] < w[1]),
            "PYTHON_KNOWN_EXTERNALS must be sorted for binary_search"
        );
        assert!(
            RUST_KNOWN_EXTERNALS.windows(2).all(|w| w[0] < w[1]),
            "RUST_KNOWN_EXTERNALS must be sorted for binary_search"
        );
    }

    #[test]
    fn pnpm_workspace_and_built_dist_prefer_runtime_source_over_dist_and_dts() {
        let dir = temp_dir("pnpm-built-dist");
        fs::write(
            dir.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/**'\n  - '!**/fixtures/**'\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("packages/ui/src")).unwrap();
        fs::create_dir_all(dir.join("packages/ui/dist/esm")).unwrap();
        fs::create_dir_all(dir.join("packages/ui/dist/types")).unwrap();
        fs::create_dir_all(dir.join("packages/fixtures/bad")).unwrap();
        fs::create_dir_all(dir.join("apps/web/src")).unwrap();
        fs::write(
            dir.join("packages/ui/package.json"),
            r#"{
  "name": "@demo/ui",
  "exports": {
    ".": {
      "types": "./dist/types/index.d.ts",
      "import": "./dist/esm/index.js"
    }
  }
}"#,
        )
        .unwrap();
        fs::write(
            dir.join("packages/ui/dist/esm/index.js"),
            "export function render() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("packages/ui/dist/types/index.d.ts"),
            "export declare function render(): void;\n",
        )
        .unwrap();
        fs::write(
            dir.join("packages/ui/src/index.ts"),
            "export function render(): void {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("packages/fixtures/bad/package.json"),
            r#"{"name": "@demo/fixture"}"#,
        )
        .unwrap();
        let app_file = dir.join("apps/web/src/main.ts");
        fs::write(
            &app_file,
            "import { render } from \"@demo/ui\";\nrender();\n",
        )
        .unwrap();

        let e = mk_engine(&dir);
        let mut ts_cfg = None;
        let resolved = resolve_js_specifier_uncached(&e, &app_file, "@demo/ui", &mut ts_cfg, 0);
        assert_eq!(
            resolved,
            ResolvedTarget::File(dir.join("packages/ui/src/index.ts"))
        );
        let ws = load_workspace_packages(&e, &app_file);
        assert!(ws.by_name.contains_key("@demo/ui"));
        assert!(!ws.by_name.contains_key("@demo/fixture"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tsconfig_base_url_fallback_longest_wildcard_and_alias_not_external() {
        let dir = temp_dir("tsconfig-baseurl");
        fs::create_dir_all(dir.join("src/utils")).unwrap();
        fs::create_dir_all(dir.join("packages/a/src")).unwrap();
        fs::create_dir_all(dir.join("packages/specific/src")).unwrap();
        fs::write(
            dir.join("tsconfig.json"),
            r#"{
  "compilerOptions": {
    "baseUrl": "src",
    "paths": {
      "@pkg/*": ["../packages/a/src/*"],
      "@pkg/sub/*": ["../packages/specific/src/*"]
    }
  }
}"#,
        )
        .unwrap();
        fs::write(dir.join("src/utils/fmt.ts"), "export function fmt() {}\n").unwrap();
        fs::write(dir.join("packages/a/src/x.ts"), "export function x() {}\n").unwrap();
        fs::write(
            dir.join("packages/specific/src/y.ts"),
            "export function y() {}\n",
        )
        .unwrap();
        let app = dir.join("src/index.ts");
        fs::write(&app, "").unwrap();

        let e = mk_engine(&dir);
        let mut ts_cfg = None;
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "utils/fmt", &mut ts_cfg, 0),
            ResolvedTarget::File(dir.join("src/utils/fmt.ts"))
        );
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "@pkg/sub/y", &mut ts_cfg, 0),
            ResolvedTarget::File(dir.join("packages/specific/src/y.ts"))
        );
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "@pkg/x", &mut ts_cfg, 0),
            ResolvedTarget::File(dir.join("packages/a/src/x.ts"))
        );
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "react", &mut ts_cfg, 0),
            ResolvedTarget::External
        );
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "@/utils/missing", &mut ts_cfg, 0),
            ResolvedTarget::Unresolved
        );
        assert_eq!(
            resolve_js_specifier_uncached(&e, &app, "~/components/btn", &mut ts_cfg, 0),
            ResolvedTarget::Unresolved
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn barrel_depth_cap_returns_cap_without_panic() {
        let dir = temp_dir("barrel-depth-cap");
        for i in 0..7 {
            fs::write(
                dir.join(format!("b{i}.ts")),
                format!("export * from \"./b{}\";\n", i + 1),
            )
            .unwrap();
        }
        fs::write(dir.join("b7.ts"), "export function deep() {}\n").unwrap();
        let e = mk_engine(&dir);
        let mut visiting = HashSet::new();
        let mut memo = HashMap::new();
        let outcome = chase_js_barrel(
            &e,
            &dir.join("b0.ts"),
            Some("deep"),
            0,
            &mut visiting,
            &mut memo,
        );
        assert!(matches!(outcome, BarrelOutcome::CapOrCycle));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_cache_evicts_to_stay_under_256_kib() {
        let dir = temp_dir("manifest-evict");
        let e = mk_engine(&dir);
        let dummy_paths: Vec<PathsEntry> = (0..120)
            .map(|i| {
                (
                    format!("@pkg-{i:03}/*"),
                    vec![format!("./packages/pkg-{i:03}/src/*")],
                )
            })
            .collect();
        for n in 0..80u64 {
            let key = ManifestKey::TsConfig(
                dir.join(format!("wt-{n}/tsconfig.json")),
                Stamp {
                    len: 4096,
                    mtime_ns: n as i128,
                    ino: n,
                    dev: 1,
                },
            );
            let entry = Arc::new(ManifestEntry::TsConfig(RawTsConfig {
                extends: Vec::new(),
                base_url: Some(".".to_string()),
                paths: Some(dummy_paths.clone()),
            }));
            let cost = entry.heap_bytes();
            assert!(cost > 8_000 && cost < MANIFEST_CACHE_BYTES);
            e.manifest_insert(key, entry, cost);
        }
        let oldest = ManifestKey::TsConfig(
            dir.join("wt-0/tsconfig.json"),
            Stamp {
                len: 4096,
                mtime_ns: 0,
                ino: 0,
                dev: 1,
            },
        );
        let newest = ManifestKey::TsConfig(
            dir.join("wt-79/tsconfig.json"),
            Stamp {
                len: 4096,
                mtime_ns: 79,
                ino: 79,
                dev: 1,
            },
        );
        assert!(e.manifest_get(&oldest).is_none());
        assert!(e.manifest_get(&newest).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_rust_mod_file_requires_exact_case() {
        let dir = temp_dir("rust-case");
        let sub = dir.join("src/sub");
        let nested = sub.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(sub.join("config.rs"), "pub struct Config;\n").unwrap();
        fs::write(nested.join("mod.rs"), "pub fn init() {}\n").unwrap();
        let e = mk_engine(&dir);
        assert!(probe_rust_mod_file(&e, &sub, "config").is_some());
        assert!(probe_rust_mod_file(&e, &sub, "Config").is_none());
        assert!(probe_rust_mod_file(&e, &sub, "nested").is_some());
        assert!(probe_rust_mod_file(&e, &sub, "Nested").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rust_submodule_type_assoc_call_not_dropped_by_same_name_file() {
        let dir = temp_dir("rust-sub-assoc");
        let sub = dir.join("src/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(dir.join("src/lib.rs"), "pub mod sub;\n").unwrap();
        fs::write(sub.join("mod.rs"), "pub mod config;\npub mod bar;\n").unwrap();
        fs::write(
            sub.join("config.rs"),
            "pub struct Config;\nimpl Config { pub fn new() -> Self { Self } }\n\
             pub struct Other;\nimpl Other { pub fn new() -> Self { Self } }\n\
             pub fn boot_local() -> Config { Config::new() }\n",
        )
        .unwrap();
        fs::write(
            sub.join("bar.rs"),
            "use super::config::Config;\npub fn boot_sibling() -> Config { Config::new() }\n",
        )
        .unwrap();
        let e = mk_engine(&dir);
        let out = crate::trace::trace(
            &e,
            &crate::trace::TraceRequest {
                target: "Config.new".to_string(),
                direction: crate::trace::Direction::Callers,
                depth: 1,
                budget: Some(2000),
            },
        );
        assert!(
            out.contains("boot_local"),
            "expected boot_local caller, got:\n{out}"
        );
        assert!(
            out.contains("boot_sibling"),
            "expected boot_sibling caller, got:\n{out}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_polyglot_js_workspace_root_is_discovered() {
        let dir = temp_dir("nested-js-ws");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("frontend/packages/ui/src")).unwrap();
        fs::create_dir_all(dir.join("frontend/apps/web/src")).unwrap();
        fs::write(
            dir.join("frontend/pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - 'apps/*'\n",
        )
        .unwrap();
        fs::write(
            dir.join("frontend/packages/ui/package.json"),
            r#"{"name":"@acme/ui","main":"src/index.ts"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("frontend/packages/ui/src/index.ts"),
            "export function render() {}\n",
        )
        .unwrap();
        let web_file = dir.join("frontend/apps/web/src/app.ts");
        fs::write(&web_file, "import { render } from '@acme/ui';\nrender();\n").unwrap();
        let e = mk_engine(&dir);
        let found = find_js_workspace_root(&e, &web_file);
        assert_eq!(found, canon_or_self(&dir.join("frontend")));
        let _ = fs::remove_dir_all(&dir);
    }
}
