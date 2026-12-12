#!/usr/bin/env python3
"""Adoption from transcripts: which tools an agent actually called.

Trial-level and step-level definitions for the description A/B harness.
The numbers come from tool-call events, not from the model's own claim
that it used a tool.

Three runners feed this module:
  - GitHub Copilot CLI transcripts name tools ``speedread-read`` (one hyphen).
  - Grok CLI names MCP tools ``speedread__read`` (two underscores), usually
    inside a ``use_tool`` call whose ``tool_name`` is that catalog key.
  - Antigravity CLI names MCP tools ``mcp_<plugin>_speedread_<leaf>`` (or
    inside ``call_mcp_tool`` with ``ServerName`` and ``ToolName``).
  - Only ``read``, ``search``, ``map``, and ``trace`` count toward adoption.
    Other speedread leaves (such as ``context``) are classified as ``other``
    and recorded separately in ``other_speedread_calls`` and
    ``other_speedread_tools``.

A trial **used speedread** when any step's effective tool is a counted
speedread tool (``read``, ``search``, ``map``, or ``trace``). ``search_tool``
(discovering the catalog) does not count. A failed or denied call still
counts: the model asked for the tool.

Step-level shares are over **code-reading steps** only. One tool call is one
step. Classes:

  speedread   a counted speedread tool (``read`` / ``search`` / ``map`` /
              ``trace``, including via ``use_tool`` or ``call_mcp_tool``)
  native      built-in file readers: Copilot ``view`` / ``grep`` / ``glob`` /
              ``rg``, Grok ``read_file`` / ``grep`` / ``list_dir`` / ``glob``,
              Antigravity ``read_file``
  shell       a shell step whose command is a reader (see below)
  other       not a code-reading step

Shell classification (the whole step, not each pipeline segment):

  1. Split the command on ``&&``, ``||``, ``;``, ``|``, and newlines, but not
     inside single or double quotes.
  2. If any segment is a test, build, or VCS write (``go test``, ``pytest``,
     ``cargo test``, ``git commit``, …), the step is **other**. A ``cat``
     chained with ``pytest`` is an execution step, not a read. This matches
     the previous coding harness, which vetoed the step when a runner matched.
  3. Otherwise, if any segment's command word is a reader, the step is
     **shell**. Readers: ``cat head tail sed less more grep rg ag find ls tree
     nl awk wc bat gawk nawk mawk fd exa eza tac``, plus ``git grep``,
     ``git ls-files``, ``git ls-tree``, ``git show``, and ``git diff``.
     ``sed -i`` / ``sed --in-place`` is an edit, not a reader.
  4. Otherwise the step is **other**.

Not code-reading steps: edits (``search_replace``, ``edit``, ``write``, …),
``search_tool``, web tools, subagents, tests, builds, and shell commands that
do not read source (``echo``, ``mkdir``, ``git commit``).
"""

import json
import re
import sys
from pathlib import Path

_SPEEDREAD_PREFIXES = (
    "mcp_speedread-netbrah_speedread_",
    "mcp__speedread__",
    "mcp_speedread_",
    "speedread__",
    "speedread-",
)

NATIVE_READ = {
    "view", "grep", "glob", "rg",
    "read_file", "view_file", "grep_search", "find_by_name",
    "list_dir", "glob_file_search",
}

# Antigravity's shell tool is run_command (arg CommandLine).
SHELL_TOOLS = {"bash", "shell", "run_terminal_command", "run_terminal_cmd", "run_command"}

EDIT_TOOLS = {
    "edit", "create", "str_replace_editor", "write", "apply_patch", "str_replace",
    "search_replace", "edit_file", "write_file",
}

_READERS = {
    "cat", "head", "tail", "sed", "less", "more", "grep", "rg", "ag", "find",
    "ls", "tree", "nl", "awk", "wc", "bat", "gawk", "nawk", "mawk", "fd",
    "exa", "eza", "tac",
}

_GIT_READS = {"grep", "ls-files", "ls-tree", "show", "diff"}

_RUNNER = re.compile(
    r"^(?:go\s+(?:test|build|vet|run|fmt)|pytest|python3?\s+-m\s+(?:pytest|unittest)|cargo\s+(?:test|build|check|run|clippy|fmt)"
    r"|npm\s+(?:test|run)|pnpm|yarn\s+test|make|ctest"
    r"|git\s+(?:commit|add|push|pull|checkout|switch|merge|rebase|reset|stash))\b"
)

_ENV_ASSIGN = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")


def effective_name(tool, args=None):
    name, _ = _unwrap_tool_wrapper(tool, args or {})
    return name


_COUNTED_LEAVES = {"read", "search", "map", "trace"}
_MCP_PLUGIN_SPEEDREAD_RE = re.compile(r"^mcp_.+_speedread_(.+)$")
_MCP_SPEEDREAD_VARIANT_RE = re.compile(r"^mcp_speedread(?:-[^_]+)?_(.+)$")


def speedread_leaf(name):
    """The tool leaf after a speedread prefix, or None if this is not a speedread tool."""
    if not name or not isinstance(name, str):
        return None
    n = name.strip()
    for prefix in _SPEEDREAD_PREFIXES:
        if n.startswith(prefix):
            return n[len(prefix):]
    m = _MCP_PLUGIN_SPEEDREAD_RE.match(n)
    if m:
        return m.group(1)
    m = _MCP_SPEEDREAD_VARIANT_RE.match(n)
    if m:
        return m.group(1)
    return None


def is_counted_speedread_tool(name):
    return speedread_leaf(name) in _COUNTED_LEAVES


def _parse_args_dict(payload):
    if isinstance(payload, dict):
        return payload
    if isinstance(payload, str):
        try:
            parsed = json.loads(payload)
            return parsed if isinstance(parsed, dict) else {"_raw": payload}
        except json.JSONDecodeError:
            return {"_raw": payload}
    return {}


def _unwrap_tool_wrapper(tool, args):
    if not isinstance(args, dict):
        return tool, args or {}
    if tool == "use_tool":
        inner = args.get("tool_name") or args.get("toolName") or args.get("name")
        if not inner or not isinstance(inner, str):
            return tool, args
        payload = _parse_args_dict(args.get("tool_input") or args.get("toolInput") or {})
        return inner, payload
    if tool == "call_mcp_tool":
        inner = args.get("ToolName") or args.get("toolName") or args.get("tool_name") or args.get("name")
        if not inner or not isinstance(inner, str):
            return tool, args
        server = args.get("ServerName") or args.get("serverName") or args.get("server_name") or ""
        payload = _parse_args_dict(
            args["Arguments"] if "Arguments" in args else args.get("arguments")
        )
        if isinstance(server, str) and server.strip():
            srv = server.strip()
            if not (inner.startswith(f"mcp_{srv}_") or speedread_leaf(inner) is not None):
                inner = f"mcp_{srv}_{inner}"
        return inner, payload
    return tool, args


def shell_command(args):
    if not isinstance(args, dict):
        return ""
    cmd = (
        args.get("command")
        or args.get("cmd")
        or args.get("cmd_line")
        or args.get("CommandLine")
        or ""
    )
    return cmd if isinstance(cmd, str) else ""


def split_segments(command):
    """Split on shell operators outside quotes. Quotes are not fully parsed
    (no ``$()``), which is enough to keep ``echo "a && b"`` as one segment."""
    parts, buf = [], []
    quote = None
    i, n = 0, len(command)
    while i < n:
        c = command[i]
        if quote:
            buf.append(c)
            if c == quote:
                if quote == "'":
                    quote = None
                else:
                    bs = 0
                    j = i - 1
                    while j >= 0 and command[j] == "\\":
                        bs += 1
                        j -= 1
                    if bs % 2 == 0:
                        quote = None
            i += 1
            continue
        if c == "\\" and i + 1 < n:
            buf.append(c)
            buf.append(command[i + 1])
            i += 2
            continue
        if c in ("'", '"'):
            quote = c
            buf.append(c)
            i += 1
            continue
        if command.startswith("&&", i) or command.startswith("||", i):
            parts.append("".join(buf))
            buf = []
            i += 2
            continue
        if c in (";", "|", "\n"):
            parts.append("".join(buf))
            buf = []
            i += 1
            continue
        buf.append(c)
        i += 1
    parts.append("".join(buf))
    return [p.strip() for p in parts if p.strip()]


_CMD_WRAPPERS = {"sudo", "command", "exec", "time", "env", "nohup", "nice", "timeout", "stdbuf"}


def _command_words(segment):
    words = segment.split()
    while words:
        w = words[0]
        if _ENV_ASSIGN.match(w):
            words = words[1:]
            continue
        base = w.rsplit("/", 1)[-1]
        if base in _CMD_WRAPPERS:
            words = words[1:]
            if base == "env":
                while words and words[0].startswith("-"):
                    flag = words[0]
                    words = words[1:]
                    if flag in {"-u", "--unset", "-C", "--chdir"} and words:
                        words = words[1:]
            elif base == "nice":
                if len(words) >= 2 and words[0] == "-n":
                    words = words[2:]
            elif base == "timeout":
                while words and words[0].startswith("-"):
                    flag = words[0]
                    words = words[1:]
                    if flag in {"-k", "-s", "--kill-after", "--signal"} and words:
                        words = words[1:]
                if words and re.match(r"^\d+(?:\.\d+)?[smhd]?$", words[0]):
                    words = words[1:]
            elif base == "stdbuf":
                while words and words[0].startswith("-"):
                    flag = words[0]
                    words = words[1:]
                    if flag in {"-i", "-o", "-e"} and words:
                        words = words[1:]
            continue
        break
    if not words:
        return []
    words[0] = words[0].rsplit("/", 1)[-1]
    return words


def _segment_is_runner(segment):
    words = _command_words(segment)
    if not words:
        return False
    return bool(_RUNNER.match(" ".join(words)))


def _segment_is_reader(segment):
    words = _command_words(segment)
    if not words:
        return False
    cmd = words[0]
    if cmd == "git":
        return len(words) > 1 and words[1] in _GIT_READS
    if cmd == "sed" and any(w.startswith("-i") or w == "--in-place" or w.startswith("--in-place=") for w in words[1:]):
        return False
    return cmd in _READERS


def classify_shell(command):
    segments = split_segments(command or "")
    if any(_segment_is_runner(s) for s in segments):
        return "other"
    if any(_segment_is_reader(s) for s in segments):
        return "shell"
    return "other"


def classify_call(tool, args=None):
    """Return ``speedread``, ``native``, ``shell``, or ``other``."""
    name, args = _unwrap_tool_wrapper(tool, args or {})
    if is_counted_speedread_tool(name):
        return "speedread"
    if name in NATIVE_READ:
        return "native"
    if name in SHELL_TOOLS or name.lower() == "bash":
        return classify_shell(shell_command(args))
    return "other"


def summarize_calls(calls):
    """``calls`` is a list of ``{"tool", "args"}`` (args optional).

    Shares are ``None`` when the trial made no code-reading step, so a trial
    that only ran tests is not a 0% speedread share.
    """
    counts = {"speedread": 0, "native": 0, "shell": 0, "other": 0}
    tools = []
    other_speedread = []
    for c in calls:
        tool = c.get("tool")
        kind = classify_call(tool, c.get("args") or {})
        counts[kind] += 1
        name, _ = _unwrap_tool_wrapper(tool, c.get("args") or {})
        tools.append(name)
        leaf = speedread_leaf(name)
        if leaf and leaf not in _COUNTED_LEAVES:
            other_speedread.append(name)
    reading = counts["speedread"] + counts["native"] + counts["shell"]

    def share(k):
        return (counts[k] / reading) if reading else None

    return {
        "tools": tools,
        "tool_calls": len(calls),
        "used_speedread": counts["speedread"] > 0,
        "code_read_steps": reading,
        "speedread_steps": counts["speedread"],
        "native_steps": counts["native"],
        "shell_steps": counts["shell"],
        "other_steps": counts["other"],
        "speedread_share": share("speedread"),
        "native_share": share("native"),
        "shell_share": share("shell"),
        "other_speedread_calls": len(other_speedread),
        "other_speedread_tools": other_speedread,
    }


_BANNED = (
    (re.compile(r"speedread", re.I), "speedread"),
    (re.compile(r"\btrace\b", re.I), "trace"),
    (re.compile(r"MCP tools", re.I), "MCP tools"),
    (re.compile(r"use the MCP", re.I), "use the MCP"),
)


def prompt_violations(prompt):
    """Phrases that make an unprompted arm prompted. Empty if the prompt is clean."""
    return [label for rx, label in _BANNED if rx.search(prompt or "")]


def check_transcript(path, record):
    """Recompute adoption from a saved transcript and compare to the record.

    Returns a list of human-readable mismatches. Empty means the summary
    agrees with the transcript. Copilot JSONL and Grok streaming-json are
    both accepted; the caller passes events already parsed into calls when
    the file is Grok NDJSON and ``record`` carries ``calls``.
    """
    text = Path(path).read_text()
    calls = calls_from_copilot(text)
    if calls is None:
        calls = calls_from_agy(text)
    if calls is None:
        calls = calls_from_grok_file(text)
    got = summarize_calls(calls)
    bad = []
    if bool(record.get("used_speedread")) != got["used_speedread"]:
        bad.append(f"used_speedread record={record.get('used_speedread')} transcript={got['used_speedread']}")
    for key in ("speedread_steps", "native_steps", "shell_steps", "code_read_steps"):
        if key in record and record[key] != got[key]:
            bad.append(f"{key} record={record[key]} transcript={got[key]}")
    return bad


def calls_from_copilot(text):
    """Copilot JSONL tool events, or None if this is not that shape."""
    pending, calls, saw = {}, [], False
    for line in text.splitlines():
        try:
            e = json.loads(line)
        except json.JSONDecodeError:
            continue
        t, d = e.get("type"), e.get("data") or {}
        if t == "tool.execution_start":
            saw = True
            pending[d.get("toolCallId")] = {"tool": d.get("toolName"), "args": d.get("arguments") or {}}
        elif t == "tool.execution_complete":
            saw = True
            c = pending.pop(d.get("toolCallId"), {"tool": "?", "args": {}})
            calls.append(c)
    return calls if saw else None


_AGY_IN_FLIGHT_STATES = frozenset({"ACTIVE", "PENDING", "RUNNING", "IN_PROGRESS", "WAITING"})
_AGY_EVENT_KINDS = frozenset({"init", "step_update", "text_delta", "result", "error"})


def _first_id(*values):
    for val in values:
        if val is not None and val != "":
            return val
    return None


def _nested_response(obj):
    if isinstance(obj, dict):
        return obj.get("response") or ""
    return ""


def parse_agy_stream_events(text):
    calls = []
    by_key = {}
    pending = {}
    pending_unindexed = {}
    agent_response_ids = set()
    agent_response_unindexed = 0
    answer = ""
    fallback_answer = ""
    turn_deltas = []
    conversation_id = None
    status = None
    duration_seconds = None
    num_turns = None
    usage = {}
    bad_lines = 0
    saw = False
    turn_epoch = 0
    seen_tool_in_turn = False

    for line in (text or "").splitlines():
        raw = line.strip()
        if not raw:
            continue
        try:
            e = json.loads(raw)
        except json.JSONDecodeError:
            bad_lines += 1
            continue
        if not isinstance(e, dict):
            bad_lines += 1
            continue

        ev = e.get("event")
        if ev in _AGY_EVENT_KINDS:
            saw = True

        if ev == "step_update":
            su = e.get("step_update") or {}
            step_type = su.get("step_type")
            info = su.get("tool_info") or {}
            is_tool = step_type == "tool" or bool(info.get("name") or su.get("tool_name"))
            if is_tool:
                seen_tool_in_turn = True
                turn_deltas = []
                state = str(su.get("state") or "").upper()
                tool = info.get("name") or su.get("tool_name") or "?"
                raw_params = info.get("parameters") if info.get("parameters") is not None else su.get("parameters")
                params = _parse_args_dict(raw_params) if raw_params is not None else {}

                call_id = _first_id(info.get("tool_call_id"), info.get("call_id"))
                if call_id is not None:
                    step_key = ("call", call_id)
                else:
                    raw_idx = _first_id(su.get("step_index"), su.get("step_id"), su.get("id"))
                    step_key = ("turn", turn_epoch, raw_idx) if raw_idx is not None else None

                if state in _AGY_IN_FLIGHT_STATES:
                    if step_key is not None:
                        if params or step_key not in pending:
                            pending[step_key] = params
                    elif params:
                        pending_unindexed.setdefault(tool, []).append(params)
                    continue

                if step_key is not None:
                    prev = pending.pop(step_key, None)
                    if prev is None and step_key in by_key:
                        prev = calls[by_key[step_key]]["args"]
                    if not params and prev:
                        params = prev
                else:
                    prev_list = pending_unindexed.get(tool)
                    prev = prev_list.pop(0) if prev_list else None
                    if not params and prev:
                        params = prev

                record = {"tool": tool, "args": params, "state": state, "su": su, "info": info}
                if step_key is not None:
                    if step_key in by_key:
                        calls[by_key[step_key]] = record
                    else:
                        by_key[step_key] = len(calls)
                        calls.append(record)
                else:
                    calls.append(record)
            elif step_type == "agent_response":
                if seen_tool_in_turn:
                    turn_epoch += 1
                    seen_tool_in_turn = False
                state = str(su.get("state") or "").upper()
                if state == "DONE":
                    step_idx = _first_id(su.get("step_index"), su.get("step_id"), su.get("id"))
                    if step_idx is not None:
                        agent_response_ids.add((turn_epoch, step_idx))
                    else:
                        agent_response_unindexed += 1
                td_chunk = su.get("text_delta")
                if isinstance(td_chunk, str) and td_chunk:
                    turn_deltas.append(td_chunk)
                txt = (
                    su.get("text")
                    or su.get("content")
                    or _nested_response(su.get("agent_response"))
                )
                if isinstance(txt, str) and txt.strip():
                    fallback_answer = txt
                    turn_deltas = []
            elif step_type in {"planner_response", "assistant", "text", "response"}:
                txt = (
                    su.get("text")
                    or su.get("content")
                    or _nested_response(su.get("planner_response"))
                )
                if isinstance(txt, str) and txt.strip():
                    fallback_answer = txt
                    turn_deltas = []
        elif ev == "text_delta":
            chunk = e.get("text")
            if not isinstance(chunk, str):
                td = e.get("text_delta")
                if isinstance(td, dict):
                    chunk = td.get("text")
                elif isinstance(td, str):
                    chunk = td
            if isinstance(chunk, str) and chunk:
                turn_deltas.append(chunk)
        elif ev == "result":
            res = e.get("result") or {}
            conversation_id = res.get("conversation_id") or conversation_id
            status = res.get("status") or status
            if isinstance(res.get("response"), str):
                answer = res["response"]
            if res.get("duration_seconds") is not None:
                duration_seconds = res["duration_seconds"]
            if res.get("num_turns") is not None:
                num_turns = res["num_turns"]
            if isinstance(res.get("usage"), dict):
                usage = res["usage"]

    streamed = "".join(turn_deltas)
    if not answer.strip():
        if streamed.strip():
            answer = streamed
        elif fallback_answer.strip():
            answer = fallback_answer

    return {
        "saw_agy": saw,
        "calls": calls,
        "answer": answer,
        "conversation_id": conversation_id,
        "status": status,
        "duration_seconds": duration_seconds,
        "num_turns": num_turns,
        "model_calls": len(agent_response_ids) + agent_response_unindexed,
        "usage": usage,
        "bad_lines": bad_lines,
    }


def calls_from_agy(text):
    """Antigravity ``--output-format stream-json`` NDJSON tool events, or None."""
    parsed = parse_agy_stream_events(text)
    if not parsed["saw_agy"]:
        return None
    return [{"tool": r["tool"], "args": r["args"]} for r in parsed["calls"]]


def calls_from_grok_file(text):
    from grok_transcript import parse_streaming_json
    return parse_streaming_json(text)["calls"]


def main():
    """``python3 evals/adoption.py check RUN_DIR`` — recompute every trial from its transcript."""
    if len(sys.argv) != 3 or sys.argv[1] != "check":
        print("usage: python3 evals/adoption.py check RUN_DIR", file=sys.stderr)
        return 2
    run = Path(sys.argv[2])
    recs = [json.loads(l) for l in (run / "trials.jsonl").read_text().splitlines() if l.strip()]
    mismatches, checked = [], 0
    for r in recs:
        if r.get("status") in {"skipped", "error"} and not r.get("tools"):
            continue
        name = f"{r['task']}__{r['condition']}__{r['trial']}"
        if r.get("model"):
            alt = run / "transcripts" / f"{name}__{r['model']}.jsonl"
            path = alt if alt.exists() else run / "transcripts" / f"{name}.jsonl"
        else:
            path = run / "transcripts" / f"{name}.jsonl"
        if not path.exists():
            mismatches.append(f"{name}: transcript missing ({path.name})")
            continue
        checked += 1
        for m in check_transcript(path, r):
            mismatches.append(f"{name}: {m}")
    if mismatches:
        print(f"{len(mismatches)} mismatches in {checked} transcripts:")
        print("\n".join(mismatches))
        return 1
    print(f"adoption check ok: {checked} transcripts agree with trials.jsonl ({len(recs)} records)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
