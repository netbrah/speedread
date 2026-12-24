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
    MAX_LINES,
    MAX_RANGE_LINES,
    is_disabled,
    is_transcript_path,
    is_under,
    oversized_code_file_size,
    positive_int,
)

ALLOW: dict = {}


def decide(payload: dict) -> dict:
    if is_disabled() or not isinstance(payload, dict):
        return ALLOW

    if payload.get("tool_name") != "Read":
        return ALLOW

    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict) or tool_input.get("pages") is not None:
        return ALLOW

    start_i = positive_int(tool_input.get("offset")) or 1
    limit_i = positive_int(tool_input.get("limit"))
    if limit_i is not None and limit_i <= MAX_RANGE_LINES:
        return ALLOW

    raw_path = tool_input.get("file_path")
    if not isinstance(raw_path, str) or not raw_path:
        return ALLOW

    raw_cwd = payload.get("cwd")
    cwd = raw_cwd if isinstance(raw_cwd, str) and raw_cwd else os.getcwd()
    real_cwd = os.path.realpath(os.path.expanduser(cwd))
    path = os.path.realpath(os.path.join(real_cwd, os.path.expanduser(raw_path)))
    base = os.path.basename(path)

    if base in EXEMPT_BASENAMES or is_transcript_path(path, payload.get("transcript_path")):
        return ALLOW

    for meta_root in ("~/.agents", "~/.claude"):
        if is_under(path, os.path.realpath(os.path.expanduser(meta_root))):
            return ALLOW

    roots = []
    project_dir = os.environ.get("CLAUDE_PROJECT_DIR", "").strip()
    if project_dir:
        roots.append(os.path.realpath(os.path.expanduser(project_dir)))
    if real_cwd not in roots:
        roots.append(real_cwd)

    if not any(is_under(path, r) for r in roots):
        return ALLOW

    file_size = oversized_code_file_size(path, start_i)
    if file_size is None:
        return ALLOW

    ws_root = next((r for r in roots if is_under(path, r)), real_cwd)
    size_kb = max(1, file_size // 1024)
    reason = (
        f"Source file exceeds speedread guard threshold ({MAX_LINES} lines or 46 KB, "
        f"file is {size_kb} KB). Call mcp__plugin_speedread-netbrah_speedread__read with "
        f'targets=["{path}"] and base_dir="{ws_root}" (batching any other files or '
        f"symbols you need), or pass Read with offset and limit <= {MAX_RANGE_LINES} "
        "(for example to inspect lines before Edit)."
    )
    return {
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    }


def main() -> None:
    try:
        out = decide(json.load(sys.stdin))
    except Exception:
        out = ALLOW
    sys.stdout.write(json.dumps(out) + "\n")


if __name__ == "__main__":
    main()
