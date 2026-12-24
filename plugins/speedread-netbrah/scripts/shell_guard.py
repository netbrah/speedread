"""Pure shell read-dump parser shared by Codex and Hermes PreToolUse read guards."""

from __future__ import annotations

import os
import re
import shlex
from typing import List, Optional, Tuple

try:
    from .guard_common import MAX_BYTES, MAX_RANGE_LINES
except ImportError:
    from guard_common import MAX_BYTES, MAX_RANGE_LINES  # type: ignore[no-redef]

GLOB_CHARS = frozenset("*?[")
_UNQUOTED_META = frozenset("|&;><()`")
_NL_VALUE_FLAGS = frozenset({"-b", "-d", "-f", "-h", "-i", "-l", "-n", "-s", "-v", "-w"})
_NL_LONG_VALUE_FLAGS = frozenset({
    "--body-numbering", "--section-delimiter", "--footer-numbering",
    "--header-numbering", "--line-increment", "--join-blank-lines",
    "--number-format", "--number-separator", "--starting-line-number",
    "--number-width",
})
_BAT_VALUE_FLAGS = frozenset({
    "-l", "--language", "-H", "--highlight-line", "--theme", "--style",
    "--pager", "--file-name", "--tabs", "--terminal-width", "--map-syntax",
    "--decorations", "--color", "--italic-text", "--paging", "--wrap",
})
_SED_RANGE_RE = re.compile(r"^(\d+),(\d+)p(?:;\s*\d+q)?$")
_SED_TO_EOF_RE = re.compile(r"^(\d+),\$p$")
_INT_RE = re.compile(r"^[+-]?\d+$")


def has_shell_metachars(cmd: str) -> bool:
    if "\n" in cmd or "\r" in cmd:
        return True
    in_single = False
    in_double = False
    i = 0
    n = len(cmd)
    while i < n:
        ch = cmd[i]
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue
        if ch == "\\":
            i += 2
            continue
        if in_double:
            if ch == '"':
                in_double = False
            elif ch == "`" or (ch == "$" and i + 1 < n and cmd[i + 1] == "("):
                return True
            i += 1
            continue
        if ch == "'":
            in_single = True
        elif ch == '"':
            in_double = True
        elif ch in _UNQUOTED_META or (ch == "$" and i + 1 < n and cmd[i + 1] == "("):
            return True
        i += 1
    return in_single or in_double


def _parse_cat(args: List[str]) -> Optional[Tuple[List[str], int]]:
    files: List[str] = []
    after_dd = False
    for a in args:
        if not after_dd and a == "--":
            after_dd = True
            continue
        if not after_dd and a.startswith("-"):
            continue
        files.append(a)
    return (files, 1) if files else None


def _parse_bat(args: List[str]) -> Optional[Tuple[List[str], int]]:
    files: List[str] = []
    min_start: Optional[int] = None
    ranges: List[Optional[int]] = []
    after_dd = False
    i = 0
    while i < len(args):
        a = args[i]
        if not after_dd and a == "--":
            after_dd = True
            i += 1
            continue
        if not after_dd and a.startswith("-"):
            range_val = None
            if a in ("-r", "--line-range"):
                if i + 1 >= len(args):
                    return None
                range_val = args[i + 1]
                i += 2
            elif a.startswith("--line-range="):
                range_val = a.split("=", 1)[1]
                i += 1
            elif a.startswith("-r") and len(a) > 2:
                range_val = a[2:]
                i += 1
            elif a in _BAT_VALUE_FLAGS:
                i += 2
                continue
            else:
                i += 1
                continue
            parts = range_val.split(":", 1)
            if len(parts) == 2 and parts[0].isdigit() and parts[1].isdigit():
                s, e = int(parts[0]), int(parts[1])
                if s >= 1 and e >= s:
                    ranges.append(e - s + 1)
                    min_start = s if min_start is None else min(min_start, s)
                else:
                    ranges.append(None)
            elif len(parts) == 2 and parts[0].isdigit() and parts[1] == "":
                s = max(1, int(parts[0]))
                min_start = s if min_start is None else min(min_start, s)
                ranges.append(None)
            elif len(parts) == 2 and parts[0] == "" and parts[1].isdigit():
                min_start = 1
                ranges.append(int(parts[1]))
            else:
                ranges.append(None)
            continue
        files.append(a)
        i += 1
    if not files:
        return None
    if ranges and all(r is not None for r in ranges) and sum(ranges) <= MAX_RANGE_LINES:
        return None
    return files, (min_start or 1)


def _parse_nl(args: List[str]) -> Optional[Tuple[List[str], int]]:
    files: List[str] = []
    after_dd = False
    i = 0
    while i < len(args):
        a = args[i]
        if not after_dd and a == "--":
            after_dd = True
            i += 1
            continue
        if not after_dd and a.startswith("-"):
            if a in _NL_VALUE_FLAGS or a in _NL_LONG_VALUE_FLAGS:
                i += 2
                continue
            i += 1
            continue
        files.append(a)
        i += 1
    return (files, 1) if files else None


def _parse_head(args: List[str]) -> Optional[Tuple[List[str], int]]:
    files: List[str] = []
    line_spec: Optional[str] = None
    byte_spec: Optional[str] = None
    after_dd = False
    i = 0
    while i < len(args):
        a = args[i]
        if not after_dd and a == "--":
            after_dd = True
            i += 1
            continue
        if not after_dd and a.startswith("-") and a != "-":
            if a in ("-n", "--lines"):
                if i + 1 >= len(args):
                    return None
                line_spec = args[i + 1]
                i += 2
                continue
            if a.startswith("--lines="):
                line_spec = a.split("=", 1)[1]
                i += 1
                continue
            if a.startswith("-n") and len(a) > 2:
                line_spec = a[2:]
                i += 1
                continue
            if a in ("-c", "--bytes"):
                if i + 1 >= len(args):
                    return None
                byte_spec = args[i + 1]
                i += 2
                continue
            if a.startswith("--bytes="):
                byte_spec = a.split("=", 1)[1]
                i += 1
                continue
            if a.startswith("-c") and len(a) > 2:
                byte_spec = a[2:]
                i += 1
                continue
            if len(a) >= 2 and a[1:].isdigit():
                line_spec = a[1:]
                i += 1
                continue
            i += 1
            continue
        if a != "-":
            files.append(a)
        i += 1

    if not files:
        return None
    if byte_spec is not None:
        if not _INT_RE.match(byte_spec):
            return None
        val = int(byte_spec)
        if 0 <= val <= MAX_BYTES:
            return None
        return files, 1
    if line_spec is None:
        return None
    if not _INT_RE.match(line_spec):
        return None
    val = int(line_spec)
    if 0 <= val <= MAX_RANGE_LINES:
        return None
    return files, 1


def _parse_tail(args: List[str]) -> Optional[Tuple[List[str], int]]:
    files: List[str] = []
    line_spec: Optional[str] = None
    byte_spec: Optional[str] = None
    after_dd = False
    i = 0
    while i < len(args):
        a = args[i]
        if not after_dd and a == "--":
            after_dd = True
            i += 1
            continue
        if not after_dd and a.startswith("-") and a != "-":
            if a in ("-f", "-F", "--follow") or (not a.startswith("--") and ("f" in a[1:] or "F" in a[1:])):
                return None
            if a in ("-n", "--lines"):
                if i + 1 >= len(args):
                    return None
                line_spec = args[i + 1]
                i += 2
                continue
            if a.startswith("--lines="):
                line_spec = a.split("=", 1)[1]
                i += 1
                continue
            if a.startswith("-n") and len(a) > 2:
                line_spec = a[2:]
                i += 1
                continue
            if a in ("-c", "--bytes"):
                if i + 1 >= len(args):
                    return None
                byte_spec = args[i + 1]
                i += 2
                continue
            if a.startswith("--bytes="):
                byte_spec = a.split("=", 1)[1]
                i += 1
                continue
            if a.startswith("-c") and len(a) > 2:
                byte_spec = a[2:]
                i += 1
                continue
            if len(a) >= 2 and a[1:].isdigit():
                line_spec = a[1:]
                i += 1
                continue
            i += 1
            continue
        if not after_dd and a.startswith("+") and a[1:].isdigit():
            line_spec = a
            i += 1
            continue
        if a != "-":
            files.append(a)
        i += 1

    if not files:
        return None
    if byte_spec is not None:
        if not _INT_RE.match(byte_spec):
            return None
        if byte_spec.startswith("+"):
            return files, 1
        val = abs(int(byte_spec))
        if val <= MAX_BYTES:
            return None
        return files, 1
    if line_spec is None:
        return None
    if not _INT_RE.match(line_spec):
        return None
    if line_spec.startswith("+"):
        return files, max(1, int(line_spec[1:]))
    val = abs(int(line_spec))
    if val <= MAX_RANGE_LINES:
        return None
    return files, 1


def _parse_sed(args: List[str]) -> Optional[Tuple[List[str], int]]:
    quiet = False
    exprs: List[str] = []
    positionals: List[str] = []
    after_dd = False
    i = 0
    while i < len(args):
        a = args[i]
        if not after_dd and a == "--":
            after_dd = True
            i += 1
            continue
        if not after_dd and a.startswith("-") and a != "-":
            if a == "--in-place" or a.startswith("--in-place="):
                return None
            if a in ("-f", "--file") or a.startswith("--file="):
                return None
            if a in ("--quiet", "--silent"):
                quiet = True
                i += 1
                continue
            if a in ("-e", "--expression"):
                if i + 1 >= len(args):
                    return None
                exprs.append(args[i + 1])
                i += 2
                continue
            if a.startswith("--expression="):
                exprs.append(a.split("=", 1)[1])
                i += 1
                continue
            if not a.startswith("--"):
                flags = a[1:]
                if "i" in flags or "f" in flags:
                    return None
                if "n" in flags:
                    quiet = True
                if "e" in flags:
                    idx = flags.index("e")
                    rest = flags[idx + 1 :]
                    if rest:
                        exprs.append(rest)
                        i += 1
                    else:
                        if i + 1 >= len(args):
                            return None
                        exprs.append(args[i + 1])
                        i += 2
                    continue
            i += 1
            continue
        positionals.append(a)
        i += 1

    if not quiet:
        return None
    if not exprs:
        if len(positionals) < 2:
            return None
        expr = positionals[0]
        files = [f for f in positionals[1:] if f != "-"]
    else:
        if len(exprs) != 1 or not positionals:
            return None
        expr = exprs[0]
        files = [f for f in positionals if f != "-"]

    if not files:
        return None
    expr = expr.strip()
    if expr == "p":
        return files, 1
    m = _SED_TO_EOF_RE.match(expr)
    if m:
        return files, max(1, int(m.group(1)))
    m = _SED_RANGE_RE.match(expr)
    if m:
        s, e = int(m.group(1)), int(m.group(2))
        if s >= 1 and e >= s and (e - s + 1) <= MAX_RANGE_LINES:
            return None
        return files, max(1, s)
    return None


def extract_read_targets(cmd: str) -> Optional[Tuple[List[str], int]]:
    if not cmd or not cmd.strip() or has_shell_metachars(cmd):
        return None
    try:
        argv = shlex.split(cmd, posix=True)
    except ValueError:
        return None
    if not argv:
        return None
    prog = os.path.basename(argv[0])
    args = argv[1:]
    if prog == "cat":
        return _parse_cat(args)
    if prog in ("bat", "batcat"):
        return _parse_bat(args)
    if prog == "nl":
        return _parse_nl(args)
    if prog == "head":
        return _parse_head(args)
    if prog == "tail":
        return _parse_tail(args)
    if prog == "sed":
        return _parse_sed(args)
    return None
