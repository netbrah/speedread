"""Pure Hermes read-guard decision logic for read_file and terminal calls.

Kept free of ``hermes_sdk`` imports so unit tests run identically both under
stock ``python3`` in CI and inside Hermes's ``TestHost``.
"""

from __future__ import annotations

import os
from typing import Any, Mapping

from .scripts.guard_common import (
    EXEMPT_BASENAMES,
    MAX_LINES,
    MAX_RANGE_LINES,
    is_disabled,
    is_under,
    oversized_code_file_size,
    positive_int,
)
from .scripts.shell_guard import GLOB_CHARS, extract_read_targets

_META_ROOT_NAMES = (
    "~/.agents",
    "~/.hermes",
    "~/.claude",
    "~/.codex",
    "~/.omp",
    "~/.gemini",
    "~/.grok",
)


def _meta_roots(real_cwd: str) -> tuple[str, ...]:
    roots: list[str] = []
    hermes_home_env = os.environ.get("HERMES_HOME", "").strip()
    raw_roots = list(_META_ROOT_NAMES)
    if hermes_home_env:
        raw_roots.append(hermes_home_env)
    seen: set[str] = set()
    for d in raw_roots:
        resolved = os.path.realpath(os.path.expanduser(d))
        if resolved in seen:
            continue
        seen.add(resolved)
        # If the user's active workspace is the Hermes source checkout itself
        # (<hermes_home>/hermes-agent), keep guarding workspace source files there
        # while still exempting sibling runtime/metadata folders.
        agent_src = os.path.join(resolved, "hermes-agent")
        if is_under(real_cwd, agent_src):
            for sub in (
                "backups",
                "cache",
                "credentials",
                "cron",
                "hooks",
                "logs",
                "memories",
                "pastes",
                "plugin-data",
                "plugins",
                "profiles",
                "sessions",
                "skills",
                "state",
                "subagents",
            ):
                roots.append(os.path.join(resolved, sub))
            continue
        roots.append(resolved)
    return tuple(roots)


def _effective_cwd(session_cwd: str | None, override_cwd: Any = None) -> str:
    if isinstance(override_cwd, str) and override_cwd.strip():
        return os.path.realpath(os.path.expanduser(override_cwd))
    if isinstance(session_cwd, str) and session_cwd.strip():
        return os.path.realpath(os.path.expanduser(session_cwd))
    return os.path.realpath(os.getcwd())


def _is_exempt_path(real_path: str, meta_roots: tuple[str, ...]) -> bool:
    if os.path.basename(real_path) in EXEMPT_BASENAMES:
        return True
    return any(is_under(real_path, root) for root in meta_roots)


def check_read_file(args: Mapping[str, Any], *, session_cwd: str | None) -> str | None:
    """Return a block message for oversized unbounded workspace code reads, else None."""
    raw_limit = args.get("limit")
    limit_i = positive_int(raw_limit)
    if limit_i is not None and limit_i <= MAX_RANGE_LINES:
        return None

    raw_offset = args.get("offset")
    if isinstance(raw_offset, int) and not isinstance(raw_offset, bool) and raw_offset < 0:
        if abs(raw_offset) <= MAX_RANGE_LINES:
            return None
        start_i = 1
    else:
        start_i = positive_int(raw_offset) or 1

    raw_path = args.get("path")
    if not isinstance(raw_path, str) or not raw_path.strip():
        return None

    real_cwd = _effective_cwd(session_cwd)
    real_path = os.path.realpath(os.path.join(real_cwd, os.path.expanduser(raw_path)))
    if _is_exempt_path(real_path, _meta_roots(real_cwd)) or not is_under(real_path, real_cwd):
        return None

    file_size = oversized_code_file_size(real_path, start_i)
    if file_size is None:
        return None

    size_kb = max(1, file_size // 1024)
    return (
        f"Source file exceeds speedread guard threshold ({MAX_LINES} lines or 46 KB, "
        f"file is {size_kb} KB). Call speedread_read (via tool_call if deferred, or directly) with "
        f'targets=["{real_path}"] and base_dir="{real_cwd}" (batching any other files or '
        f"symbols you need), or pass read_file with offset and limit <= {MAX_RANGE_LINES} "
        "(for example to inspect lines before patch)."
    )


def check_terminal(args: Mapping[str, Any], *, session_cwd: str | None) -> str | None:
    """Return a block message for oversized single-command shell dumps, else None."""
    cmd = args.get("command")
    if not isinstance(cmd, str) or not cmd:
        return None

    extracted = extract_read_targets(cmd)
    if extracted is None:
        return None
    candidates, start_line = extracted

    real_cwd = _effective_cwd(session_cwd, args.get("workdir"))
    meta_roots = _meta_roots(real_cwd)

    for raw_target in candidates:
        if not raw_target or any(c in raw_target for c in GLOB_CHARS):
            continue
        real_path = os.path.realpath(os.path.join(real_cwd, os.path.expanduser(raw_target)))
        if _is_exempt_path(real_path, meta_roots) or not is_under(real_path, real_cwd):
            continue
        file_size = oversized_code_file_size(real_path, start_line)
        if file_size is None:
            continue

        size_kb = max(1, file_size // 1024)
        return (
            f"Source file exceeds speedread guard threshold ({MAX_LINES} lines or 46 KB, "
            f"file is {size_kb} KB). Call speedread_read (via tool_call if deferred, or directly) with "
            f'targets=["{real_path}"] and base_dir="{real_cwd}" (batching any other files or '
            f"symbols you need), or read a bounded slice of at most {MAX_RANGE_LINES} lines "
            "(for example sed -n '1,200p')."
        )

    return None


def evaluate_tool_call(
    tool_name: str,
    args: Any,
    *,
    session_cwd: str | None = None,
    setting_disabled: bool = False,
) -> str | None:
    """Return a block reason string for Hermes ``pre_tool_call``, or None to allow."""
    if setting_disabled or is_disabled() or not isinstance(args, Mapping):
        return None
    if tool_name == "read_file":
        return check_read_file(args, session_cwd=session_cwd)
    if tool_name == "terminal":
        return check_terminal(args, session_cwd=session_cwd)
    return None
