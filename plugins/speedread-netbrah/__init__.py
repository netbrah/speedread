"""Native Hermes Agent plugin for speedread (netbrah fork).

Exposes ``speedread_read``, ``speedread_search``, ``speedread_map``, and
``speedread_trace`` via a persistent stdio JSON-RPC bridge to the pinned
``speedread`` MCP binary, registers the ``speedread-netbrah:speedread`` skill,
adds a cache-safe system prompt guidance section, and enforces a native
``tool.before_call`` (``pre_tool_call``) read guard on oversized workspace
``read_file`` and ``terminal`` shell-dump calls.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any, Literal

from pydantic import Field

from hermes_sdk import HookContext, Plugin, Services, SetupContext, ToolCall, ToolError, ToolParams, tool
from hermes_sdk.hooks import ToolBlock, ToolProposed
from hermes_sdk.surface import PromptSession

from ._hermes_guard import evaluate_tool_call
from ._mcp_bridge import SpeedreadBridgeError, SpeedreadMcpBridge

_PLUGIN_ROOT = Path(__file__).resolve().parent
_LAUNCHER = _PLUGIN_ROOT / "skills" / "speedread" / "scripts" / "speedread.sh"
_DEFAULT_TIMEOUT = 30.0

_GUIDANCE_TEXT = """## Code reading and navigation (speedread)

Prefer `speedread_read`, `speedread_search`, `speedread_map`, and `speedread_trace` (under toolset `speedread`; call via `tool_describe`/`tool_call` if deferred in tool search) to read, search, map, and trace workspace code. Keep `patch`, `write_file`, and `terminal` for edits, builds, tests, and git.

- Batch every file, line range (`path:10-80`), symbol (`path#Symbol`, `#Symbol`), and `@etag` diff you need into one `speedread_read` call via `targets`. Pass `base_dir` as an absolute directory when targeting another repo (defaults to the active workspace cwd).
- Expand collapsed `[skeleton]` bodies with `speedread_read` using `path#Symbol` or `path:A-B`. After editing a file, read `path@etag` to inspect only what changed.
- `speedread_search` defaults to `output="matches"` grouped under enclosing functions; pass `code_only=true` to exclude comments/strings and `output="auto"` for small hit sets.
- Use `speedread_map` (optionally `symbols=true`) instead of `ls`/`find`/`tree`, and `speedread_trace` for callers, callees, references, or implementations.
- Reserve `read_file` for bounded slices (`limit <= 300`, e.g. before `patch`), directories, non-code files, PDFs/Office docs, and external/metadata paths (`~/.hermes/`, `~/.agents/`)."""


class ReadParams(ToolParams):
    targets: list[str] = Field(
        description=(
            "Files, ranges, symbols, globs, or @etag diffs to read in one call: "
            "`path`, `path:120-180`, `path:120`, `path#Symbol`, `path#Type.method`, "
            "`#Symbol`, `README.md#Section`, `package.json#scripts`, `src/**/*.ts`, `path@etag`."
        ),
    )
    mode: Literal["auto", "full", "skeleton", "outline"] | None = Field(
        default=None,
        description="auto (default): full if it fits, else skeleton, else outline. full: never collapse. skeleton|outline: structure only.",
    )
    budget: int | None = Field(default=None, description="Max tokens (default 8000, max 10000).")
    line_numbers: bool | None = Field(default=None, description="Include line numbers (default true).")
    base_dir: str | None = Field(
        default=None,
        description="Absolute base directory for relative paths or workspace-wide `#Symbol` targets (defaults to session cwd).",
    )


class SearchParams(ToolParams):
    pattern: str = Field(description="Regex (Rust syntax), exact text with literal=true, or AST pattern with ast=true.")
    paths: list[str] | None = Field(default=None, description="Files or directories to search (default: base_dir).")
    globs: list[str] | None = Field(default=None, description='Include/exclude globs, e.g. ["*.ts", "!**/*.test.ts"].')
    literal: bool | None = Field(default=None, description="Exact text match instead of regex.")
    word: bool | None = Field(default=None, description="Whole words only.")
    case: Literal["smart", "sensitive", "insensitive"] | None = Field(
        default=None,
        description="smart (default): insensitive unless pattern contains uppercase.",
    )
    context: int | None = Field(default=None, description="Context lines per hit (default 0).")
    output: Literal["matches", "symbols", "files", "scopes", "auto"] | None = Field(
        default=None,
        description="matches (default) | symbols | auto | files | scopes.",
    )
    budget: int | None = Field(default=None, description="Max tokens (default 8000).")
    ast: bool | None = Field(default=None, description="Match syntax trees with metavariables (`$X`, `$$$ARGS`).")
    lang: str | None = Field(default=None, description="Grammar for ast patterns (e.g. rust, python, ts).")
    code_only: bool | None = Field(default=None, description="Skip comment and string hits in code.")
    base_dir: str | None = Field(
        default=None,
        description="Absolute base directory for relative paths or omitted scope (defaults to session cwd).",
    )


class MapParams(ToolParams):
    path: str | None = Field(default=None, description="Directory to map (default: base_dir); a file returns its outline.")
    symbols: bool | None = Field(default=None, description="Include each file's top-level definitions.")
    depth: int | None = Field(default=None, description="Max directory depth to expand.")
    globs: list[str] | None = Field(default=None, description='Include/exclude globs, e.g. ["*.py"].')
    budget: int | None = Field(default=None, description="Max tokens (default 3000).")
    base_dir: str | None = Field(
        default=None,
        description="Absolute base directory when path is relative or omitted (defaults to session cwd).",
    )


class TraceParams(ToolParams):
    target: str = Field(description="`#Name`, `Type.method`, `path#Name`, or `path:LINE`.")
    direction: Literal["callers", "callees", "refs", "impls"] | None = Field(
        default=None,
        description="Relationship direction (default: callers).",
    )
    depth: int | None = Field(default=None, description="Levels to follow, 1-3 (default 1).")
    budget: int | None = Field(default=None, description="Max tokens (default 4000).")
    base_dir: str | None = Field(
        default=None,
        description="Absolute base directory for workspace symbol resolution (defaults to session cwd).",
    )


plugin = Plugin()
_bridge = SpeedreadMcpBridge(_LAUNCHER)

plugin.skill("speedread", "skills/speedread/SKILL.md")


def _session_cwd(ctx: ToolCall | HookContext) -> str | None:
    try:
        cwd = ctx.session.cwd
    except RuntimeError:
        return None
    return cwd if isinstance(cwd, str) and cwd.strip() else None


def _timeout_seconds(services: Services) -> float:
    raw = services.settings.get("timeout_seconds", _DEFAULT_TIMEOUT)
    try:
        val = float(raw) if raw is not None else _DEFAULT_TIMEOUT
    except (TypeError, ValueError):
        return _DEFAULT_TIMEOUT
    return max(1.0, min(val, 600.0))


def _invoke_mcp(ctx: ToolCall, mcp_tool: str, params: ToolParams) -> str | ToolError:
    args: dict[str, Any] = params.model_dump(exclude_none=True)
    if not args.get("base_dir"):
        cwd = _session_cwd(ctx)
        if cwd and Path(cwd).is_dir():
            args["base_dir"] = cwd
    try:
        _bridge.configure(data_dir=ctx.services.data_dir)
    except Exception:
        pass
    try:
        return _bridge.call_tool(mcp_tool, args, timeout_seconds=_timeout_seconds(ctx.services))
    except SpeedreadBridgeError as exc:
        return ToolError(str(exc))


@plugin.setup
def _setup(ctx: SetupContext) -> None:
    _bridge.configure(data_dir=ctx.services.data_dir)
    ctx.on_cleanup(_bridge.close)


def _render_guidance(session_info: PromptSession, services: Services) -> str:
    del session_info
    if bool(services.settings.get("disable_guidance", False)):
        return ""
    return _GUIDANCE_TEXT


plugin.system_prompt_section("speedread-netbrah.guidance", _render_guidance)


@plugin.tool(
    toolset="speedread",
    emoji="📖",
    summary="Read files, line ranges, symbols, globs, or @etag diffs within a token budget.",
)
def speedread_read(ctx: ToolCall, params: ReadParams) -> str | ToolError:
    """Read code token-efficiently with speedread. Batch all targets into one call; oversized files return skeletons instead of truncation, and `path@etag` returns only what changed."""
    return _invoke_mcp(ctx, "read", params)


@plugin.tool(
    toolset="speedread",
    emoji="🔎",
    summary="Search code (regex, literal, or AST) grouped by enclosing function/class.",
)
def speedread_search(ctx: ToolCall, params: SearchParams) -> str | ToolError:
    """Search code with ripgrep/tree-sitter via speedread, grouping hits under enclosing functions/classes with line ranges."""
    return _invoke_mcp(ctx, "search", params)


@plugin.tool(
    toolset="speedread",
    emoji="🗺️",
    summary="Directory and top-level symbol overview within a token budget.",
)
def speedread_map(ctx: ToolCall, params: MapParams) -> str | ToolError:
    """Map a repository or directory (.gitignore-aware) with line counts and optional top-level definitions."""
    return _invoke_mcp(ctx, "map", params)


@plugin.tool(
    toolset="speedread",
    emoji="🕸️",
    summary="Trace callers, callees, references, or implementations of a symbol.",
)
def speedread_trace(ctx: ToolCall, params: TraceParams) -> str | ToolError:
    """Trace syntactic call graphs, references, and trait/interface implementations with speedread."""
    return _invoke_mcp(ctx, "trace", params)


@plugin.on(tool.before_call)
def _guard_oversized_reads(ctx: HookContext, event: ToolProposed) -> ToolBlock | None:
    setting_disabled = bool(ctx.services.settings.get("disable_hook", False))
    reason = evaluate_tool_call(
        event.tool_name,
        event.args,
        session_cwd=_session_cwd(ctx),
        setting_disabled=setting_disabled,
    )
    if reason:
        return ToolBlock(reason)
    return None
