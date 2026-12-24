#!/usr/bin/env python3
import json
import os
import sys

sys.dont_write_bytecode = True
_SCRIPTS_DIR = os.path.dirname(os.path.abspath(__file__))
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from guard_common import (
    CHUNK_SIZE,
    CODE_EXTS,
    EXEMPT_BASENAMES,
    MAX_BYTES,
    MAX_LINES,
    MAX_RANGE_LINES,
    MAX_SCAN_BYTES,
    exceeds_single_call_ceiling,
    is_disabled,
    is_transcript_path,
    is_under,
    oversized_code_file_size,
    positive_int,
)

ALLOW = {"decision": "allow"}


def decide(payload: dict) -> dict:
    if is_disabled() or not isinstance(payload, dict):
        return ALLOW

    tc = payload.get("toolCall") or {}
    if not isinstance(tc, dict) or tc.get("name") != "read_file":
        return ALLOW

    args = tc.get("args") or {}
    if not isinstance(args, dict) or args.get("ByteOffset") is not None:
        return ALLOW

    start_i = positive_int(args.get("StartLine")) or 1
    raw_end = positive_int(args.get("EndLine"))
    end_i = raw_end if raw_end is not None and raw_end >= start_i else None
    if end_i is not None and (end_i - start_i + 1) <= MAX_RANGE_LINES:
        return ALLOW

    raw_path = args.get("Path")
    if not isinstance(raw_path, str) or not raw_path:
        return ALLOW

    raw_cwd = payload.get("cwd")
    cwd = raw_cwd if isinstance(raw_cwd, str) and raw_cwd else os.getcwd()
    path = os.path.realpath(os.path.join(cwd, os.path.expanduser(raw_path)))
    base = os.path.basename(path)

    if base in EXEMPT_BASENAMES or is_transcript_path(path, payload.get("transcriptPath")):
        return ALLOW

    agents_dir = os.path.realpath(os.path.expanduser("~/.agents"))
    if ("/.gemini/" in path and "/mcp/" in path) or is_under(path, agents_dir):
        return ALLOW

    ws = [
        os.path.realpath(os.path.expanduser(p))
        for p in (payload.get("workspacePaths") or [])
        if isinstance(p, str) and p
    ]

    raw_art = payload.get("artifactDirectoryPath")
    if isinstance(raw_art, str) and raw_art:
        art_dir = os.path.realpath(os.path.expanduser(raw_art))
        if is_under(path, art_dir) and not any(is_under(path, w) and is_under(w, art_dir) for w in ws):
            return ALLOW

    if ws:
        if not any(is_under(path, w) for w in ws):
            return ALLOW
    else:
        real_cwd = os.path.realpath(cwd)
        if any(seg in path for seg in ("/.gemini/", "/tmp/", "/private/tmp/")) or not is_under(path, real_cwd):
            return ALLOW

    file_size = oversized_code_file_size(path, start_i)
    if file_size is None:
        return ALLOW

    ws_root = next((w for w in ws if is_under(path, w)), ws[0]) if ws else os.path.realpath(cwd)
    size_kb = max(1, file_size // 1024)
    reason = (
        f"Source file exceeds read_file single-call limit ({MAX_LINES} lines or 46 KB, "
        f"file is {size_kb} KB). Call mcp_speedread-netbrah_speedread_read with "
        f'targets=["{path}"] and base_dir="{ws_root}" (batching any other files or '
        f"symbols you need), or pass a StartLine and EndLine range of at most {MAX_RANGE_LINES} lines."
    )
    return {"decision": "deny", "reason": reason}


def main() -> None:
    try:
        out = decide(json.load(sys.stdin))
    except Exception:
        out = ALLOW
    sys.stdout.write(json.dumps(out) + "\n")


if __name__ == "__main__":
    main()
