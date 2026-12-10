#!/usr/bin/env python3
import json
import os
import stat
import sys
from typing import Optional

CODE_EXTS = {
    ".rs", ".go", ".py", ".pyi", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs",
    ".java", ".kt", ".swift", ".c", ".h", ".cc", ".cpp", ".hpp", ".cs", ".rb",
    ".php", ".scala", ".zig", ".lua", ".ex", ".exs", ".dart", ".vue", ".svelte",
    ".sh", ".bash", ".zsh",
}

MAX_LINES = 800
MAX_BYTES = 46_080
MAX_RANGE_LINES = 300
CHUNK_SIZE = 65_536
MAX_SCAN_BYTES = 2_097_152

ALLOW = {"decision": "allow"}


def is_under(path: str, root: str) -> bool:
    try:
        return os.path.commonpath([path, root]) == root
    except ValueError:
        return False


def positive_int(value) -> Optional[int]:
    if isinstance(value, int) and not isinstance(value, bool) and value >= 1:
        return value
    return None


def exceeds_single_call_ceiling(path: str, file_size: int, start_line: int) -> bool:
    try:
        with open(path, "rb") as f:
            head = f.read(4096)
            if not head or b"\x00" in head:
                return False
            f.seek(0)

            cur_line = 1
            offset = 0
            while cur_line < start_line and offset < MAX_SCAN_BYTES:
                chunk = f.read(CHUNK_SIZE)
                if not chunk:
                    return False
                pos = 0
                while cur_line < start_line:
                    nl = chunk.find(b"\n", pos)
                    if nl == -1:
                        offset += len(chunk) - pos
                        pos = len(chunk)
                        break
                    offset += (nl + 1) - pos
                    cur_line += 1
                    pos = nl + 1
                if cur_line == start_line:
                    f.seek(offset)
                    break

            if cur_line < start_line:
                return False

            rem_bytes = file_size - offset
            if rem_bytes > MAX_BYTES:
                return True
            if rem_bytes <= MAX_LINES:
                return False

            tail = f.read(MAX_BYTES + 1)
            if len(tail) > MAX_BYTES:
                return True
            rem_lines = tail.count(b"\n")
            if tail and not tail.endswith(b"\n"):
                rem_lines += 1
            return rem_lines > MAX_LINES
    except OSError:
        return False


def decide(payload: dict) -> dict:
    if os.environ.get("SPEEDREAD_HOOK_DISABLE", "").strip().lower() in ("1", "true", "yes"):
        return ALLOW

    if not isinstance(payload, dict):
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

    if base in ("SKILL.md", "transcript.jsonl", "transcript_full.jsonl"):
        return ALLOW

    transcript_path = payload.get("transcriptPath")
    if isinstance(transcript_path, str) and transcript_path:
        if path == os.path.realpath(os.path.expanduser(transcript_path)):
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

    if os.path.splitext(base)[1].lower() not in CODE_EXTS:
        return ALLOW

    try:
        st = os.stat(path)
    except OSError:
        return ALLOW

    if not stat.S_ISREG(st.st_mode) or st.st_size <= MAX_LINES:
        return ALLOW

    if not exceeds_single_call_ceiling(path, st.st_size, start_i):
        return ALLOW

    ws_root = next((w for w in ws if is_under(path, w)), ws[0]) if ws else os.path.realpath(cwd)
    size_kb = max(1, st.st_size // 1024)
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
