#!/usr/bin/env python3
"""Scoped Antigravity (``agy -p``) benchmark harness for speedread plugins.

Drives ``agy -p --output-format stream-json`` against throwaway workspace
snapshots of the target repository, loading a plugin from
``<ws>/.agents/plugins/speedread-netbrah/`` to shadow any global install:

  baseline   empty shadow plugin.json (version 0.2.1-netbrah.99), no MCP,
             no rules, no hooks, no skills
  available  copy of ``plugins/speedread-netbrah/`` stripped to lazy MCP and
             skill only (no rules, no hooks, no eager ``tools`` map)
  plugin     copy of ``plugins/speedread-netbrah/`` with optional
             ``--overlay-dir`` (e.g. ``mcp_config.json``, ``rules/speedread.md``,
             ``hooks.json``, ``scripts/*``)
"""

import argparse
import json
import os
import re
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import adoption  # noqa: E402

PLUGIN_NAME = "speedread-netbrah"
VALID_CONDITIONS = ("baseline", "available", "plugin")
_IN_FLIGHT_STATES = {"PENDING", "RUNNING", "IN_PROGRESS", "WAITING"}

_HOOK_OVERWRITE_OUT_RE = re.compile(
    r"(?:"
    r"\bCommandLine\b[^\n]*(?:rewrit|overwrit|replac|redirect|updat|modif|chang|hook|notice|speedread)"
    r"|(?:rewrit|overwrit|replac|redirect|updat|modif|chang|hook|notice|speedread)[^\n]*\bCommandLine\b"
    r"|\[(?:hook|pretooluse|speedread)\][^\n]*(?:CommandLine|speedread\.sh)"
    r")",
    re.I,
)
_HOOK_DENIAL_OUT_RE = re.compile(
    r"(?:"
    r"(?:denied|blocked|rejected|disallowed)\s+by\s+(?:pretooluse|pre_tool_use|hook)"
    r"|hook\s+(?:denied|blocked|rejected|disallowed)"
    r"|permissionDecision[\"':=\s]+deny\b"
    r"|PreToolUse[^\n]*(?:deny|denied|block|blocked|reject|rejected)"
    r")",
    re.I,
)


def _parse_dict(value):
    if isinstance(value, dict):
        return value
    if isinstance(value, str):
        try:
            parsed = json.loads(value)
            return parsed if isinstance(parsed, dict) else {"_raw": value}
        except json.JSONDecodeError:
            return {"_raw": value}
    return {}


def _to_text(value):
    if value is None:
        return ""
    if isinstance(value, str):
        return value
    return json.dumps(value)


def _nested_response(obj):
    if isinstance(obj, dict):
        return obj.get("response") or ""
    return ""


def _is_hook_overwrite(tool_name, params, output_text, su, info):
    if su.get("hook_overwrite") or info.get("hook_overwrite"):
        return True
    if output_text and _HOOK_OVERWRITE_OUT_RE.search(output_text):
        return True
    return False


def _is_hook_denial(state, output_text, su, info):
    if state in {"DENIED", "BLOCKED"}:
        return True
    if su.get("hook_denied") or info.get("hook_denied"):
        return True
    if su.get("decision") == "deny" or info.get("decision") == "deny":
        return True
    if output_text and _HOOK_DENIAL_OUT_RE.search(output_text):
        return True
    err_text = _to_text(su.get("error") or info.get("error"))
    if err_text and _HOOK_DENIAL_OUT_RE.search(err_text):
        return True
    if state in {"ERROR", "FAILED", "CANCELLED"} and output_text:
        if re.search(r"\b(?:hook|PreToolUse)\b", output_text, re.I) and re.search(
            r"\b(?:deny|denied|block|blocked|reject|rejected)\b", output_text, re.I
        ):
            return True
    return False


def parse_agy_stream(text):
    """Parse ``agy --output-format stream-json`` NDJSON into calls, answer, usage, and hook counts."""
    calls = []
    by_id = {}
    agent_response_ids = set()
    agent_response_unindexed = 0
    answer = ""
    fallback_answer = ""
    conversation_id = None
    status = None
    duration_seconds = None
    num_turns = None
    usage = {}
    bad_lines = 0

    for line in (text or "").splitlines():
        raw = line.strip()
        if not raw:
            continue
        try:
            ev = json.loads(raw)
        except json.JSONDecodeError:
            bad_lines += 1
            continue
        if not isinstance(ev, dict):
            bad_lines += 1
            continue

        kind = ev.get("event")
        if kind == "step_update":
            su = ev.get("step_update") or {}
            step_type = su.get("step_type")
            info = su.get("tool_info") or {}
            is_tool = step_type == "tool" or bool(info.get("name") or su.get("tool_name"))
            if is_tool:
                state = str(su.get("state") or "").upper()
                if state in _IN_FLIGHT_STATES:
                    continue
                tool_name = info.get("name") or su.get("tool_name") or "?"
                raw_params = info.get("parameters") if "parameters" in info else su.get("parameters")
                params = _parse_dict(raw_params)
                raw_output = info.get("output") if "output" in info else su.get("output")
                output_text = _to_text(raw_output)
                call = {
                    "tool": tool_name,
                    "args": params,
                    "state": state,
                    "output": output_text,
                    "hook_overwrite": _is_hook_overwrite(tool_name, params, output_text, su, info),
                    "hook_denial": _is_hook_denial(state, output_text, su, info),
                }
                step_id = (
                    su.get("step_index")
                    if su.get("step_index") is not None
                    else (
                        su.get("step_id")
                        or su.get("id")
                        or info.get("tool_call_id")
                        or info.get("call_id")
                    )
                )
                if step_id is not None:
                    if step_id in by_id:
                        calls[by_id[step_id]] = call
                    else:
                        by_id[step_id] = len(calls)
                        calls.append(call)
                else:
                    calls.append(call)
            elif step_type == "agent_response":
                state = str(su.get("state") or "").upper()
                if state == "DONE":
                    step_idx = (
                        su.get("step_index")
                        if su.get("step_index") is not None
                        else (su.get("step_id") or su.get("id"))
                    )
                    if step_idx is not None:
                        agent_response_ids.add(step_idx)
                    else:
                        agent_response_unindexed += 1
                txt = (
                    su.get("text")
                    or su.get("content")
                    or _nested_response(su.get("agent_response"))
                )
                if isinstance(txt, str) and txt.strip():
                    fallback_answer = txt
            elif step_type in {"planner_response", "assistant", "text", "response"}:
                txt = (
                    su.get("text")
                    or su.get("content")
                    or _nested_response(su.get("planner_response"))
                )
                if isinstance(txt, str) and txt.strip():
                    fallback_answer = txt

        elif kind == "result":
            res = ev.get("result") or {}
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

    if not answer and fallback_answer:
        answer = fallback_answer

    return {
        "calls": calls,
        "answer": answer,
        "conversation_id": conversation_id,
        "status": status,
        "duration_seconds": duration_seconds,
        "num_turns": num_turns,
        "model_calls": len(agent_response_ids) + agent_response_unindexed,
        "usage": usage,
        "hook_overwrites": sum(1 for c in calls if c.get("hook_overwrite")),
        "hook_denials": sum(1 for c in calls if c.get("hook_denial")),
        "bad_lines": bad_lines,
    }


def copy_repo_snapshot(repo_dir, ws_dir):
    """Copy a clean repo snapshot into ``ws_dir`` excluding git metadata, build output, evals, and agent configs."""
    repo_root = Path(repo_dir).resolve()
    ws_path = Path(ws_dir)

    def _ignore(src, names):
        src_path = Path(src).resolve()
        drop = {".git", "target", "__pycache__", ".DS_Store"}
        if src_path == repo_root:
            drop.update({".agents", ".gemini", "AGENTS.md", "GEMINI.md", "evals"})
        return [n for n in names if n in drop]

    shutil.copytree(repo_root, ws_path, dirs_exist_ok=True, ignore=_ignore)


def _chmod_scripts(plugin_dst):
    scripts_dir = plugin_dst / "scripts"
    if scripts_dir.is_dir():
        for p in scripts_dir.rglob("*"):
            if p.is_file():
                p.chmod(p.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    for p in plugin_dst.rglob("*.sh"):
        if p.is_file():
            p.chmod(p.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def stage_workspace_plugin(ws_dir, repo_dir, condition, overlay_dir=None):
    """Stage ``<ws>/.agents/plugins/speedread-netbrah/`` for the given condition."""
    if condition not in VALID_CONDITIONS:
        raise ValueError(f"unsupported condition {condition!r}; expected one of {VALID_CONDITIONS}")

    plugin_dst = Path(ws_dir) / ".agents" / "plugins" / PLUGIN_NAME
    if plugin_dst.exists():
        shutil.rmtree(plugin_dst)

    if condition == "baseline":
        meta_dir = plugin_dst / ".antigravity-plugin"
        meta_dir.mkdir(parents=True, exist_ok=True)
        (meta_dir / "plugin.json").write_text(
            json.dumps(
                {
                    "$schema": "https://antigravity.google/schemas/v1/plugin.json",
                    "name": PLUGIN_NAME,
                    "version": "0.2.1-netbrah.99",
                    "description": "baseline shadow",
                },
                indent=2,
            )
            + "\n"
        )
        return plugin_dst

    src_plugin = Path(repo_dir) / "plugins" / PLUGIN_NAME
    if not src_plugin.is_dir():
        src_plugin = HERE.parent / "plugins" / PLUGIN_NAME
    if not src_plugin.is_dir():
        raise FileNotFoundError(f"plugin source directory not found: {src_plugin}")
    shutil.copytree(src_plugin, plugin_dst, symlinks=False)

    if condition == "available":
        for rel in ("rules", "scripts"):
            p = plugin_dst / rel
            if p.is_dir():
                shutil.rmtree(p)
        hooks_file = plugin_dst / "hooks.json"
        if hooks_file.exists():
            hooks_file.unlink()
        mcp_file = plugin_dst / "mcp_config.json"
        if mcp_file.is_file():
            cfg = json.loads(mcp_file.read_text())
            for srv in (cfg.get("mcpServers") or {}).values():
                if isinstance(srv, dict):
                    srv.pop("tools", None)
            mcp_file.write_text(json.dumps(cfg, indent=2) + "\n")

    if condition == "plugin" and overlay_dir is not None:
        overlay_path = Path(overlay_dir)
        if not overlay_path.is_dir():
            raise FileNotFoundError(f"overlay directory not found: {overlay_path}")
        shutil.copytree(overlay_path, plugin_dst, dirs_exist_ok=True)

    _chmod_scripts(plugin_dst)
    return plugin_dst


def prepare_workspace(repo_dir, condition, overlay_dir=None, root_dir=None):
    """Create a throwaway workspace containing a repo snapshot and staged plugin."""
    ws_dir = Path(tempfile.mkdtemp(prefix=f"agy-ws-{condition}-", dir=root_dir))
    try:
        copy_repo_snapshot(repo_dir, ws_dir)
        stage_workspace_plugin(ws_dir, repo_dir, condition, overlay_dir=overlay_dir)
    except BaseException:
        shutil.rmtree(ws_dir, ignore_errors=True)
        raise
    return ws_dir


def agy_argv(prompt, model):
    return [
        "agy",
        "-p",
        prompt,
        "--output-format",
        "stream-json",
        "--model",
        model,
        "--dangerously-skip-permissions",
        "--disable-slash-commands",
    ]


def grade(task, answer):
    hits = [bool(re.search(pat, answer or "", re.I)) for pat in task["graders"]]
    return (sum(hits) / len(hits) if hits else 1.0), all(hits), hits


def run_trial(task, condition, trial, args, out_dir, repo_dir, agy_bin="agy"):
    ws_dir = prepare_workspace(repo_dir, condition, overlay_dir=args.overlay_dir)
    cmd = [agy_bin] + agy_argv(task["prompt"], args.model)[1:]
    t0 = time.time()
    try:
        try:
            proc = subprocess.run(
                cmd,
                cwd=ws_dir,
                capture_output=True,
                text=True,
                timeout=args.timeout,
            )
            out, err, code = proc.stdout, proc.stderr, proc.returncode
        except subprocess.TimeoutExpired as ex:
            out = ex.stdout or ""
            err = ex.stderr or "timeout"
            if isinstance(out, bytes):
                out = out.decode("utf-8", errors="replace")
            if isinstance(err, bytes):
                err = err.decode("utf-8", errors="replace")
            code = -1
    finally:
        if not args.keep_workspaces:
            shutil.rmtree(ws_dir, ignore_errors=True)

    wall = time.time() - t0
    ws_resolved = str(ws_dir.resolve())
    scrubbed = (
        out.replace(ws_resolved, "<ws>")
        .replace(str(ws_dir), "<ws>")
        .replace(str(Path.home()), "~")
    )
    tpath = out_dir / "transcripts" / f"{task['id']}__{condition}__{trial}.jsonl"
    tpath.write_text(scrubbed)

    parsed = parse_agy_stream(out)
    score, passed, hits = grade(task, parsed["answer"])
    adopted = adoption.summarize_calls(parsed["calls"])
    usage = parsed["usage"]

    return {
        "task": task["id"],
        "category": task.get("category", ""),
        "condition": condition,
        "trial": trial,
        "model": args.model,
        "exit_code": code,
        "wall_s": round(wall, 2),
        "workspace": str(ws_dir) if args.keep_workspaces else None,
        "conversation_id": parsed["conversation_id"],
        "status": parsed["status"] or ("TIMEOUT" if code == -1 else ("ERROR" if code else "UNKNOWN")),
        "answer": parsed["answer"].strip(),
        "score": score,
        "pass": passed,
        "grader_hits": hits,
        **adopted,
        "hook_overwrites": parsed["hook_overwrites"],
        "hook_denials": parsed["hook_denials"],
        "model_calls": parsed["model_calls"],
        "num_turns": parsed["num_turns"],
        "duration_seconds": parsed["duration_seconds"],
        "input_tokens": usage.get("input_tokens"),
        "output_tokens": usage.get("output_tokens"),
        "thinking_tokens": usage.get("thinking_tokens"),
        "cache_read_tokens": usage.get("cache_read_tokens"),
        "total_tokens": usage.get("total_tokens"),
        "bad_lines": parsed["bad_lines"],
        "stderr_tail": (err or "")[-300:] if code else "",
    }


def _mean(xs):
    vals = [x for x in xs if x is not None]
    return statistics.mean(vals) if vals else None


def _sum(xs):
    vals = [x for x in xs if x is not None]
    return sum(vals) if vals else 0


def summarize(recs, tasks):
    order = list(VALID_CONDITIONS)
    conds = sorted(
        {r["condition"] for r in recs},
        key=lambda c: order.index(c) if c in order else len(order),
    )
    out = {"conditions": {}, "tasks": {}}
    for c in conds:
        rs = [r for r in recs if r["condition"] == c]
        out["conditions"][c] = {
            "trials": len(rs),
            "pass_rate": _mean([1.0 if r["pass"] else 0.0 for r in rs]),
            "mean_score": _mean([r["score"] for r in rs]),
            "used_speedread": _mean([1.0 if r["used_speedread"] else 0.0 for r in rs]),
            "speedread_share": _mean([r.get("speedread_share") for r in rs]),
            "speedread_steps": _mean([r.get("speedread_steps") for r in rs]),
            "native_steps": _mean([r.get("native_steps") for r in rs]),
            "shell_steps": _mean([r.get("shell_steps") for r in rs]),
            "tool_calls": _mean([r.get("tool_calls") for r in rs]),
            "model_calls": _mean([r.get("model_calls") for r in rs]),
            "num_turns": _mean([r.get("num_turns") for r in rs]),
            "input_tokens": _mean([r.get("input_tokens") for r in rs]),
            "cache_read_tokens": _mean([r.get("cache_read_tokens") for r in rs]),
            "output_tokens": _mean([r.get("output_tokens") for r in rs]),
            "thinking_tokens": _mean([r.get("thinking_tokens") for r in rs]),
            "total_tokens": _mean([r.get("total_tokens") for r in rs]),
            "duration_seconds": _mean([r.get("duration_seconds") for r in rs]),
            "wall_s": _mean([r.get("wall_s") for r in rs]),
            "hook_overwrites": _sum([r.get("hook_overwrites") for r in rs]),
            "hook_denials": _sum([r.get("hook_denials") for r in rs]),
        }
    for t in tasks:
        row = {"category": t.get("category", "")}
        for c in conds:
            rs = [r for r in recs if r["condition"] == c and r["task"] == t["id"]]
            if not rs:
                continue
            row[c] = {
                "pass_rate": _mean([1.0 if r["pass"] else 0.0 for r in rs]),
                "mean_score": _mean([r["score"] for r in rs]),
                "used_speedread": _mean([1.0 if r["used_speedread"] else 0.0 for r in rs]),
                "speedread_share": _mean([r.get("speedread_share") for r in rs]),
                "native_steps": _mean([r.get("native_steps") for r in rs]),
                "shell_steps": _mean([r.get("shell_steps") for r in rs]),
                "tool_calls": _mean([r.get("tool_calls") for r in rs]),
                "model_calls": _mean([r.get("model_calls") for r in rs]),
                "num_turns": _mean([r.get("num_turns") for r in rs]),
                "input_tokens": _mean([r.get("input_tokens") for r in rs]),
                "cache_read_tokens": _mean([r.get("cache_read_tokens") for r in rs]),
                "output_tokens": _mean([r.get("output_tokens") for r in rs]),
                "duration_seconds": _mean([r.get("duration_seconds") for r in rs]),
                "hook_overwrites": _sum([r.get("hook_overwrites") for r in rs]),
                "hook_denials": _sum([r.get("hook_denials") for r in rs]),
            }
        out["tasks"][t["id"]] = row
    return out


def _fmt(val, fmt):
    if val is None:
        return "–"
    return fmt.format(val)


def markdown(summary, meta):
    C = summary["conditions"]
    conds = list(C.keys())
    lines = [
        f"# Antigravity (agy) scoped eval — {meta['model']}",
        "",
        f"{meta['tasks']} tasks × {meta['trials']} trials per condition, run {meta['date']}.",
        "",
    ]
    if conds:
        lines.append("| Metric | " + " | ".join(conds) + " |")
        lines.append("|---|" + "---:|" * len(conds))
        rows = [
            ("Pass rate", "pass_rate", "{:.0%}"),
            ("Used speedread", "used_speedread", "{:.0%}"),
            ("Speedread share", "speedread_share", "{:.0%}"),
            ("Native steps", "native_steps", "{:.2f}"),
            ("Shell steps", "shell_steps", "{:.2f}"),
            ("Tool calls", "tool_calls", "{:.2f}"),
            ("Model calls", "model_calls", "{:.2f}"),
            ("Input tokens", "input_tokens", "{:,.0f}"),
            ("Cache read tokens", "cache_read_tokens", "{:,.0f}"),
            ("Output tokens", "output_tokens", "{:,.0f}"),
            ("Duration (s)", "duration_seconds", "{:.2f}"),
            ("Hook overwrites (total)", "hook_overwrites", "{:d}"),
            ("Hook denials (total)", "hook_denials", "{:d}"),
        ]
        for label, key, fmt in rows:
            vals = [_fmt(C[c].get(key), fmt) for c in conds]
            lines.append(f"| {label} | " + " | ".join(vals) + " |")
        lines.append("")

    if summary["tasks"] and conds:
        lines.append("## Per task")
        lines.append("")
        hdr = "| Task | Category | " + " | ".join(
            f"{c} pass | {c} SR | {c} tools | {c} s" for c in conds
        ) + " |"
        lines.append(hdr)
        lines.append("|---|---|" + "---:|" * (4 * len(conds)))
        for tid, row in summary["tasks"].items():
            cells = []
            for c in conds:
                d = row.get(c, {})
                cells.extend([
                    _fmt(d.get("pass_rate"), "{:.0%}"),
                    _fmt(d.get("used_speedread"), "{:.0%}"),
                    _fmt(d.get("tool_calls"), "{:.1f}"),
                    _fmt(d.get("duration_seconds"), "{:.1f}"),
                ])
            lines.append(f"| {tid} | {row.get('category', '')} | " + " | ".join(cells) + " |")
        lines.append("")

    return "\n".join(lines)


def build_arg_parser():
    ap = argparse.ArgumentParser(description="Run scoped agy -p evaluations.")
    ap.add_argument("--tasks", default=str(HERE / "agy_scoped_tasks.json"))
    ap.add_argument("--repo", default=str(HERE.parent))
    ap.add_argument("--conditions", default="baseline,plugin")
    ap.add_argument("--overlay-dir", default=None)
    ap.add_argument("--trials", type=int, default=1)
    ap.add_argument("--model", default="gemini-4-carbon-low")
    ap.add_argument("--out", default=None)
    ap.add_argument("--max-tasks", type=int, default=None)
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--keep-workspaces", action="store_true")
    return ap


def main(argv=None):
    args = build_arg_parser().parse_args(argv)
    repo_dir = Path(args.repo).resolve()
    if not repo_dir.is_dir():
        raise SystemExit(f"repo directory not found: {repo_dir}")
    if args.overlay_dir and not Path(args.overlay_dir).is_dir():
        raise SystemExit(f"overlay directory not found: {args.overlay_dir}")
    suite = json.loads(Path(args.tasks).read_text())
    tasks = list(suite["tasks"])
    if args.max_tasks is not None:
        tasks = tasks[: args.max_tasks]

    for t in tasks:
        bad = adoption.prompt_violations(t["prompt"])
        if bad:
            raise SystemExit(f"{t['id']} is an unprompted task but its prompt mentions {bad}")

    conds = [c.strip() for c in args.conditions.split(",") if c.strip()]
    for c in conds:
        if c not in VALID_CONDITIONS:
            raise SystemExit(f"invalid condition {c!r}; valid: {', '.join(VALID_CONDITIONS)}")

    if args.out:
        out_dir = Path(args.out)
        out_dir.mkdir(parents=True, exist_ok=True)
    else:
        out_dir = Path(tempfile.mkdtemp(prefix="agy-eval-"))
    (out_dir / "transcripts").mkdir(parents=True, exist_ok=True)

    jobs = [(t, c, i) for t in tasks for c in conds for i in range(args.trials)]
    print(f"{len(jobs)} trials, model {args.model} -> {out_dir}", flush=True)

    recs = []
    with open(out_dir / "trials.jsonl", "w") as fh:
        for n, (task, cond, trial) in enumerate(jobs, 1):
            r = run_trial(task, cond, trial, args, out_dir, repo_dir)
            recs.append(r)
            fh.write(json.dumps(r) + "\n")
            fh.flush()
            print(
                f"[{n:>3}/{len(jobs)}] {r['task']:<24} {r['condition']:<9} pass={int(r['pass'])} "
                f"sr={int(r['used_speedread'])} tools={r['tool_calls']} "
                f"calls={r['model_calls']} in={r['input_tokens'] or 0:,} "
                f"t={r['duration_seconds'] or r['wall_s']:.1f}s",
                flush=True,
            )

    summary = summarize(recs, tasks)
    meta = {
        "model": args.model,
        "conditions": conds,
        "overlay_dir": str(args.overlay_dir) if args.overlay_dir else None,
        "tasks": len(tasks),
        "trials": args.trials,
        "date": time.strftime("%Y-%m-%d"),
    }
    (out_dir / "summary.json").write_text(json.dumps({"meta": meta, **summary}, indent=2) + "\n")
    md = markdown(summary, meta)
    (out_dir / "summary.md").write_text(md)
    print(md, flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
