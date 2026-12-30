#!/usr/bin/env python3
import json
import os
import sys

sys.dont_write_bytecode = True
_SCRIPTS_DIR = os.path.dirname(os.path.abspath(__file__))
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from guard_common import (
    EXEMPT_BASENAMES,
    MAX_BYTES,
    MAX_LINES,
    MAX_RANGE_LINES,
    is_disabled,
    is_transcript_path,
    is_under,
    oversized_code_file_size,
)
from shell_guard import (
    GLOB_CHARS as _GLOB_CHARS,
    _parse_bat,
    _parse_cat,
    _parse_head,
    _parse_nl,
    _parse_sed,
    _parse_tail,
    extract_read_targets,
    has_shell_metachars,
)

ALLOW: dict = {}


def decide(payload: dict) -> dict:
    if is_disabled() or not isinstance(payload, dict):
        return ALLOW

    if payload.get("tool_name") != "Bash":
        return ALLOW

    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        return ALLOW

    cmd = tool_input.get("command")
    if not isinstance(cmd, str) or not cmd:
        return ALLOW

    extracted = extract_read_targets(cmd)
    if extracted is None:
        return ALLOW
    candidates, start_line = extracted

    raw_cwd = payload.get("cwd")
    cwd = raw_cwd if isinstance(raw_cwd, str) and raw_cwd else os.getcwd()
    real_cwd = os.path.realpath(os.path.expanduser(cwd))
    meta_roots = tuple(
        os.path.realpath(os.path.expanduser(d))
        for d in ("~/.agents", "~/.codex", "~/.claude", "~/.gemini")
    )
    transcript = payload.get("transcript_path")

    for raw_target in candidates:
        if not raw_target or any(c in raw_target for c in _GLOB_CHARS):
            continue
        path = os.path.realpath(os.path.join(real_cwd, os.path.expanduser(raw_target)))
        base = os.path.basename(path)
        if base in EXEMPT_BASENAMES or is_transcript_path(path, transcript):
            continue
        if any(is_under(path, r) for r in meta_roots) or not is_under(path, real_cwd):
            continue
        file_size = oversized_code_file_size(path, start_line)
        if file_size is None:
            continue

        size_kb = max(1, file_size // 1024)
        reason = (
            f"Source file exceeds speedread guard threshold ({MAX_LINES} lines or 46 KB, "
            f"file is {size_kb} KB). Call mcp__speedread__read with "
            f'targets=["{path}"] and base_dir="{real_cwd}" (batching any other files or '
            f"symbols you need), or read a bounded slice of at most {MAX_RANGE_LINES} lines "
            "(for example sed -n '1,200p')."
        )
        return {
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        }

    return ALLOW


def main() -> None:
    try:
        out = decide(json.load(sys.stdin))
    except Exception:
        out = ALLOW
    sys.stdout.write(json.dumps(out) + "\n")


if __name__ == "__main__":
    main()
