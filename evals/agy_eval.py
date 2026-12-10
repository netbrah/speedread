#!/usr/bin/env python3
"""Scoped Antigravity (``agy -p``) benchmark harness for speedread plugins.

Drives ``agy -p --output-format stream-json`` against throwaway workspace
snapshots of the target repository. Every condition writes an empty shadow
plugin at ``<ws>/.agents/plugins/speedread-netbrah/`` to suppress any global
install, and non-baseline conditions stage the tested plugin under
``<ws>/.agents/plugins/speedread-eval/`` so Antigravity always spawns the
workspace MCP server instead of reusing a global ``speedread-netbrah`` server:

  baseline   empty shadow plugin.json (version 0.2.1-netbrah.99), no MCP,
             no rules, no hooks, no skills
  available  copy of ``plugins/speedread-netbrah/`` staged as ``speedread-eval``
             and stripped to lazy MCP and skill only (no rules, no hooks, no
             eager ``tools`` map)
  plugin     copy of ``plugins/speedread-netbrah/`` staged as ``speedread-eval``
             with optional ``--overlay-dir`` and optional ``--plugin-bin``
  candidate  same as ``plugin`` with ``SPEEDREAD_BIN`` injected into
             ``mcp_config.json`` from ``--candidate-bin``
"""

import argparse
import concurrent.futures
import json
import os
import random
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
EVAL_PLUGIN_NAME = "speedread-eval"
VALID_CONDITIONS = ("baseline", "available", "plugin", "candidate")
_IN_FLIGHT_STATES = {"PENDING", "RUNNING", "IN_PROGRESS", "WAITING"}
_TRUNCATION_RE = re.compile(r"The tool's output was truncated", re.I)
BOOTSTRAP_METRICS = (
    ("total_input_tokens", "Total input tokens (uncached+cache)"),
    ("input_tokens", "Input tokens (uncached)"),
    ("model_calls", "Model calls"),
    ("tool_calls", "Tool calls"),
    ("duration_seconds", "Duration (s)"),
)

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
                truncations = len(_TRUNCATION_RE.findall(output_text)) if output_text else 0
                call = {
                    "tool": tool_name,
                    "args": params,
                    "state": state,
                    "output": output_text,
                    "hook_overwrite": _is_hook_overwrite(tool_name, params, output_text, su, info),
                    "hook_denial": _is_hook_denial(state, output_text, su, info),
                    "truncations": truncations,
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
        "truncations": sum(c.get("truncations", 0) for c in calls),
        "bad_lines": bad_lines,
    }


def copy_repo_snapshot(repo_dir, ws_dir):
    repo_root = Path(repo_dir).resolve()
    ws_path = Path(ws_dir)

    def _ignore(src, names):
        src_path = Path(src).resolve()
        drop = {".git", "target", "__pycache__", ".DS_Store"}
        if src_path == repo_root:
            drop.update({
                ".agents",
                ".gemini",
                "AGENTS.md",
                "GEMINI.md",
                "evals",
                "CLAUDE.md",
                ".claude",
                ".codex",
                ".cursorrules",
                ".mcp.json",
            })
        return [n for n in names if n in drop]

    shutil.copytree(repo_root, ws_path, dirs_exist_ok=True, ignore=_ignore, symlinks=True)


def _chmod_scripts(plugin_dst):
    scripts_dir = plugin_dst / "scripts"
    if scripts_dir.is_dir():
        for p in scripts_dir.rglob("*"):
            if p.is_file():
                p.chmod(p.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    for p in plugin_dst.rglob("*.sh"):
        if p.is_file():
            p.chmod(p.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _validate_executable(bin_path, label):
    if not bin_path:
        raise ValueError(f"{label} path is required")
    p = Path(bin_path).resolve()
    if not p.is_file():
        raise FileNotFoundError(f"{label} not found: {p}")
    if not os.access(p, os.X_OK):
        raise ValueError(f"{label} is not executable: {p}")
    return p


def _inject_speedread_bin(plugin_dst, bin_path):
    mcp_file = plugin_dst / "mcp_config.json"
    if not mcp_file.is_file():
        raise FileNotFoundError(f"mcp_config.json not found in staged plugin: {mcp_file}")
    cfg = json.loads(mcp_file.read_text())
    servers = cfg.setdefault("mcpServers", {})
    srv = servers.get("speedread")
    if not isinstance(srv, dict):
        raise ValueError(f"mcp_config.json missing 'speedread' server entry: {mcp_file}")
    env = dict(srv.get("env") or {})
    env["SPEEDREAD_BIN"] = str(bin_path)
    srv["env"] = env
    mcp_file.write_text(json.dumps(cfg, indent=2) + "\n")


def resolve_task_repo(task, default_repo, bench_dir=None):
    repo_name = (task.get("repo") or "").strip()
    base_repo = Path(default_repo).resolve()
    if not repo_name or repo_name == "speedread":
        return base_repo
    if bench_dir is not None:
        candidate = (Path(bench_dir) / repo_name).resolve()
        if not candidate.is_dir():
            raise FileNotFoundError(f"benchmark repo {repo_name!r} not found at {candidate}")
        return candidate
    if base_repo.name == repo_name and base_repo.is_dir():
        return base_repo
    raise FileNotFoundError(
        f"task {task.get('id', '?')!r} requires repo {repo_name!r}; pass --bench <dir>"
    )


def _render_log_fixture(spec):
    total_lines = int(spec["total_lines"])
    raw_entries = spec.get("entries") or {}
    entries = {int(k): str(v) for k, v in raw_entries.items()}
    service = spec.get("service", "gateway")
    shards = spec.get("shards") or ["us-east-1", "us-west-2", "eu-west-2", "ap-south-1"]
    paths = spec.get("paths") or ["/v1/health", "/v1/tokens", "/v1/sessions", "/v1/metrics"]
    base_h = int(spec.get("start_hour", 3))
    lines = []
    for i in range(1, total_lines + 1):
        if i in entries:
            lines.append(entries[i])
            continue
        sec = i % 60
        minute = (i // 60) % 60
        hour = (base_h + i // 3600) % 24
        level = "INFO" if i % 5 else "DEBUG"
        shard = shards[i % len(shards)]
        path = paths[i % len(paths)]
        latency = 4 + (i * 17) % 85
        lines.append(
            f"2026-11-18T{hour:02d}:{minute:02d}:{sec:02d}Z {level} service={service} "
            f"shard={shard} req=req-{i:06d} status=200 path={path} latency_ms={latency}"
        )
    return "\n".join(lines) + "\n"


def _render_json_array_fixture(spec):
    count = int(spec["count"])
    raw_overrides = spec.get("overrides") or {}
    overrides = {int(k): v for k, v in raw_overrides.items()}
    array_key = spec.get("array_key", "events")
    id_prefix = spec.get("id_prefix", "evt")
    regions = spec.get("regions") or ["us-east-1", "us-west-2", "eu-west-1", "ap-south-1"]
    meta = dict(spec.get("meta") or {})

    items = []
    for i in range(count):
        if i in overrides:
            items.append(overrides[i])
        else:
            items.append({
                "id": f"{id_prefix}-{i:04d}",
                "severity": "info",
                "region": regions[i % len(regions)],
                "reason": "routine_settlement",
                "amount_cents": 1000 + (i * 37) % 9000,
                "status": "ok",
            })

    lines = ["{"]
    for k, v in meta.items():
        lines.append(f"  {json.dumps(k)}: {json.dumps(v)},")
    lines.append(f"  {json.dumps(array_key)}: [")
    for idx, item in enumerate(items):
        comma = "," if idx < len(items) - 1 else ""
        lines.append(f"    {json.dumps(item, separators=(', ', ': '))}{comma}")
    lines.append("  ]")
    lines.append("}")
    return "\n".join(lines) + "\n"


def stage_task_fixtures(ws_dir, fixtures, repo_root=None):
    if not fixtures:
        return []
    ws_root = Path(ws_dir).resolve()
    src_root = Path(repo_root).resolve() if repo_root else HERE.parent
    items = []
    if isinstance(fixtures, dict):
        items = list(fixtures.items())
    elif isinstance(fixtures, list):
        for entry in fixtures:
            items.append((entry["path"], entry))
    else:
        raise ValueError(f"unsupported fixtures specification: {type(fixtures).__name__}")

    staged = []
    for rel_path, spec in items:
        rel = Path(rel_path)
        if rel.is_absolute():
            raise ValueError(f"fixture path must be relative: {rel_path!r}")
        dst = (ws_root / rel).resolve()
        try:
            dst.relative_to(ws_root)
        except ValueError as exc:
            raise ValueError(f"fixture path escapes workspace: {rel_path!r}") from exc
        dst.parent.mkdir(parents=True, exist_ok=True)

        if isinstance(spec, str):
            dst.write_text(spec, encoding="utf-8")
        elif isinstance(spec, dict):
            if "from" in spec:
                src_file = (src_root / spec["from"]).resolve()
                if not src_file.is_file():
                    raise FileNotFoundError(f"fixture source file not found: {src_file}")
                shutil.copy2(src_file, dst)
            elif "content" in spec or "text" in spec:
                text = spec["content"] if "content" in spec else spec["text"]
                dst.write_text(text, encoding="utf-8")
            elif spec.get("kind") == "log":
                dst.write_text(_render_log_fixture(spec), encoding="utf-8")
            elif spec.get("kind") == "json_array":
                dst.write_text(_render_json_array_fixture(spec), encoding="utf-8")
            else:
                raise ValueError(f"unsupported fixture spec for {rel_path!r}: {sorted(spec.keys())}")
        else:
            raise ValueError(f"unsupported fixture value for {rel_path!r}: {type(spec).__name__}")
        staged.append(dst)
    return staged


def _write_plugin_shadow(shadow_dst):
    if shadow_dst.exists():
        shutil.rmtree(shadow_dst)
    meta_dir = shadow_dst / ".antigravity-plugin"
    meta_dir.mkdir(parents=True, exist_ok=True)
    (meta_dir / "plugin.json").write_text(
        json.dumps(
            {
                "$schema": "https://antigravity.google/schemas/v1/plugin.json",
                "name": PLUGIN_NAME,
                "version": "0.2.1-netbrah.99",
                "description": "global plugin shadow",
            },
            indent=2,
        )
        + "\n"
    )
    return shadow_dst


def _rebrand_eval_plugin(plugin_dst):
    for rel in (Path(".antigravity-plugin") / "plugin.json", Path("plugin.json")):
        manifest = plugin_dst / rel
        if manifest.is_file():
            meta = json.loads(manifest.read_text())
            meta["name"] = EVAL_PLUGIN_NAME
            manifest.write_text(json.dumps(meta, indent=2) + "\n")

    old_prefix = f"mcp_{PLUGIN_NAME}_speedread_"
    new_prefix = f"mcp_{EVAL_PLUGIN_NAME}_speedread_"
    targets = []
    rules_dir = plugin_dst / "rules"
    if rules_dir.is_dir():
        targets.extend(p for p in rules_dir.rglob("*.md") if p.is_file())
    hook_script = plugin_dst / "scripts" / "agy_pre_tool_use.py"
    if hook_script.is_file():
        targets.append(hook_script)
    for path in targets:
        text = path.read_text(encoding="utf-8")
        if old_prefix in text:
            path.write_text(text.replace(old_prefix, new_prefix), encoding="utf-8")


def stage_workspace_plugin(
    ws_dir,
    repo_dir,
    condition,
    overlay_dir=None,
    candidate_bin=None,
    plugin_bin=None,
    plugin_source_dir=None,
):
    if condition not in VALID_CONDITIONS:
        raise ValueError(f"unsupported condition {condition!r}; expected one of {VALID_CONDITIONS}")

    plugins_root = Path(ws_dir) / ".agents" / "plugins"
    shadow_dst = _write_plugin_shadow(plugins_root / PLUGIN_NAME)
    eval_dst = plugins_root / EVAL_PLUGIN_NAME
    if eval_dst.exists():
        shutil.rmtree(eval_dst)

    if condition == "baseline":
        return shadow_dst

    src_plugin = None
    candidates = []
    if plugin_source_dir is not None:
        candidates.append(Path(plugin_source_dir))
    candidates.append(Path(repo_dir) / "plugins" / PLUGIN_NAME)
    candidates.append(HERE.parent / "plugins" / PLUGIN_NAME)
    for cand in candidates:
        if cand.is_dir():
            src_plugin = cand
            break
    if src_plugin is None:
        raise FileNotFoundError(f"plugin source directory not found: {candidates[0]}")
    shutil.copytree(src_plugin, eval_dst, symlinks=False)

    if condition == "available":
        for rel in ("rules", "scripts"):
            p = eval_dst / rel
            if p.is_dir():
                shutil.rmtree(p)
        hooks_file = eval_dst / "hooks.json"
        if hooks_file.exists():
            hooks_file.unlink()
        mcp_file = eval_dst / "mcp_config.json"
        if mcp_file.is_file():
            cfg = json.loads(mcp_file.read_text())
            for srv in (cfg.get("mcpServers") or {}).values():
                if isinstance(srv, dict):
                    srv.pop("tools", None)
            mcp_file.write_text(json.dumps(cfg, indent=2) + "\n")

    if condition in {"plugin", "candidate"} and overlay_dir is not None:
        overlay_path = Path(overlay_dir)
        if not overlay_path.is_dir():
            raise FileNotFoundError(f"overlay directory not found: {overlay_path}")
        shutil.copytree(overlay_path, eval_dst, dirs_exist_ok=True)

    _rebrand_eval_plugin(eval_dst)

    if condition == "candidate":
        resolved_bin = _validate_executable(candidate_bin, "--candidate-bin")
        _inject_speedread_bin(eval_dst, resolved_bin)
    elif condition == "plugin" and plugin_bin is not None:
        resolved_bin = _validate_executable(plugin_bin, "--plugin-bin")
        _inject_speedread_bin(eval_dst, resolved_bin)

    _chmod_scripts(eval_dst)
    return eval_dst


def prepare_workspace(
    repo_dir,
    condition,
    overlay_dir=None,
    root_dir=None,
    candidate_bin=None,
    plugin_bin=None,
    fixtures=None,
    plugin_source_dir=None,
    fixture_root=None,
):
    ws_dir = Path(tempfile.mkdtemp(prefix=f"agy-ws-{condition}-", dir=root_dir))
    try:
        copy_repo_snapshot(repo_dir, ws_dir)
        if fixtures:
            stage_task_fixtures(ws_dir, fixtures, repo_root=fixture_root)
        stage_workspace_plugin(
            ws_dir,
            repo_dir,
            condition,
            overlay_dir=overlay_dir,
            candidate_bin=candidate_bin,
            plugin_bin=plugin_bin,
            plugin_source_dir=plugin_source_dir,
        )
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
    task_repo = resolve_task_repo(task, repo_dir, bench_dir=getattr(args, "bench", None))
    candidate_plugin = Path(repo_dir) / "plugins" / PLUGIN_NAME
    plugin_source_dir = candidate_plugin if candidate_plugin.is_dir() else None
    ws_dir = prepare_workspace(
        task_repo,
        condition,
        overlay_dir=args.overlay_dir,
        candidate_bin=getattr(args, "candidate_bin", None),
        plugin_bin=getattr(args, "plugin_bin", None),
        fixtures=task.get("fixtures"),
        plugin_source_dir=plugin_source_dir,
        fixture_root=repo_dir,
    )
    cmd = [agy_bin] + agy_argv(task["prompt"], args.model)[1:]
    child_env = {k: v for k, v in os.environ.items() if k != "SPEEDREAD_BIN"}
    t0 = time.time()
    try:
        try:
            proc = subprocess.run(
                cmd,
                cwd=ws_dir,
                env=child_env,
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
    in_tok = usage.get("input_tokens")
    cache_tok = usage.get("cache_read_tokens")
    total_in_tok = (in_tok + (cache_tok or 0)) if in_tok is not None else None

    return {
        "task": task["id"],
        "phase": task.get("phase", ""),
        "repo": task.get("repo", ""),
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
        "truncations": parsed["truncations"],
        "model_calls": parsed["model_calls"],
        "num_turns": parsed["num_turns"],
        "duration_seconds": parsed["duration_seconds"],
        "input_tokens": in_tok,
        "total_input_tokens": total_in_tok,
        "output_tokens": usage.get("output_tokens"),
        "thinking_tokens": usage.get("thinking_tokens"),
        "cache_read_tokens": cache_tok,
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


def _median(xs):
    s = sorted(xs)
    m = len(s)
    mid = m // 2
    return s[mid] if m % 2 else 0.5 * (s[mid - 1] + s[mid])


def _percentile(sorted_xs, p):
    n = len(sorted_xs)
    if n == 1:
        return sorted_xs[0]
    pos = (p / 100.0) * (n - 1)
    lo = int(pos)
    hi = min(lo + 1, n - 1)
    frac = pos - lo
    return sorted_xs[lo] * (1.0 - frac) + sorted_xs[hi] * frac


def _select_baseline_condition(conds, requested=None):
    if requested and requested in conds:
        return requested
    if "baseline" in conds:
        return "baseline"
    if "plugin" in conds:
        return "plugin"
    return conds[0] if conds else None


def bootstrap_compare(recs, tasks, conds, baseline_condition=None, n=4000, seed=0):
    if len(conds) < 2:
        return None
    base = _select_baseline_condition(conds, baseline_condition)
    if not base:
        return None
    others = [c for c in conds if c != base]
    if not others:
        return None

    task_ids = [t["id"] for t in tasks] if tasks else sorted({r["task"] for r in recs})
    comparisons = {}

    for c in others:
        c_metrics = {}
        c_recs = sorted(
            (r for r in recs if r["condition"] == c),
            key=lambda r: (r["task"], r.get("trial", 0)),
        )
        b_recs = sorted(
            (r for r in recs if r["condition"] == base),
            key=lambda r: (r["task"], r.get("trial", 0)),
        )
        for key, label in BOOTSTRAP_METRICS:
            a = [float(v) for r in c_recs if (v := _metric_value(r, key)) is not None]
            b = [float(v) for r in b_recs if (v := _metric_value(r, key)) is not None]
            if not a or not b:
                continue

            rng = random.Random(f"{seed}:{c}:{key}")

            med_a, med_b = _median(a), _median(b)
            mean_a, mean_b = sum(a) / len(a), sum(b) / len(b)
            ratio_med = (med_a / med_b) if med_b else None
            ratio_mean = (mean_a / mean_b) if mean_b else None

            na, nb = len(a), len(b)
            med_draws = []
            mean_draws = []
            for _ in range(n):
                ra = rng.choices(a, k=na)
                rb = rng.choices(b, k=nb)
                mb = _median(rb)
                if mb:
                    med_draws.append(_median(ra) / mb)
                ab = sum(rb) / nb
                if ab:
                    mean_draws.append((sum(ra) / na) / ab)

            med_ci = None
            if med_draws:
                med_draws.sort()
                med_ci = [_percentile(med_draws, 2.5), _percentile(med_draws, 97.5)]
            mean_ci = None
            if mean_draws:
                mean_draws.sort()
                mean_ci = [_percentile(mean_draws, 2.5), _percentile(mean_draws, 97.5)]

            wins = 0
            paired = 0
            for tid in task_ids:
                va = [float(v) for r in recs if r["condition"] == c and r["task"] == tid and (v := _metric_value(r, key)) is not None]
                vb = [float(v) for r in recs if r["condition"] == base and r["task"] == tid and (v := _metric_value(r, key)) is not None]
                if va and vb:
                    paired += 1
                    if (sum(va) / len(va)) < (sum(vb) / len(vb)):
                        wins += 1

            c_metrics[key] = {
                "label": label,
                "ratio_medians": ratio_med,
                "ratio_medians_ci": med_ci,
                "ratio_means": ratio_mean,
                "ratio_means_ci": mean_ci,
                "lower_on_tasks": wins,
                "paired_tasks": paired,
            }
        if c_metrics:
            comparisons[c] = c_metrics

    if not comparisons:
        return None
    return {"baseline": base, "resamples": n, "comparisons": comparisons}


def _rec_total_input(r):
    val = r.get("total_input_tokens")
    if val is not None:
        return val
    in_tok = r.get("input_tokens")
    if in_tok is None:
        return None
    return in_tok + (r.get("cache_read_tokens") or 0)


def _metric_value(r, key):
    if key == "total_input_tokens":
        return _rec_total_input(r)
    return r.get(key)


def _aggregate_group(rs):
    return {
        "trials": len(rs),
        "pass_rate": _mean([1.0 if r["pass"] else 0.0 for r in rs]),
        "mean_score": _mean([r["score"] for r in rs]),
        "used_speedread": _mean([1.0 if r["used_speedread"] else 0.0 for r in rs]),
        "speedread_share": _mean([r.get("speedread_share") for r in rs]),
        "tool_calls": _mean([r.get("tool_calls") for r in rs]),
        "model_calls": _mean([r.get("model_calls") for r in rs]),
        "input_tokens": _mean([r.get("input_tokens") for r in rs]),
        "total_input_tokens": _mean([_rec_total_input(r) for r in rs]),
        "duration_seconds": _mean([r.get("duration_seconds") for r in rs]),
        "truncations": _sum([r.get("truncations") for r in rs]),
    }


def _summarize_groups(recs, tasks, conds, field):
    ordered_keys = []
    seen = set()
    by_key = {}
    for t in tasks:
        val = (t.get(field) or "").strip()
        if not val:
            continue
        if val not in seen:
            seen.add(val)
            ordered_keys.append(val)
            by_key[val] = []
        by_key[val].append(t["id"])

    groups = {}
    for key in ordered_keys:
        tids = set(by_key[key])
        row = {"tasks": len(tids)}
        for c in conds:
            rs = [r for r in recs if r["condition"] == c and r["task"] in tids]
            if rs:
                row[c] = _aggregate_group(rs)
        groups[key] = row
    return groups


def summarize(recs, tasks, baseline_condition=None, bootstrap_n=4000, bootstrap_seed=0):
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
            "total_input_tokens": _mean([_rec_total_input(r) for r in rs]),
            "cache_read_tokens": _mean([r.get("cache_read_tokens") for r in rs]),
            "output_tokens": _mean([r.get("output_tokens") for r in rs]),
            "thinking_tokens": _mean([r.get("thinking_tokens") for r in rs]),
            "total_tokens": _mean([r.get("total_tokens") for r in rs]),
            "duration_seconds": _mean([r.get("duration_seconds") for r in rs]),
            "wall_s": _mean([r.get("wall_s") for r in rs]),
            "hook_overwrites": _sum([r.get("hook_overwrites") for r in rs]),
            "hook_denials": _sum([r.get("hook_denials") for r in rs]),
            "truncations": _sum([r.get("truncations") for r in rs]),
        }

    phases = _summarize_groups(recs, tasks, conds, "phase")
    if phases:
        out["phases"] = phases

    categories = _summarize_groups(recs, tasks, conds, "category")
    if categories:
        out["categories"] = categories

    for t in tasks:
        row = {"category": t.get("category", "")}
        if t.get("phase"):
            row["phase"] = t["phase"]
        if t.get("repo"):
            row["repo"] = t["repo"]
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
                "total_input_tokens": _mean([_rec_total_input(r) for r in rs]),
                "cache_read_tokens": _mean([r.get("cache_read_tokens") for r in rs]),
                "output_tokens": _mean([r.get("output_tokens") for r in rs]),
                "duration_seconds": _mean([r.get("duration_seconds") for r in rs]),
                "hook_overwrites": _sum([r.get("hook_overwrites") for r in rs]),
                "hook_denials": _sum([r.get("hook_denials") for r in rs]),
                "truncations": _sum([r.get("truncations") for r in rs]),
            }
        out["tasks"][t["id"]] = row

    boot = bootstrap_compare(
        recs,
        tasks,
        conds,
        baseline_condition=baseline_condition,
        n=bootstrap_n,
        seed=bootstrap_seed,
    )
    if boot is not None:
        out["bootstrap"] = boot
    return out


def _fmt(val, fmt):
    if val is None:
        return "–"
    return fmt.format(val)


def _fmt_ratio_ci(ratio, ci):
    if ratio is None:
        return "–"
    if ci is None:
        return f"{ratio:.2f}"
    return f"{ratio:.2f} [{ci[0]:.2f}–{ci[1]:.2f}]"


def _render_group_table(title, label_col, groups, conds):
    lines = [f"## {title}", ""]
    hdr = f"| {label_col} | Tasks | " + " | ".join(
        f"{c} pass | {c} SR | {c} in | {c} tools | {c} s | {c} trunc" for c in conds
    ) + " |"
    lines.append(hdr)
    lines.append("|---|---:|" + "---:|" * (6 * len(conds)))
    for name, row in groups.items():
        cells = []
        for c in conds:
            d = row.get(c, {})
            cells.extend([
                _fmt(d.get("pass_rate"), "{:.0%}"),
                _fmt(d.get("used_speedread"), "{:.0%}"),
                _fmt(d.get("input_tokens"), "{:,.0f}"),
                _fmt(d.get("tool_calls"), "{:.1f}"),
                _fmt(d.get("duration_seconds"), "{:.1f}"),
                _fmt(d.get("truncations"), "{:d}"),
            ])
        lines.append(f"| {name} | {row.get('tasks', 0)} | " + " | ".join(cells) + " |")
    lines.append("")
    return lines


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
            ("Total input tokens (uncached+cache)", "total_input_tokens", "{:,.0f}"),
            ("Input tokens (uncached)", "input_tokens", "{:,.0f}"),
            ("Cache read tokens", "cache_read_tokens", "{:,.0f}"),
            ("Output tokens", "output_tokens", "{:,.0f}"),
            ("Duration (s)", "duration_seconds", "{:.2f}"),
            ("Hook overwrites (total)", "hook_overwrites", "{:d}"),
            ("Hook denials (total)", "hook_denials", "{:d}"),
            ("Truncations (total)", "truncations", "{:d}"),
        ]
        for label, key, fmt in rows:
            vals = [_fmt(C[c].get(key), fmt) for c in conds]
            lines.append(f"| {label} | " + " | ".join(vals) + " |")
        lines.append("")

    boot = summary.get("bootstrap")
    if boot and boot.get("comparisons"):
        base = boot["baseline"]
        lines.append(f"## Bootstrap 95% CI vs `{base}`")
        lines.append("")
        lines.append(
            f"| Condition vs {base} | Metric | Ratio of medians [95% CI] | Ratio of means [95% CI] | Lower on tasks |"
        )
        lines.append("|---|---|---:|---:|---:|")
        for c, metrics in boot["comparisons"].items():
            for key, _label in BOOTSTRAP_METRICS:
                m = metrics.get(key)
                if not m:
                    continue
                lines.append(
                    f"| {c} | {m['label']} | {_fmt_ratio_ci(m['ratio_medians'], m['ratio_medians_ci'])} | "
                    f"{_fmt_ratio_ci(m['ratio_means'], m['ratio_means_ci'])} | "
                    f"{m['lower_on_tasks']}/{m['paired_tasks']} |"
                )
        lines.append("")

    if summary.get("phases") and conds:
        lines.extend(_render_group_table("Per phase", "Phase", summary["phases"], conds))

    if summary.get("categories") and conds:
        lines.extend(_render_group_table("Per category", "Category", summary["categories"], conds))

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
    ap.add_argument("--bench", default=None)
    ap.add_argument("--conditions", default="baseline,plugin")
    ap.add_argument("--baseline-condition", default=None)
    ap.add_argument("--overlay-dir", default=None)
    ap.add_argument("--candidate-bin", default=None)
    ap.add_argument("--plugin-bin", default=None)
    ap.add_argument("--trials", type=int, default=1)
    ap.add_argument("--jobs", type=int, default=1)
    ap.add_argument("--model", default="gemini-4-carbon-low")
    ap.add_argument("--out", default=None)
    ap.add_argument("--max-tasks", type=int, default=None)
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--keep-workspaces", action="store_true")
    return ap


def run_suite(tasks, conds, args, out_dir, repo_dir, agy_bin="agy"):
    jobs = [(idx, t, c, i) for idx, (t, c, i) in enumerate(
        (t, c, i) for t in tasks for c in conds for i in range(args.trials)
    )]
    total = len(jobs)
    max_workers = max(1, int(getattr(args, "jobs", 1)))
    print(f"{total} trials (jobs={max_workers}), model {args.model} -> {out_dir}", flush=True)

    completed = 0
    recs_by_idx = {}

    with open(out_dir / "trials.jsonl", "w") as fh:
        def _record(idx, r):
            nonlocal completed
            completed += 1
            n = completed
            recs_by_idx[idx] = r
            fh.write(json.dumps(r) + "\n")
            fh.flush()
            print(
                f"[{n:>3}/{total}] {r['task']:<28} {r['condition']:<9} pass={int(r['pass'])} "
                f"sr={int(r['used_speedread'])} tools={r['tool_calls']} "
                f"calls={r['model_calls']} in={r['input_tokens'] or 0:,} "
                f"trunc={r['truncations']} "
                f"t={r['duration_seconds'] or r['wall_s']:.1f}s",
                flush=True,
            )

        if max_workers == 1:
            for idx, task, cond, trial in jobs:
                r = run_trial(task, cond, trial, args, out_dir, repo_dir, agy_bin=agy_bin)
                _record(idx, r)
        else:
            def _worker(job):
                idx, task, cond, trial = job
                return idx, run_trial(task, cond, trial, args, out_dir, repo_dir, agy_bin=agy_bin)

            with concurrent.futures.ThreadPoolExecutor(max_workers=max_workers) as pool:
                futures = [pool.submit(_worker, job) for job in jobs]
                for fut in concurrent.futures.as_completed(futures):
                    idx, r = fut.result()
                    _record(idx, r)

    return [recs_by_idx[i] for i in range(total)]


def main(argv=None):
    args = build_arg_parser().parse_args(argv)
    repo_dir = Path(args.repo).resolve()
    if not repo_dir.is_dir():
        raise SystemExit(f"repo directory not found: {repo_dir}")
    if args.bench and not Path(args.bench).is_dir():
        raise SystemExit(f"bench directory not found: {args.bench}")
    if args.overlay_dir and not Path(args.overlay_dir).is_dir():
        raise SystemExit(f"overlay directory not found: {args.overlay_dir}")
    if args.jobs < 1:
        raise SystemExit("--jobs must be >= 1")
    suite = json.loads(Path(args.tasks).read_text())
    tasks = list(suite["tasks"])
    if args.max_tasks is not None:
        tasks = tasks[: args.max_tasks]

    for t in tasks:
        bad = adoption.prompt_violations(t["prompt"])
        if bad:
            raise SystemExit(f"{t['id']} is an unprompted task but its prompt mentions {bad}")
        try:
            resolve_task_repo(t, repo_dir, bench_dir=args.bench)
        except FileNotFoundError as exc:
            raise SystemExit(str(exc)) from exc

    conds = [c.strip() for c in args.conditions.split(",") if c.strip()]
    for c in conds:
        if c not in VALID_CONDITIONS:
            raise SystemExit(f"invalid condition {c!r}; valid: {', '.join(VALID_CONDITIONS)}")
    if args.baseline_condition and args.baseline_condition not in VALID_CONDITIONS:
        raise SystemExit(
            f"invalid --baseline-condition {args.baseline_condition!r}; valid: {', '.join(VALID_CONDITIONS)}"
        )

    try:
        if "candidate" in conds or args.candidate_bin:
            _validate_executable(args.candidate_bin, "--candidate-bin")
        if args.plugin_bin:
            _validate_executable(args.plugin_bin, "--plugin-bin")
    except (ValueError, FileNotFoundError) as exc:
        raise SystemExit(str(exc)) from exc

    if args.out:
        out_dir = Path(args.out)
        out_dir.mkdir(parents=True, exist_ok=True)
    else:
        out_dir = Path(tempfile.mkdtemp(prefix="agy-eval-"))
    (out_dir / "transcripts").mkdir(parents=True, exist_ok=True)

    recs = run_suite(tasks, conds, args, out_dir, repo_dir)

    summary = summarize(recs, tasks, baseline_condition=args.baseline_condition)
    meta = {
        "model": args.model,
        "conditions": conds,
        "baseline_condition": summary.get("bootstrap", {}).get("baseline") if summary.get("bootstrap") else args.baseline_condition,
        "bench": str(Path(args.bench).resolve()) if args.bench else None,
        "overlay_dir": str(args.overlay_dir) if args.overlay_dir else None,
        "candidate_bin": str(Path(args.candidate_bin).resolve()) if args.candidate_bin else None,
        "plugin_bin": str(Path(args.plugin_bin).resolve()) if args.plugin_bin else None,
        "jobs": args.jobs,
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
