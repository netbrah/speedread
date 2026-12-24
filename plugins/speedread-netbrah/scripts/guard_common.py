import os
import stat
from typing import Optional

CODE_EXTS = {
    ".rs", ".go", ".py", ".pyi", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs",
    ".java", ".kt", ".swift", ".c", ".h", ".cc", ".cpp", ".hpp", ".cs", ".rb",
    ".php", ".scala", ".zig", ".lua", ".ex", ".exs", ".dart", ".vue", ".svelte",
    ".sh", ".bash", ".zsh",
}

EXEMPT_BASENAMES = {"SKILL.md", "transcript.jsonl", "transcript_full.jsonl"}

MAX_LINES = 800
MAX_BYTES = 46_080
MAX_RANGE_LINES = 300
CHUNK_SIZE = 65_536
MAX_SCAN_BYTES = 2_097_152


def is_disabled() -> bool:
    return os.environ.get("SPEEDREAD_HOOK_DISABLE", "").strip().lower() in ("1", "true", "yes")


def is_under(path: str, root: str) -> bool:
    try:
        return os.path.commonpath([path, root]) == root
    except ValueError:
        return False


def positive_int(value) -> Optional[int]:
    if isinstance(value, int) and not isinstance(value, bool) and value >= 1:
        return value
    return None


def is_transcript_path(path: str, transcript_path) -> bool:
    if isinstance(transcript_path, str) and transcript_path:
        return path == os.path.realpath(os.path.expanduser(transcript_path))
    return False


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


def oversized_code_file_size(path: str, start_line: int) -> Optional[int]:
    if os.path.splitext(os.path.basename(path))[1].lower() not in CODE_EXTS:
        return None
    try:
        st = os.stat(path)
    except OSError:
        return None
    if not stat.S_ISREG(st.st_mode) or st.st_size <= MAX_LINES:
        return None
    if not exceeds_single_call_ceiling(path, st.st_size, start_line):
        return None
    return st.st_size
