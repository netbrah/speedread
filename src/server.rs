//! MCP server: four tools (`read`, `search`, `map`, `trace`) over stdio.

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeRequestParams, InitializeResult,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::{NotificationContext, Peer, RequestContext};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router,
};
use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer};

use crate::engine::Engine;
use crate::read::{Mode, ReadRequest};
use crate::search::{Case, Output, SearchRequest};
use crate::walk::Limits;

pub const INSTRUCTIONS: &str = "speedread: fast, token-budgeted code reading. Prefer its tools over shell cat/sed/head/grep/find/ls and over one-file-at-a-time reads. Batch every file, range and symbol you need into ONE `read` call (`path`, `path:A-B`, `path#Symbol`, `#Symbol`, globs); oversized files come back as skeletons you expand by symbol instead of being cut off. `search` hits show their enclosing function/class; `trace` follows callers, callees, references and implementations; `map` orients you in a repo. After editing a file, read `path@etag` (etag from the `==>` header) to see only what changed.";

const READ_DESC: &str = "Read files token-efficiently. Use instead of cat/head/sed or one-file-at-a-time reads: put everything you need in ONE call (targets share the budget).
Targets:
- `src/app.ts` whole file. Too big for the budget → returns a skeleton (signatures, types, docs; bodies collapsed as `A-B ⋯`), never a blind cut
- `src/app.ts:120-180` lines; `src/app.ts:120` (or `file:line:col`) the function/class enclosing that line
- `src/app.ts#handleRequest`, `src/app.ts#Server.start` a symbol's full source incl. docs/decorators; `#handleRequest` alone finds its definition anywhere
- `README.md#Install` a section, `package.json#scripts` a key, `src/**/*.test.ts` a glob
- `src/app.ts@9f86d081884c7d65` only what changed since the version whose @etag appeared in a header (after an edit), or lines appended to a log
Output: `==> path @etag (N lines)` then `line<TAB>text`.";

const SEARCH_DESC: &str = "Search file contents (ripgrep engine, .gitignore-aware; regex by default, literal=true for exact text). Hits are grouped by file and under their enclosing function/class with its line range, e.g. `[20-80] fn parse_header(...)`, so your next step can be read `path#parse_header` instead of guessing ranges. output=symbols returns the full source of every enclosing symbol in this same call; output=auto does that only when a few symbols are hit and their bodies fit the budget, otherwise it is matches; output=files lists paths with counts.";

const MAP_DESC: &str = "Directory overview (.gitignore-aware): files with line counts, subdirectories expanded breadth-first until the budget is used, the rest summarized with file counts. symbols=true adds each file's top-level definitions (a compact repo map). Use first in an unfamiliar codebase instead of ls/find/tree.";

const TRACE_DESC: &str = "Follow code relationships instead of searching and opening files one by one: callers, callees, references or implementations of a symbol, grouped by enclosing function with line ranges.
- direction=callers (default): call sites; depth 2-3 builds the call tree upward
- callees: each call in the body, resolved to its definition
- refs: all uses incl. imports and type mentions
- impls: subclasses / trait, protocol and interface implementations (Go: structural); a method target lists each override
Syntactic (tree-sitter), no type inference: same-named definitions are told apart by receiver, class and package; `?` marks unresolved receivers.";

fn split_one_or_many(s: String) -> Vec<String> {
    if s.trim_start().starts_with('[')
        && let Ok(v) = serde_json::from_str::<Vec<String>>(&s)
    {
        v
    } else {
        vec![s]
    }
}

fn opt_one_or_many<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        One(String),
        Many(Vec<String>),
        Null(()),
    }
    Ok(match Option::<V>::deserialize(d)? {
        Some(V::One(s)) if s.is_empty() => None,
        Some(V::One(s)) => Some(split_one_or_many(s)),
        Some(V::Many(v)) => Some(v),
        Some(V::Null(())) | None => None,
    })
}

fn lenient_usize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        N(f64),
        S(String),
    }
    Ok(match Option::<V>::deserialize(d)? {
        Some(V::N(n)) if n >= 0.0 => Some(n as usize),
        Some(V::S(s)) => s.trim().parse().ok(),
        _ => None,
    })
}

fn lenient_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        B(bool),
        S(String),
    }
    Ok(match Option::<V>::deserialize(d)? {
        Some(V::B(b)) => Some(b),
        Some(V::S(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        None => None,
    })
}

#[derive(Deserialize)]
struct RawReadArgs {
    #[serde(
        default,
        deserialize_with = "opt_one_or_many",
        alias = "paths",
        alias = "files",
        alias = "target"
    )]
    targets: Option<Vec<String>>,
    #[serde(default, deserialize_with = "opt_one_or_many")]
    path: Option<Vec<String>>,
    #[serde(default)]
    mode: Option<Mode>,
    #[serde(default, deserialize_with = "lenient_usize")]
    budget: Option<usize>,
    #[serde(default, deserialize_with = "lenient_bool")]
    line_numbers: Option<bool>,
    #[serde(default, alias = "cwd")]
    base_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "RawReadArgs")]
pub struct ReadArgs {
    pub targets: Vec<String>,
    pub path: Option<Vec<String>>,
    pub mode: Option<Mode>,
    pub budget: Option<usize>,
    pub line_numbers: Option<bool>,
    /// Absolute directory that relative paths and the default scope resolve
    /// against for this call.
    pub base_dir: Option<String>,
}

impl TryFrom<RawReadArgs> for ReadArgs {
    type Error = &'static str;

    fn try_from(raw: RawReadArgs) -> Result<Self, Self::Error> {
        let (targets, path) = match (raw.targets, raw.path) {
            (Some(t), p) if !t.is_empty() => (t, p.filter(|v| !v.is_empty())),
            (Some(_), Some(p)) if !p.is_empty() => (p, None),
            (Some(t), _) => (t, None),
            (None, Some(p)) => (p, None),
            (None, None) => return Err("missing field `targets`"),
        };
        Ok(ReadArgs {
            targets,
            path,
            mode: raw.mode,
            budget: raw.budget,
            line_numbers: raw.line_numbers,
            base_dir: raw.base_dir,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    #[serde(alias = "query", alias = "regex")]
    pub pattern: String,
    #[serde(default, deserialize_with = "opt_one_or_many", alias = "path")]
    pub paths: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "opt_one_or_many",
        alias = "glob",
        alias = "include"
    )]
    pub globs: Option<Vec<String>>,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub literal: Option<bool>,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub word: Option<bool>,
    #[serde(default)]
    pub case: Option<Case>,
    #[serde(default, deserialize_with = "lenient_usize")]
    pub context: Option<usize>,
    #[serde(default)]
    pub output: Option<Output>,
    #[serde(default, deserialize_with = "lenient_usize")]
    pub budget: Option<usize>,
    /// `pattern` is code with metavariables, matched against syntax trees.
    #[serde(default, deserialize_with = "lenient_bool", alias = "structural")]
    pub ast: Option<bool>,
    /// Grammar of an `ast` pattern.
    #[serde(default, alias = "language")]
    pub lang: Option<String>,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub code_only: Option<bool>,
    /// Absolute directory that relative paths and the default scope resolve
    /// against for this call.
    #[serde(default, alias = "cwd")]
    pub base_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MapArgs {
    #[serde(default, alias = "dir", alias = "directory")]
    pub path: Option<String>,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub symbols: Option<bool>,
    #[serde(default, deserialize_with = "lenient_usize")]
    pub depth: Option<usize>,
    #[serde(default, deserialize_with = "opt_one_or_many", alias = "glob")]
    pub globs: Option<Vec<String>>,
    #[serde(default, deserialize_with = "lenient_usize")]
    pub budget: Option<usize>,
    /// Absolute directory that relative paths and the default scope resolve
    /// against for this call.
    #[serde(default, alias = "cwd")]
    pub base_dir: Option<String>,
}

fn lenient_direction<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<crate::trace::Direction>, D::Error> {
    use crate::trace::Direction;
    let s = Option::<String>::deserialize(d)?;
    Ok(
        s.and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "callers" | "caller" | "incoming" | "up" => Some(Direction::Callers),
            "callees" | "callee" | "calls" | "outgoing" | "down" => Some(Direction::Callees),
            "refs" | "references" | "usages" | "uses" => Some(Direction::Refs),
            "impls" | "implementations" | "implementers" | "subclasses" | "overrides" => {
                Some(Direction::Impls)
            }
            _ => None,
        }),
    )
}

#[derive(Debug, Deserialize)]
pub struct TraceArgs {
    #[serde(alias = "symbol", alias = "name", alias = "targets")]
    pub target: String,
    #[serde(default, deserialize_with = "lenient_direction")]
    pub direction: Option<crate::trace::Direction>,
    #[serde(default, deserialize_with = "lenient_usize")]
    pub depth: Option<usize>,
    #[serde(default, deserialize_with = "lenient_usize")]
    pub budget: Option<usize>,
    /// Absolute directory that relative paths and the default scope resolve
    /// against for this call.
    #[serde(default, alias = "cwd")]
    pub base_dir: Option<String>,
}

const BASE_DIR_DESC: &str = "Absolute base dir (default: workspace root).";
const ROOTLESS_BASE_DIR_DESC: &str =
    "Absolute base dir (required for relative paths or omitted scope).";
const ROOTLESS_MAP_PATH_DESC: &str =
    "Absolute dir (required unless base_dir is set); a file returns its outline.";
const ROOTLESS_SEARCH_PATHS_DESC: &str = "Absolute files/dirs (required unless base_dir is set).";

impl JsonSchema for TraceArgs {
    fn schema_name() -> Cow<'static, str> {
        "TraceArgs".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "properties": {
                "target": {"type": "string", "description": "`#Name`, `Type.method`, `path#Name` or `path:LINE`."},
                "direction": {"type": "string", "enum": ["callers", "callees", "refs", "impls"], "description": "Default callers."},
                "depth": {"type": "integer", "description": "Levels to follow, 1-3 (default 1)."},
                "budget": {"type": "integer", "description": "Max tokens (default 4000)."},
                "base_dir": {"type": "string", "description": BASE_DIR_DESC}
            },
            "required": ["target"]
        })
    }
}

impl JsonSchema for ReadArgs {
    fn schema_name() -> Cow<'static, str> {
        "ReadArgs".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "properties": {
                "targets": {"type": "array", "items": {"type": "string"}, "description": "Everything to read, in one call (syntax above)."},
                "mode": {"type": "string", "enum": ["auto", "full", "skeleton", "outline"], "description": "auto (default): full if it fits, else skeleton, else outline. full: never collapse (paginates). skeleton|outline: structure only."},
                "budget": {"type": "integer", "description": "Max tokens (default 8000)."},
                "line_numbers": {"type": "boolean", "description": "Default true."},
                "base_dir": {"type": "string", "description": BASE_DIR_DESC}
            },
            "required": ["targets"]
        })
    }
}

impl JsonSchema for SearchArgs {
    fn schema_name() -> Cow<'static, str> {
        "SearchArgs".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regex (Rust syntax), or exact text with literal=true."},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Files/dirs to search (default: workspace root)."},
                "globs": {"type": "array", "items": {"type": "string"}, "description": "Include/exclude globs, e.g. [\"*.ts\", \"!**/*.test.ts\"]."},
                "literal": {"type": "boolean", "description": "Exact text, not regex."},
                "word": {"type": "boolean", "description": "Whole words only."},
                "case": {"type": "string", "enum": ["smart", "sensitive", "insensitive"], "description": "smart (default): insensitive unless the pattern has uppercase."},
                "context": {"type": "integer", "description": "Context lines per hit (default 0)."},
                "output": {"type": "string", "enum": ["matches", "symbols", "files", "scopes", "auto"], "description": "matches (default) | symbols: full source of each enclosing symbol | auto: symbols when a few enclosing symbols fit the budget, else matches | files: paths + counts | scopes: matches plus the enclosing loop/condition/branch header lines."},
                "budget": {"type": "integer", "description": "Max tokens (default 8000)."},
                "ast": {"type": "boolean", "description": "Pattern is code matched against syntax, not text: `$X` is any one node, `$$$ARGS` any number, e.g. `$X.unwrap()` or `router.$METHOD($$$ARGS)`. Skips comments and strings."},
                "lang": {"type": "string", "description": "Language of an ast pattern, e.g. rust, ts (default: every language in scope that parses it)."},
                "code_only": {"type": "boolean", "description": "Skip comment/string hits in code."},
                "base_dir": {"type": "string", "description": BASE_DIR_DESC}
            },
            "required": ["pattern"]
        })
    }
}

impl JsonSchema for MapArgs {
    fn schema_name() -> Cow<'static, str> {
        "MapArgs".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Directory (default: workspace root); a file returns its outline."},
                "symbols": {"type": "boolean", "description": "Add each file's top-level definitions."},
                "depth": {"type": "integer", "description": "Max depth to expand (default: as far as the budget allows)."},
                "globs": {"type": "array", "items": {"type": "string"}, "description": "Include/exclude globs, e.g. [\"*.swift\"]."},
                "budget": {"type": "integer", "description": "Max tokens (default 3000)."},
                "base_dir": {"type": "string", "description": BASE_DIR_DESC}
            }
        })
    }
}

fn set_prop_desc(schema: &mut rmcp::model::JsonObject, prop: &str, desc: &str) {
    if let Some(obj) = schema
        .get_mut("properties")
        .and_then(|v| v.as_object_mut())
        .and_then(|p| p.get_mut(prop))
        .and_then(|v| v.as_object_mut())
    {
        obj.insert(
            "description".to_string(),
            serde_json::Value::String(desc.to_string()),
        );
    }
}

fn configure_schemas(router: &mut ToolRouter<Server>, rootless: bool) {
    for (name, route) in router.map.iter_mut() {
        let schema = Arc::make_mut(&mut route.attr.input_schema);
        schema.remove("$schema");
        if rootless {
            set_prop_desc(schema, "base_dir", ROOTLESS_BASE_DIR_DESC);
            match name.as_ref() {
                "map" => set_prop_desc(schema, "path", ROOTLESS_MAP_PATH_DESC),
                "search" => set_prop_desc(schema, "paths", ROOTLESS_SEARCH_PATHS_DESC),
                _ => {}
            }
        }
    }
}

fn is_cur_dir(clean: &str) -> bool {
    !clean.is_empty()
        && std::path::Path::new(clean)
            .components()
            .all(|c| c == std::path::Component::CurDir)
}

fn resolve_read(engine: &Engine, args: ReadArgs) -> Result<(Engine, Vec<String>), String> {
    let mut targets = args.targets;
    let base_dir = args.base_dir.filter(|s| !s.trim().is_empty());
    let Some(extra) = args.path.filter(|v| !v.is_empty()) else {
        return Ok((engine.scoped(base_dir.as_deref())?, targets));
    };

    if extra.len() == 1 {
        let raw = extra[0].trim();
        let clean = crate::workspace::Workspace::clean(raw);
        if clean.is_empty() {
            return Ok((engine.scoped(base_dir.as_deref())?, targets));
        }
        if base_dir.is_none() {
            match engine.ws.resolve(raw) {
                Ok(canon) if canon.is_dir() => {
                    let scoped = if engine.ws.base().as_ref() == Some(&canon) {
                        engine.scoped(None)?
                    } else {
                        engine.scoped(Some(&canon.to_string_lossy()))?
                    };
                    return Ok((scoped, targets));
                }
                Err(crate::workspace::PathError::Outside(canon)) if canon.is_dir() => {
                    return Err(format!(
                        "base_dir is outside the workspace: {} ({})",
                        canon.display(),
                        crate::workspace::FENCE_HINT
                    ));
                }
                Err(crate::workspace::PathError::NoBase(msg)) if is_cur_dir(&clean) => {
                    if targets.iter().any(|t| engine.ws.needs_base(t)) {
                        return Err(msg);
                    }
                    return Ok((engine.scoped(None)?, targets));
                }
                _ => {}
            }
        } else {
            let scoped = engine.scoped(base_dir.as_deref())?;
            if scoped.ws.resolve(raw).ok().as_ref() == scoped.ws.base().as_ref() {
                return Ok((scoped, targets));
            }
            targets.extend(extra);
            return Ok((scoped, targets));
        }
    }

    let scoped = engine.scoped(base_dir.as_deref())?;
    targets.extend(extra);
    Ok((scoped, targets))
}

/// Client workspace roots (MCP `roots/list`) are fetched once, lazily, before
/// the first tool call, so VS Code/Cursor folders and Claude Code
/// `--add-dir` directories work without configuration.
#[derive(Default)]
struct RootsState {
    done: std::sync::atomic::AtomicBool,
    attempts: std::sync::atomic::AtomicU8,
    lock: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct Server {
    engine: Arc<Engine>,
    roots: Arc<RootsState>,
    tool_router: ToolRouter<Server>,
    /// Set only when `SPEEDREAD_DESCRIPTION_FILE` is loaded. `None` means the
    /// shipped `INSTRUCTIONS` constant, unchanged.
    instructions_override: Option<String>,
}

fn text_result(text: String) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// Stops a request's walks when the handler is dropped (the client went
/// away) so abandoned work does not keep reading the disk.
/// Run after every tool call, when set: the binary uses it to hand memory a
/// request freed back to the system, so a long-lived server's resident size
/// follows what it holds rather than the largest request it ever served.
pub static AFTER_REQUEST: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

struct CancelOnDrop(Arc<Limits>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Run a request on the blocking pool. A `notifications/cancelled` for it
/// stops its walks at their next entry; the partial answer is discarded by
/// the client, the point is to stop the work.
async fn blocking<F>(
    ctx: RequestContext<RoleServer>,
    limits: Arc<Limits>,
    f: F,
) -> Result<CallToolResult, McpError>
where
    F: FnOnce() -> String + Send + 'static,
{
    let _guard = CancelOnDrop(limits.clone());
    let mut work = tokio::task::spawn_blocking(move || {
        let text = f();
        if let Some(release) = AFTER_REQUEST.get() {
            release();
        }
        text
    });
    let joined = tokio::select! {
        r = &mut work => r,
        _ = ctx.ct.cancelled() => {
            limits.cancel();
            work.await
        }
    };
    let text = joined
        .map_err(|e| McpError::internal_error(format!("speedread worker failed: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[tool_router]
impl Server {
    pub fn new(engine: Arc<Engine>) -> Self {
        let mut tool_router = Self::tool_router();
        configure_schemas(&mut tool_router, engine.ws.base().is_none());
        Server {
            engine,
            roots: Arc::new(RootsState::default()),
            tool_router,
            instructions_override: None,
        }
    }

    /// Apply `SPEEDREAD_DESCRIPTION_FILE` to tool descriptions and instructions.
    /// Unset leaves every shipped string untouched. A set file that names a tool
    /// this server does not have is a startup error (no partial apply).
    pub fn apply_description_override(&mut self) -> Result<(), String> {
        let Some(over) = crate::descriptions::load_from_env()? else {
            return Ok(());
        };
        for name in over.tools.keys() {
            if self.tool_router.map.contains_key(name.as_str()) {
                continue;
            }
            // trace is being removed and context did not land. A variant may
            // still name either; ignore it instead of refusing to start.
            if name == "trace" || name == "context" {
                continue;
            }
            let mut known: Vec<&str> = self.tool_router.map.keys().map(|k| k.as_ref()).collect();
            known.sort_unstable();
            return Err(format!(
                "description file names unknown tool {name:?}; this server has {}",
                known.join(", ")
            ));
        }
        if let Some(text) = over.instructions {
            self.instructions_override = Some(text);
        }
        for (name, desc) in over.tools {
            let Some(route) = self.tool_router.map.get_mut(name.as_str()) else {
                continue;
            };
            route.attr.description = Some(std::borrow::Cow::Owned(desc));
        }
        Ok(())
    }

    // Roots are deprecated by the 2026-07-28 spec (SEP-2577) but still what
    // Claude Code, VS Code and Cursor send.
    #[allow(deprecated)]
    async fn ensure_roots(&self, peer: &Peer<RoleServer>) {
        use std::sync::atomic::Ordering;
        if self.roots.done.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.roots.lock.lock().await;
        if self.roots.done.load(Ordering::Acquire) {
            return;
        }
        let supported = peer
            .peer_info()
            .is_some_and(|info| info.capabilities.roots.is_some());
        if supported {
            let fetch = peer.list_roots();
            match tokio::time::timeout(std::time::Duration::from_secs(2), fetch).await {
                Ok(Ok(res)) => {
                    let paths = res
                        .roots
                        .iter()
                        .filter_map(|r| crate::workspace::file_uri_to_path(&r.uri))
                        .collect();
                    self.engine.ws.set_client_roots(paths);
                }
                // Timeout or error: retry on a later call (a few times).
                _ if self.roots.attempts.fetch_add(1, Ordering::AcqRel) < 2 => return,
                _ => {}
            }
        }
        self.roots.done.store(true, Ordering::Release);
    }

    #[tool(
        name = "read",
        description = READ_DESC,
        annotations(title = "Read files", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn read(
        &self,
        Parameters(args): Parameters<ReadArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_roots(&ctx.peer).await;
        let mode = args.mode.unwrap_or_default();
        let budget = args.budget;
        let numbers = args.line_numbers.unwrap_or(true);
        let (engine, targets) = match resolve_read(&self.engine, args) {
            Ok(v) => v,
            Err(msg) => return Ok(text_result(format!("{msg}\n"))),
        };
        let req = ReadRequest {
            targets,
            mode,
            budget,
            numbers,
        };
        let limits = engine.limits.clone();
        blocking(ctx, limits, move || crate::read::read(&engine, &req)).await
    }

    #[tool(
        name = "search",
        description = SEARCH_DESC,
        annotations(title = "Search code", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_roots(&ctx.peer).await;
        let engine = match self.engine.scoped(args.base_dir.as_deref()) {
            Ok(e) => e,
            Err(msg) => return Ok(text_result(format!("{msg}\n"))),
        };
        let req = SearchRequest {
            pattern: args.pattern,
            paths: args.paths.unwrap_or_default(),
            globs: args.globs.unwrap_or_default(),
            literal: args.literal.unwrap_or(false),
            word: args.word.unwrap_or(false),
            case: args.case.unwrap_or_default(),
            context: args.context.unwrap_or(0),
            output: args.output.unwrap_or_default(),
            budget: args.budget,
            max_matches: 5000,
            ast: args.ast.unwrap_or(false),
            lang: args.lang,
            code_only: args.code_only.unwrap_or(false),
        };
        let limits = engine.limits.clone();
        blocking(ctx, limits, move || crate::search::search(&engine, &req)).await
    }

    #[tool(
        name = "map",
        description = MAP_DESC,
        annotations(title = "Map directory", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn map(
        &self,
        Parameters(args): Parameters<MapArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_roots(&ctx.peer).await;
        let engine = match self.engine.scoped(args.base_dir.as_deref()) {
            Ok(e) => e,
            Err(msg) => return Ok(text_result(format!("{msg}\n"))),
        };
        let req = crate::map::MapRequest {
            path: args.path,
            depth: args.depth,
            symbols: args.symbols.unwrap_or(false),
            globs: args.globs.unwrap_or_default(),
            budget: args.budget,
        };
        let limits = engine.limits.clone();
        blocking(ctx, limits, move || crate::map::map(&engine, &req)).await
    }

    #[tool(
        name = "trace",
        description = TRACE_DESC,
        annotations(title = "Trace relationships", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn trace(
        &self,
        Parameters(args): Parameters<TraceArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_roots(&ctx.peer).await;
        let engine = match self.engine.scoped(args.base_dir.as_deref()) {
            Ok(e) => e,
            Err(msg) => return Ok(text_result(format!("{msg}\n"))),
        };
        let req = crate::trace::TraceRequest {
            target: args.target,
            direction: args.direction.unwrap_or_default(),
            depth: args.depth.unwrap_or(1),
            budget: args.budget,
        };
        let limits = engine.limits.clone();
        blocking(ctx, limits, move || crate::trace::trace(&engine, &req)).await
    }
}

/// Added to the instructions when the server starts with no workspace root
/// (`--no-cwd-root` without `--root`, or launched in `/`): a path-less call
/// has nothing to resolve against, and saying so up front saves the model a
/// failed call. Not added under `--restricted`, where the absolute paths it
/// recommends would be refused.
pub const ROOTLESS_NOTE: &str = " No project folder is configured here: give absolute paths (`/abs/dir/file.rs#Symbol`), or pass `base_dir` (an absolute directory) to scope a call to one project.";

impl Server {
    fn instructions(&self) -> String {
        let base = self
            .instructions_override
            .clone()
            .unwrap_or_else(|| INSTRUCTIONS.to_string());
        let ws = &self.engine.ws;
        if ws.unrestricted() && ws.rootless() && ws.base().is_none() {
            format!("{base}{ROOTLESS_NOTE}")
        } else {
            base
        }
    }
}

// `self.tool_router`, not `Self::tool_router()`: the instance copy carries
// `configure_schemas` updates and optional `SPEEDREAD_DESCRIPTION_FILE` overrides.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("speedread", env!("CARGO_PKG_VERSION")))
            .with_instructions(self.instructions())
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        // Clients that only run one model family get budgets calibrated to its
        // tokenizer (Claude 4.7+ counts ~1.4× more tokens than the estimate).
        if let Some(t) = crate::engine::Tokenizer::for_client(&request.client_info.name) {
            self.engine.set_tokenizer(t, false);
        }
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    async fn on_roots_list_changed(&self, _context: NotificationContext<RoleServer>) {
        self.roots
            .attempts
            .store(0, std::sync::atomic::Ordering::Release);
        self.roots
            .done
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

pub async fn serve(engine: Arc<Engine>) -> anyhow::Result<()> {
    let mut server = Server::new(engine);
    server
        .apply_description_override()
        .map_err(anyhow::Error::msg)?;
    let rss_log = std::env::var(crate::descriptions::RSS_LOG_ENV)
        .ok()
        .filter(|p| !p.is_empty());
    let service = server.serve(crate::transport::stdio()).await?;
    service.waiting().await?;
    if let Some(path) = rss_log {
        crate::descriptions::write_rss_log(&path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::engine::{Config, Engine};
    use crate::workspace::Workspace;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("speedread-srv-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn read_args_deserialization_handles_path_aliases_and_collisions() {
        let a: ReadArgs = serde_json::from_value(json!({"targets": ["a.rs", "b.rs"]})).unwrap();
        assert_eq!(a.targets, vec!["a.rs", "b.rs"]);
        assert!(a.path.is_none());

        let a: ReadArgs =
            serde_json::from_value(json!({"targets": "[\"a.rs\", \"b.rs\"]"})).unwrap();
        assert_eq!(a.targets, vec!["a.rs", "b.rs"]);

        let a: ReadArgs = serde_json::from_value(json!({"path": "src/lib.rs:1-5"})).unwrap();
        assert_eq!(a.targets, vec!["src/lib.rs:1-5"]);
        assert!(a.path.is_none());

        let a: ReadArgs = serde_json::from_value(json!({"path": ["a.rs", "b.rs"]})).unwrap();
        assert_eq!(a.targets, vec!["a.rs", "b.rs"]);
        assert!(a.path.is_none());

        let a: ReadArgs =
            serde_json::from_value(json!({"targets": ["src/app.py#_default"], "path": "."}))
                .unwrap();
        assert_eq!(a.targets, vec!["src/app.py#_default"]);
        assert_eq!(a.path, Some(vec![".".to_string()]));

        let a: ReadArgs =
            serde_json::from_value(json!({"target": "data/notes.json", "path": "data/notes.json"}))
                .unwrap();
        assert_eq!(a.targets, vec!["data/notes.json"]);
        assert_eq!(a.path, Some(vec!["data/notes.json".to_string()]));

        let a: ReadArgs = serde_json::from_value(json!({"targets": [], "path": "a.rs"})).unwrap();
        assert_eq!(a.targets, vec!["a.rs"]);
        assert!(a.path.is_none());

        let err = serde_json::from_value::<ReadArgs>(json!({})).unwrap_err();
        assert!(err.to_string().contains("targets"), "{err}");
        let err =
            serde_json::from_value::<ReadArgs>(json!({"targets": null, "path": null})).unwrap_err();
        assert!(err.to_string().contains("targets"), "{err}");
    }

    #[test]
    fn resolve_read_handles_directory_base_file_merge_rootless_and_restricted() {
        let d = tmp("resolve");
        std::fs::create_dir_all(d.join("proj/src")).unwrap();
        std::fs::create_dir_all(d.join("outside")).unwrap();
        std::fs::write(d.join("proj/src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(d.join("proj/src/b.rs"), "fn b() {}\n").unwrap();
        std::fs::write(d.join("outside/secret.rs"), "fn s() {}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(d.join("outside"), d.join("proj/escape")).unwrap();
        let proj = d.join("proj");
        let outside = d.join("outside");

        let rooted = Engine::new(
            Workspace::with_options(vec![proj.clone()], true, false, true).unwrap(),
            Config::default(),
        );
        let args: ReadArgs =
            serde_json::from_value(json!({"targets": ["src/a.rs"], "path": "."})).unwrap();
        let (eng, targets) = resolve_read(&rooted, args).unwrap();
        assert_eq!(eng.ws.base(), Some(proj.clone()));
        assert_eq!(targets, vec!["src/a.rs"]);

        let args: ReadArgs =
            serde_json::from_value(json!({"targets": ["a.rs"], "path": "src"})).unwrap();
        let (eng, targets) = resolve_read(&rooted, args).unwrap();
        assert_eq!(eng.ws.base(), Some(proj.join("src")));
        assert_eq!(targets, vec!["a.rs"]);

        let args: ReadArgs =
            serde_json::from_value(json!({"targets": ["src/a.rs"], "path": "src/b.rs"})).unwrap();
        let (eng, targets) = resolve_read(&rooted, args).unwrap();
        assert_eq!(eng.ws.base(), Some(proj.clone()));
        assert_eq!(targets, vec!["src/a.rs", "src/b.rs"]);

        let args: ReadArgs = serde_json::from_value(json!({
            "targets": ["a.rs"],
            "path": ".",
            "base_dir": proj.join("src").to_str().unwrap()
        }))
        .unwrap();
        let (eng, targets) = resolve_read(&rooted, args).unwrap();
        assert_eq!(eng.ws.base(), Some(proj.join("src")));
        assert_eq!(targets, vec!["a.rs"]);

        let rootless = Engine::new(
            Workspace::with_options(Vec::new(), true, false, false).unwrap(),
            Config::default(),
        );
        let args: ReadArgs = serde_json::from_value(json!({
            "targets": ["src/a.rs"],
            "path": proj.to_str().unwrap()
        }))
        .unwrap();
        let (eng, targets) = resolve_read(&rootless, args).unwrap();
        assert_eq!(eng.ws.base(), Some(proj.clone()));
        assert_eq!(targets, vec!["src/a.rs"]);

        let args: ReadArgs =
            serde_json::from_value(json!({"targets": ["src/a.rs"], "path": "."})).unwrap();
        let err = resolve_read(&rootless, args).err().unwrap();
        assert!(err.contains("no base directory"), "{err}");

        let abs_a = proj.join("src/a.rs").to_string_lossy().into_owned();
        let args: ReadArgs =
            serde_json::from_value(json!({"targets": [&abs_a], "path": "."})).unwrap();
        let (eng, targets) = resolve_read(&rootless, args).unwrap();
        assert!(eng.ws.base().is_none());
        assert_eq!(targets, vec![abs_a]);

        let restricted = Engine::new(
            Workspace::with_options(vec![proj.clone()], false, false, true).unwrap(),
            Config::default(),
        );
        for bad in [outside.to_str().unwrap(), "../outside", "escape"] {
            let args: ReadArgs =
                serde_json::from_value(json!({"targets": ["secret.rs"], "path": bad})).unwrap();
            let err = resolve_read(&restricted, args).err().unwrap();
            assert!(
                err.contains("outside the workspace") && err.contains(crate::workspace::FENCE_HINT),
                "{bad}: {err}"
            );
        }

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn server_schemas_omit_dialect_and_match_rootless_state() {
        let d = tmp("schemas");
        let rooted_ws = Workspace::with_options(vec![d.clone()], true, false, true).unwrap();
        let rooted = Server::new(Arc::new(Engine::new(rooted_ws, Config::default())));
        for tool in rooted.tool_router.list_all() {
            assert!(
                !tool.input_schema.contains_key("$schema"),
                "{} still has $schema",
                tool.name
            );
            let base_desc = tool.input_schema["properties"]["base_dir"]["description"]
                .as_str()
                .unwrap();
            assert_eq!(base_desc, BASE_DIR_DESC, "{}", tool.name);
        }

        let rootless_ws = Workspace::with_options(Vec::new(), true, false, false).unwrap();
        let rootless = Server::new(Arc::new(Engine::new(rootless_ws, Config::default())));
        for tool in rootless.tool_router.list_all() {
            assert!(
                !tool.input_schema.contains_key("$schema"),
                "{} still has $schema",
                tool.name
            );
            let schema_json = serde_json::to_string(&tool.input_schema).unwrap();
            assert!(
                !schema_json.contains("workspace root"),
                "rootless {} still claims workspace root: {schema_json}",
                tool.name
            );
            let base_desc = tool.input_schema["properties"]["base_dir"]["description"]
                .as_str()
                .unwrap();
            assert_eq!(base_desc, ROOTLESS_BASE_DIR_DESC, "{}", tool.name);
        }

        let _ = std::fs::remove_dir_all(&d);
    }
}
