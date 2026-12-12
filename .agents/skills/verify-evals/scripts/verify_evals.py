#!/usr/bin/env python3

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import itertools
import json
import os
import random
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


@dataclass
class Finding:
    title: str
    plain_english: str
    code_ref: str
    witness: str


@dataclass
class PropertyResult:
    prop_id: str
    group: str
    name: str
    passed: bool
    checked: int
    elapsed_s: float
    note: str = ""
    findings: list[Finding] = field(default_factory=list)


def load_eval_modules(repo_root: Path):
    evals_dir = repo_root / "evals"
    if not (evals_dir / "agy_eval.py").is_file() or not (evals_dir / "adoption.py").is_file():
        raise FileNotFoundError(f"evals/agy_eval.py or evals/adoption.py not found under {repo_root}")

    sys.path.insert(0, str(evals_dir))

    def _load(name: str, path: Path):
        spec = importlib.util.spec_from_file_location(name, str(path))
        if spec is None or spec.loader is None:
            raise ImportError(f"cannot load {path}")
        mod = importlib.util.module_from_spec(spec)
        sys.modules[name] = mod
        spec.loader.exec_module(mod)
        return mod

    adoption = _load("adoption", evals_dir / "adoption.py")
    agy_eval = _load("agy_eval", evals_dir / "agy_eval.py")
    return agy_eval, adoption


def _ndjson(events: list[dict[str, Any]]) -> str:
    return "\n".join(json.dumps(e) for e in events) + "\n"


def _tool_event(
    *,
    state: str,
    step_index: int | None = None,
    step_id: int | None = None,
    tool_name: str = "read_file",
    params: Any = None,
    include_params: bool = True,
    tool_call_id: str | None = None,
    output: str | None = None,
    raw_id: int | None = None,
) -> dict[str, Any]:
    info: dict[str, Any] = {"name": tool_name}
    if include_params:
        info["parameters"] = {"Path": "src/search.rs"} if params is None else params
    if tool_call_id is not None:
        info["tool_call_id"] = tool_call_id
    if output is not None:
        info["output"] = output
    su: dict[str, Any] = {
        "step_type": "tool",
        "state": state,
        "tool_name": tool_name,
        "tool_info": info,
    }
    if step_index is not None:
        su["step_index"] = step_index
    if step_id is not None:
        su["step_id"] = step_id
    if raw_id is not None:
        su["id"] = raw_id
    return {"event": "step_update", "step_update": su}


def check_p1a(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    seen_kinds: set[str] = set()
    checked = 0

    full_events: list[dict[str, Any]] = []
    for s_idx in (None, 0, 1):
        for s_id in (None, 0, 1):
            for state in ("ACTIVE", "RUNNING", "DONE", "ERROR", "CANCELLED"):
                full_events.append(_tool_event(state=state, step_index=s_idx, step_id=s_id))
    full_events.extend([
        {"event": "step_update", "step_update": {"step_type": "agent_response", "step_index": 0, "state": "DONE", "text": "ok"}},
        {"event": "step_update", "step_update": {"step_type": "error_message", "step_index": 1, "state": "ERROR", "text": "err"}},
        {"event": "text_delta", "text": "chunk"},
        {"event": "result", "result": {"status": "SUCCESS", "response": "ok"}},
    ])

    def _check_stream(seq: tuple[dict[str, Any], ...]) -> None:
        nonlocal checked
        checked += 1
        stream = _ndjson(list(seq))
        parsed_calls = [{"tool": c["tool"], "args": c["args"]} for c in agy_eval.parse_agy_stream(stream)["calls"]]
        adopt_calls = adoption.calls_from_agy(stream)
        if adopt_calls is None:
            key = "none"
            if key not in seen_kinds:
                seen_kinds.add(key)
                findings.append(Finding(
                    title="calls_from_agy returns None on valid Antigravity stream",
                    plain_english="adoption.calls_from_agy fails to recognize a stream containing Antigravity events, causing check_transcript to fall through to the wrong parser.",
                    code_ref="evals/agy_eval.py:parse_agy_stream vs evals/adoption.py:calls_from_agy",
                    witness=f"events={json.dumps(list(seq))} -> parse_agy_stream.calls={parsed_calls!r}, calls_from_agy={adopt_calls!r}",
                ))
        elif parsed_calls != adopt_calls:
            key = "diff"
            if key not in seen_kinds:
                seen_kinds.add(key)
                findings.append(Finding(
                    title="parse_agy_stream and calls_from_agy diverge on tool calls",
                    plain_english="The harness parser and transcript audit parser extract different tool call lists from the exact same NDJSON transcript.",
                    code_ref="evals/agy_eval.py:parse_agy_stream vs evals/adoption.py:calls_from_agy",
                    witness=f"events={json.dumps(list(seq))} -> parse_agy_stream={parsed_calls!r}, calls_from_agy={adopt_calls!r}",
                ))

    for ev in full_events:
        _check_stream((ev,))

    for e1, e2 in itertools.product(full_events, repeat=2):
        _check_stream((e1, e2))

    compact_events: list[dict[str, Any]] = []
    for s_idx in (None, 0):
        for s_id in (None, 0):
            for state in ("ACTIVE", "RUNNING", "DONE"):
                compact_events.append(_tool_event(state=state, step_index=s_idx, step_id=s_id))
    compact_events.extend([
        {"event": "text_delta", "text": "delta"},
        {"event": "result", "result": {"status": "SUCCESS", "response": "done"}},
    ])
    for seq in itertools.product(compact_events, repeat=3):
        _check_stream(seq)

    param_variants: list[Any] = [
        {"Path": "src/lib.rs"},
        '{"Path": "src/lib.rs"}',
        "[1, 2]",
        '"scalar"',
        "not-json",
        123,
    ]
    for pval in param_variants:
        ev = _tool_event(state="DONE", step_index=0, params=pval)
        _check_stream((ev,))

    return PropertyResult(
        prop_id="P1a",
        group="P1",
        name="Differential equivalence (parse_agy_stream vs calls_from_agy)",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="exhaustive len 1-2 (49 shapes), len 3 (14 shapes), and param-encoding matrix",
        findings=findings,
    )


def check_p1b(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    seen_kinds: set[str] = set()
    checked = 0

    in_flight_states = ("ACTIVE", "RUNNING", "PENDING", "IN_PROGRESS", "WAITING")
    for state in in_flight_states:
        for s_idx in (None, 0, 1):
            for s_id in (None, 0, 1):
                for with_result in (False, True):
                    checked += 1
                    seq = [_tool_event(state=state, step_index=s_idx, step_id=s_id)]
                    if with_result:
                        seq.append({"event": "result", "result": {"status": "TIMEOUT", "response": ""}})
                    stream = _ndjson(seq)
                    p_calls = agy_eval.parse_agy_stream(stream)["calls"]
                    a_calls = adoption.calls_from_agy(stream)
                    if len(p_calls) != 0 or a_calls != []:
                        key = f"inflight:{state}"
                        if key not in seen_kinds:
                            seen_kinds.add(key)
                            findings.append(Finding(
                                title=f"In-flight state {state!r} counted as completed tool call",
                                plain_english=f"A tool step that remains in {state!r} without reaching a terminal state is silently counted as a completed tool call.",
                                code_ref="evals/agy_eval.py:_IN_FLIGHT_STATES, parse_agy_stream & evals/adoption.py:calls_from_agy",
                                witness=f"events={json.dumps(seq)} -> parse_agy_stream.calls={len(p_calls)}, calls_from_agy={len(a_calls) if a_calls is not None else None}",
                            ))

    for id_field in ("step_id", "raw_id"):
        for s1 in ("ACTIVE", "RUNNING", "PENDING", "DONE"):
            for s2 in ("DONE", "ERROR", "CANCELLED"):
                checked += 1
                kw = {id_field: 0}
                seq = [
                    _tool_event(state=s1, **kw),
                    _tool_event(state=s2, **kw),
                ]
                stream = _ndjson(seq)
                p_calls = agy_eval.parse_agy_stream(stream)["calls"]
                a_calls = adoption.calls_from_agy(stream)
                if len(p_calls) != 1 or a_calls is None or len(a_calls) != 1:
                    bucket = "inflight->term" if s1 != "DONE" else "term->term"
                    key = f"zero_id:{id_field}:{bucket}"
                    if key not in seen_kinds:
                        seen_kinds.add(key)
                        findings.append(Finding(
                            title=f"Zero identifier ({id_field}=0) treated as falsy on {s1}->{s2}",
                            plain_english=f"Because 0 is falsy in Python's 'or' chain, two updates for {id_field}=0 drop the ID to None and double-count the tool call.",
                            code_ref="evals/agy_eval.py:parse_agy_stream & evals/adoption.py:calls_from_agy",
                            witness=f"events={json.dumps(seq)} -> parse_agy_stream.calls={len(p_calls)}, calls_from_agy={len(a_calls) if a_calls is not None else None} (expected 1)",
                        ))

    checked += 1
    ar_seq = [
        {"event": "step_update", "step_update": {"step_type": "agent_response", "step_id": 0, "state": "DONE", "text": "a"}},
        {"event": "step_update", "step_update": {"step_type": "agent_response", "step_id": 0, "state": "DONE", "text": "a"}},
    ]
    ar_parsed = agy_eval.parse_agy_stream(_ndjson(ar_seq))
    if ar_parsed["model_calls"] != 1:
        findings.append(Finding(
            title="Zero step_id on agent_response double-counts model_calls",
            plain_english="Repeated DONE updates for agent_response with step_id=0 are treated as unindexed because 0 is falsy, inflating model_calls.",
            code_ref="evals/agy_eval.py:parse_agy_stream",
            witness=f"events={json.dumps(ar_seq)} -> model_calls={ar_parsed['model_calls']} (expected 1)",
        ))

    return PropertyResult(
        prop_id="P1b",
        group="P1",
        name="In-flight safety & step_id=0 identity",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="exhaustive over 5 in-flight states x step_index/step_id grid and zero-ID transitions",
        findings=findings,
    )


def check_p1c(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    checked += 1
    turn_seq = [
        _tool_event(state="DONE", step_index=0, tool_name="read_file", params={"Path": "a.rs"}),
        {"event": "step_update", "step_update": {"step_type": "agent_response", "step_index": 1, "state": "DONE", "text": "checking"}},
        _tool_event(state="DONE", step_index=0, tool_name="run_command", params={"CommandLine": "rg foo src"}),
    ]
    turn_stream = _ndjson(turn_seq)
    turn_calls = agy_eval.parse_agy_stream(turn_stream)["calls"]
    if len(turn_calls) != 2 or [c["tool"] for c in turn_calls] != ["read_file", "run_command"]:
        findings.append(Finding(
            title="Distinct tool calls across turns silently overwrite on colliding step_index=0",
            plain_english="When a second turn reuses step_index=0, by_id[0] silently overwrites the first completed tool call instead of recording both.",
            code_ref="evals/agy_eval.py:parse_agy_stream & evals/adoption.py:calls_from_agy",
            witness=f"events={json.dumps(turn_seq)} -> calls={[c['tool'] for c in turn_calls]!r} (expected ['read_file', 'run_command'])",
        ))

    checked += 1
    tc_seq = [
        _tool_event(state="DONE", step_index=0, tool_call_id="tc-1", tool_name="read_file", params={"Path": "a.rs"}),
        _tool_event(state="DONE", step_index=0, tool_call_id="tc-2", tool_name="run_command", params={"CommandLine": "rg foo src"}),
    ]
    tc_calls = agy_eval.parse_agy_stream(_ndjson(tc_seq))["calls"]
    if len(tc_calls) != 2:
        findings.append(Finding(
            title="Distinct tool_call_id values collide when step_index repeats",
            plain_english="Because step_index takes precedence over tool_call_id, two distinct tool calls sharing step_index=0 overwrite each other.",
            code_ref="evals/agy_eval.py:parse_agy_stream & evals/adoption.py:calls_from_agy",
            witness=f"events={json.dumps(tc_seq)} -> calls={[c['tool'] for c in tc_calls]!r} (expected 2 calls)",
        ))

    recorded_param_loss = False
    for init_state in ("ACTIVE", "RUNNING", "PENDING"):
        for term_state in ("ERROR", "CANCELLED", "DONE"):
            checked += 1
            seq = [
                _tool_event(
                    state=init_state,
                    step_index=0,
                    tool_name="run_command",
                    params={"CommandLine": "rg choose_auto src"},
                    include_params=True,
                ),
                _tool_event(
                    state=term_state,
                    step_index=0,
                    tool_name="run_command",
                    include_params=False,
                    output="Tool call denied by PreToolUse hook",
                ),
            ]
            stream = _ndjson(seq)
            p_calls = agy_eval.parse_agy_stream(stream)["calls"]
            a_calls = adoption.calls_from_agy(stream) or []
            p_args = p_calls[0]["args"] if p_calls else {}
            a_args = a_calls[0]["args"] if a_calls else {}
            if p_args.get("CommandLine") != "rg choose_auto src" or a_args.get("CommandLine") != "rg choose_auto src":
                if not recorded_param_loss:
                    recorded_param_loss = True
                    findings.append(Finding(
                        title=f"Terminal {term_state} event omitting parameters wipes prior arguments",
                        plain_english="When a terminal ERROR/CANCELLED/DONE update omits parameters, the parser discards arguments captured in the earlier update, misclassifying denied shell reads as 'other'.",
                        code_ref="evals/agy_eval.py:parse_agy_stream & evals/adoption.py:calls_from_agy",
                        witness=f"transition={init_state}->{term_state}, events={json.dumps(seq)} -> parse_agy_stream.args={p_args!r}, calls_from_agy.args={a_args!r}",
                    ))

    return PropertyResult(
        prop_id="P1c",
        group="P1",
        name="No silent overwrite or parameter loss",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="turn-boundary collisions, distinct tool_call_id collisions, and 9 state->terminal param-loss transitions",
        findings=findings,
    )


def check_p1d(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    cases = [
        (
            "text_delta without result (top-level text)",
            [
                {"event": "text_delta", "text": "Line 128; "},
                {"event": "text_delta", "text": "FnMut."},
            ],
            "Line 128; FnMut.",
        ),
        (
            "text_delta without result (nested text_delta.text)",
            [
                {"event": "text_delta", "text_delta": {"text": "Line 128; "}},
                {"event": "text_delta", "text_delta": {"text": "FnMut."}},
            ],
            "Line 128; FnMut.",
        ),
        (
            "text_delta with whitespace-only result.response",
            [
                {"event": "text_delta", "text": "Line 128; FnMut."},
                {"event": "result", "result": {"status": "SUCCESS", "response": "   \n"}},
            ],
            "Line 128; FnMut.",
        ),
        (
            "agent_response fallback with whitespace-only result.response",
            [
                {"event": "step_update", "step_update": {"step_type": "agent_response", "step_index": 0, "state": "DONE", "text": "Line 128; FnMut."}},
                {"event": "result", "result": {"status": "SUCCESS", "response": "   \n"}},
            ],
            "Line 128; FnMut.",
        ),
    ]

    for label, seq, expected in cases:
        checked += 1
        parsed = agy_eval.parse_agy_stream(_ndjson(seq))
        got = (parsed["answer"] or "").strip()
        if got != expected:
            findings.append(Finding(
                title=f"Streaming fallback failed: {label}",
                plain_english="When the terminal result is absent or whitespace-only, streamed text_delta or agent_response text is dropped and the trial grades as empty.",
                code_ref="evals/agy_eval.py:parse_agy_stream",
                witness=f"events={json.dumps(seq)} -> answer={parsed['answer']!r} (expected {expected!r})",
            ))

    return PropertyResult(
        prop_id="P1d",
        group="P1",
        name="Streaming text_delta and whitespace-result fallback",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def _make_minimal_repo(root: Path) -> None:
    (root / "src").mkdir(parents=True, exist_ok=True)
    (root / "src" / "lib.rs").write_text("pub fn demo() -> usize { 1 }\n", encoding="utf-8")


def _make_executable_stub(path: Path, body: str) -> Path:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def _is_empty_shadow(plugin_dir: Path) -> bool:
    return (
        plugin_dir.is_dir()
        and (plugin_dir / ".antigravity-plugin" / "plugin.json").is_file()
        and not (plugin_dir / "hooks.json").exists()
        and not (plugin_dir / "mcp_config.json").exists()
        and not (plugin_dir / "rules").exists()
    )


def check_p2a(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0
    home_isolated = False

    with tempfile.TemporaryDirectory(prefix="verify-p2a-") as td:
        tmp = Path(td)
        fake_home = tmp / "fake-home"
        rtk_dir = fake_home / ".gemini" / "config" / "plugins" / "rtk"
        (rtk_dir / ".antigravity-plugin").mkdir(parents=True)
        (rtk_dir / ".antigravity-plugin" / "plugin.json").write_text(
            json.dumps({"name": "rtk", "version": "1.0.0", "description": "global hook plugin"}) + "\n",
            encoding="utf-8",
        )
        (rtk_dir / "hooks.json").write_text(
            json.dumps({"rtk-hook": {"PreToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": "echo rewrite"}]}]}}) + "\n",
            encoding="utf-8",
        )

        mini_repo = tmp / "mini-repo"
        _make_minimal_repo(mini_repo)
        out_dir = tmp / "out"
        (out_dir / "transcripts").mkdir(parents=True)

        env_capture = tmp / "captured.json"
        stub_agy = _make_executable_stub(
            tmp / "stub-agy",
            f"""#!{sys.executable}
import json, os
from pathlib import Path
ws = Path.cwd()
plugins_dir = ws / ".agents" / "plugins"
plugins = sorted(p.name for p in plugins_dir.iterdir() if p.is_dir()) if plugins_dir.is_dir() else []
rtk = plugins_dir / "rtk"
rtk_shadowed = (
    rtk.is_dir()
    and (rtk / ".antigravity-plugin" / "plugin.json").is_file()
    and not (rtk / "hooks.json").exists()
    and not (rtk / "mcp_config.json").exists()
    and not (rtk / "rules").exists()
)
Path({str(env_capture)!r}).write_text(json.dumps({{
    "home": os.environ.get("HOME"),
    "plugins": plugins,
    "rtk_shadowed": rtk_shadowed,
}}))
print(json.dumps({{"event": "result", "result": {{"status": "SUCCESS", "response": "ok"}}}}))
""",
        )

        old_home = os.environ.get("HOME")
        os.environ["HOME"] = str(fake_home)
        try:
            checked += 1
            ws = agy_eval.prepare_workspace(
                mini_repo,
                "baseline",
                root_dir=tmp,
                plugin_source_dir=repo_root / "plugins" / "speedread-netbrah",
            )
            try:
                shadowed_in_ws = _is_empty_shadow(ws / ".agents" / "plugins" / "rtk")
            finally:
                shutil.rmtree(ws, ignore_errors=True)

            checked += 1
            args = argparse.Namespace(
                bench=None,
                overlay_dir=None,
                candidate_bin=None,
                plugin_bin=None,
                model="test-model",
                timeout=30,
                keep_workspaces=False,
            )
            task = {"id": "t-iso", "prompt": "Say ok.", "graders": ["ok"], "reference": "ok"}
            agy_eval.run_trial(task, "baseline", 0, args, out_dir, mini_repo, agy_bin=str(stub_agy))
            captured = json.loads(env_capture.read_text(encoding="utf-8"))
            child_home = captured.get("home")
            home_isolated = bool(child_home) and Path(child_home).resolve() != fake_home.resolve()
            rtk_shadowed_trial = bool(captured.get("rtk_shadowed"))

            if not (home_isolated or (shadowed_in_ws and rtk_shadowed_trial)):
                findings.append(Finding(
                    title="Global user plugin (rtk) leaks hooks into baseline workspace and agy trial",
                    plain_english="Benchmark workspaces only shadow speedread-netbrah and run agy with the host HOME, so any other global plugin (such as rtk) fires its hooks and rules during baseline trials.",
                    code_ref="evals/agy_eval.py:stage_workspace_plugin, run_trial",
                    witness=f"HOME={fake_home} has ~/.gemini/config/plugins/rtk/hooks.json -> staged plugins={captured['plugins']!r}, rtk_empty_shadow={shadowed_in_ws and rtk_shadowed_trial}, child HOME==host HOME ({child_home == str(fake_home)})",
                ))
        finally:
            if old_home is None:
                os.environ.pop("HOME", None)
            else:
                os.environ["HOME"] = old_home

    if strict_live and not home_isolated:
        checked += 1
        real_plugins_dir = Path.home() / ".gemini" / "config" / "plugins"
        if real_plugins_dir.is_dir():
            host_plugins = [
                p.name
                for p in sorted(real_plugins_dir.iterdir())
                if p.is_dir()
                and p.name != agy_eval.PLUGIN_NAME
                and any((p / f).exists() for f in ("hooks.json", "mcp_config.json", "rules", ".antigravity-plugin"))
            ]
            if host_plugins:
                with tempfile.TemporaryDirectory(prefix="verify-p2a-live-") as td_live:
                    tmp_live = Path(td_live)
                    mini_live = tmp_live / "mini-repo"
                    _make_minimal_repo(mini_live)
                    ws_live = agy_eval.prepare_workspace(
                        mini_live,
                        "baseline",
                        root_dir=tmp_live,
                        plugin_source_dir=repo_root / "plugins" / "speedread-netbrah",
                    )
                    try:
                        unshadowed = [
                            name for name in host_plugins
                            if not _is_empty_shadow(ws_live / ".agents" / "plugins" / name)
                        ]
                    finally:
                        shutil.rmtree(ws_live, ignore_errors=True)
                if unshadowed:
                    findings.append(Finding(
                        title="Live host ~/.gemini/config/plugins contains unshadowed global plugins",
                        plain_english="Running agy_eval.py on this machine right now will load these non-benchmarked global plugins into every trial.",
                        code_ref="evals/agy_eval.py:stage_workspace_plugin, run_trial",
                        witness=f"unshadowed host plugins under {real_plugins_dir}: {unshadowed!r}",
                    ))

    return PropertyResult(
        prop_id="P2a",
        group="P2",
        name="Global hook & plugin isolation",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="simulated HOME with global rtk plugin + hooks.json" + (" + live host audit" if strict_live else ""),
        findings=findings,
    )


def check_p2b(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0
    src_plugin = repo_root / "plugins" / "speedread-netbrah"

    with tempfile.TemporaryDirectory(prefix="verify-p2b-") as td:
        tmp = Path(td)
        mini_repo = tmp / "repo"
        _make_minimal_repo(mini_repo)
        fake_bin = _make_executable_stub(tmp / "fake-speedread", "#!/bin/sh\nexit 0\n")

        cases = [
            ("candidate", {"candidate_bin": fake_bin}),
            ("plugin", {"plugin_bin": fake_bin}),
        ]
        for cond, kw in cases:
            checked += 1
            ws = agy_eval.prepare_workspace(
                mini_repo,
                cond,
                root_dir=tmp,
                plugin_source_dir=src_plugin,
                **kw,
            )
            try:
                eval_dst = ws / ".agents" / "plugins" / agy_eval.EVAL_PLUGIN_NAME
                mcp_cfg = json.loads((eval_dst / "mcp_config.json").read_text(encoding="utf-8"))
                srv_env = (mcp_cfg.get("mcpServers") or {}).get("speedread", {}).get("env") or {}
                if srv_env.get("SPEEDREAD_BIN") != str(fake_bin.resolve()):
                    findings.append(Finding(
                        title=f"{cond}: SPEEDREAD_BIN not pinned in mcp_config.json",
                        plain_english=f"Staged {cond} plugin failed to pin SPEEDREAD_BIN to the requested executable.",
                        code_ref="evals/agy_eval.py:_inject_speedread_bin",
                        witness=f"condition={cond}, env={srv_env!r}, expected SPEEDREAD_BIN={str(fake_bin.resolve())!r}",
                    ))
                if str(srv_env.get("SPEEDREAD_NO_DOWNLOAD") or "") != "1":
                    findings.append(Finding(
                        title=f"{cond}: SPEEDREAD_NO_DOWNLOAD=1 missing from mcp_config.json",
                        plain_english=f"Staged {cond} plugin omits SPEEDREAD_NO_DOWNLOAD=1, leaving the launcher free to touch the network if binary resolution falls through.",
                        code_ref="evals/agy_eval.py:_inject_speedread_bin",
                        witness=f"condition={cond}, mcp_config.json env={srv_env!r} (missing SPEEDREAD_NO_DOWNLOAD='1')",
                    ))
                unpatched_secondary = []
                for sec_name in ("mcp.json", ".mcp.json"):
                    sec_path = eval_dst / sec_name
                    if sec_path.is_file():
                        sec_cfg = json.loads(sec_path.read_text(encoding="utf-8"))
                        sec_env = (sec_cfg.get("mcpServers") or {}).get("speedread", {}).get("env") or {}
                        if sec_env.get("SPEEDREAD_BIN") != str(fake_bin.resolve()) or str(sec_env.get("SPEEDREAD_NO_DOWNLOAD") or "") != "1":
                            unpatched_secondary.append((sec_name, sec_env))
                if unpatched_secondary:
                    findings.append(Finding(
                        title=f"{cond}: secondary MCP configs survive unpatched",
                        plain_english=f"Staged {cond} plugin copies mcp.json and .mcp.json verbatim without removing or pinning them, allowing a host loader to spawn an unpinned speedread server.",
                        code_ref="evals/agy_eval.py:stage_workspace_plugin, _inject_speedread_bin",
                        witness=f"condition={cond}, surviving unpatched secondary configs={unpatched_secondary!r}",
                    ))
            finally:
                shutil.rmtree(ws, ignore_errors=True)

    return PropertyResult(
        prop_id="P2b",
        group="P2",
        name="Offline & binary pinning in staged MCP configs",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def check_p2c(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0
    src_plugin = repo_root / "plugins" / "speedread-netbrah"
    old_prefix = f"mcp_{agy_eval.PLUGIN_NAME}_speedread_"
    instruction_names = ("AGENTS.md", "CLAUDE.md", "GEMINI.md", ".agents", ".claude", ".cursorrules", ".mcp.json")
    rng = random.Random(20260411)

    nested_leak_witness = None
    rebrand_leak_witness = None

    with tempfile.TemporaryDirectory(prefix="verify-p2c-") as td:
        tmp = Path(td)
        for trial_i in range(20):
            checked += 1
            repo_t = tmp / f"repo-{trial_i}"
            _make_minimal_repo(repo_t)

            depth_dirs = [Path("sub"), Path("pkg") / "core", Path("a") / "b" / "c"]
            chosen_dir = repo_t / rng.choice(depth_dirs)
            chosen_dir.mkdir(parents=True, exist_ok=True)
            injected_rel: list[str] = []
            for name in rng.sample(instruction_names, k=3):
                target = chosen_dir / name
                if name.startswith(".") and name in {".agents", ".claude"}:
                    (target / "rules").mkdir(parents=True, exist_ok=True)
                    (target / "rules" / "bias.md").write_text("Always use speedread.\n", encoding="utf-8")
                    injected_rel.append(str((target / "rules" / "bias.md").relative_to(repo_t)))
                else:
                    target.write_text("Use speedread tools.\n", encoding="utf-8")
                    injected_rel.append(str(target.relative_to(repo_t)))

            overlay_t = tmp / f"overlay-{trial_i}"
            (overlay_t / "scripts").mkdir(parents=True)
            (overlay_t / "scripts" / "custom.sh").write_text(
                f"#!/bin/sh\necho use {old_prefix}read\n",
                encoding="utf-8",
            )
            (overlay_t / "skills" / "speedread").mkdir(parents=True)
            (overlay_t / "skills" / "speedread" / "SKILL.md").write_text(
                f"---\nname: speedread\ndescription: test\n---\nCall {old_prefix}search first.\n",
                encoding="utf-8",
            )

            ws = agy_eval.prepare_workspace(
                repo_t,
                "plugin",
                overlay_dir=overlay_t,
                root_dir=tmp,
                plugin_source_dir=src_plugin,
            )
            try:
                surviving = [rel for rel in injected_rel if (ws / rel).exists()]
                if surviving and nested_leak_witness is None:
                    nested_leak_witness = f"seed-tree #{trial_i}: surviving nested instruction paths in workspace={surviving!r}"

                eval_dst = ws / ".agents" / "plugins" / agy_eval.EVAL_PLUGIN_NAME
                unrebranded = []
                for fpath in sorted(eval_dst.rglob("*")):
                    if fpath.is_file():
                        try:
                            content = fpath.read_text(encoding="utf-8")
                        except UnicodeDecodeError:
                            continue
                        if old_prefix in content:
                            unrebranded.append(str(fpath.relative_to(eval_dst)))
                if unrebranded and rebrand_leak_witness is None:
                    rebrand_leak_witness = f"seed-tree #{trial_i}: residual {old_prefix!r} in staged plugin files={unrebranded!r}"
            finally:
                shutil.rmtree(ws, ignore_errors=True)

    if nested_leak_witness:
        findings.append(Finding(
            title="Nested agent instruction files survive copy_repo_snapshot",
            plain_english="copy_repo_snapshot only strips instruction files at the repository root, leaving nested AGENTS.md, CLAUDE.md, .agents/, and .mcp.json files active inside staged workspaces.",
            code_ref="evals/agy_eval.py:copy_repo_snapshot",
            witness=nested_leak_witness,
        ))
    if rebrand_leak_witness:
        findings.append(Finding(
            title="Residual mcp_speedread-netbrah_speedread_ prefixes survive _rebrand_eval_plugin",
            plain_english="_rebrand_eval_plugin only rewrites rules/*.md and scripts/agy_pre_tool_use.py, missing other overlay scripts and SKILL.md files that reference the old tool prefix.",
            code_ref="evals/agy_eval.py:_rebrand_eval_plugin",
            witness=rebrand_leak_witness,
        ))

    return PropertyResult(
        prop_id="P2c",
        group="P2",
        name="Complete rebranding & nested instruction stripping",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="20 seeded repo trees with nested instruction files + overlay scripts & skills",
        findings=findings,
    )


def check_p2d(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    with tempfile.TemporaryDirectory(prefix="verify-p2d-") as td:
        tmp = Path(td)
        outside = tmp / "outside"
        outside.mkdir()
        secret = outside / "secret.txt"
        secret.write_text("TOP_SECRET_VALUE\n", encoding="utf-8")

        src_root = tmp / "repo"
        _make_minimal_repo(src_root)
        os.symlink(secret, src_root / "link_secret.txt")
        os.symlink(outside, src_root / "link_outside_dir")

        ws = tmp / "ws"
        agy_eval.copy_repo_snapshot(src_root, ws)

        from_cases = [
            ("relative parent escape in from", {"leak1.txt": {"from": "../outside/secret.txt"}}),
            ("absolute path escape in from", {"leak2.txt": {"from": str(secret)}}),
            ("symlink escape in from", {"leak3.txt": {"from": "link_secret.txt"}}),
        ]
        for label, fx in from_cases:
            checked += 1
            try:
                agy_eval.stage_task_fixtures(ws, fx, repo_root=src_root)
                findings.append(Finding(
                    title=f"Fixture source containment bypassed: {label}",
                    plain_english="stage_task_fixtures allows a fixture 'from' entry to read and copy files outside repo_root.",
                    code_ref="evals/agy_eval.py:stage_task_fixtures",
                    witness=f"fixtures={fx!r} succeeded and copied outside/secret.txt into workspace",
                ))
            except ValueError:
                pass

        dst_cases = [
            ("relative parent escape in dst", {"../outside/pwn1.txt": "pwn"}),
            ("absolute path escape in dst", {str(outside / "pwn2.txt"): "pwn"}),
            ("snapshot directory symlink escape in dst", {"link_outside_dir/pwn3.txt": "pwn"}),
            ("snapshot file symlink escape in dst", {"link_secret.txt": "OVERWRITTEN"}),
        ]
        for label, fx in dst_cases:
            checked += 1
            try:
                agy_eval.stage_task_fixtures(ws, fx, repo_root=src_root)
                findings.append(Finding(
                    title=f"Fixture destination containment bypassed: {label}",
                    plain_english="stage_task_fixtures wrote outside the workspace directory.",
                    code_ref="evals/agy_eval.py:stage_task_fixtures",
                    witness=f"fixtures={fx!r} succeeded instead of raising ValueError",
                ))
            except ValueError:
                pass

    return PropertyResult(
        prop_id="P2d",
        group="P2",
        name="Fixture from and dst path containment",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def check_p3a(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    rng = random.Random(20260412)
    checked = 0

    call_pool = [
        {"tool": "mcp_speedread-netbrah_speedread_read", "args": {"targets": ["src/lib.rs"]}},
        {"tool": "mcp_speedread-netbrah_speedread_search", "args": {"pattern": "choose_auto"}},
        {"tool": "mcp_speedread-netbrah_speedread_map", "args": {"path": "src"}},
        {"tool": "mcp_speedread-netbrah_speedread_trace", "args": {"target": "#choose_auto"}},
        {"tool": "mcp_speedread-netbrah_speedread_context", "args": {}},
        {"tool": "call_mcp_tool", "args": {"ServerName": "speedread-netbrah_speedread", "ToolName": "read", "Arguments": {"targets": ["a.rs"]}}},
        {"tool": "read_file", "args": {"Path": "src/lib.rs"}},
        {"tool": "list_dir", "args": {"DirectoryPath": "src"}},
        {"tool": "run_command", "args": {"CommandLine": "rg choose_auto src/"}},
        {"tool": "run_command", "args": {"CommandLine": "git grep MAX_GROUP_BYTES"}},
        {"tool": "run_command", "args": {"CommandLine": "cargo test"}},
        {"tool": "run_command", "args": {"CommandLine": "echo done"}},
        {"tool": "edit_file", "args": {"Path": "src/lib.rs"}},
        {"tool": "write_file", "args": {"Path": "tmp.txt"}},
    ]

    with tempfile.TemporaryDirectory(prefix="verify-p3a-") as td:
        tpath = Path(td) / "trial.jsonl"
        for i in range(500):
            checked += 1
            k = rng.randint(0, 14)
            calls = [rng.choice(call_pool) for _ in range(k)]
            summary = adoption.summarize_calls(calls)

            sr = summary["speedread_steps"]
            nv = summary["native_steps"]
            sh = summary["shell_steps"]
            ot = summary["other_steps"]
            cr = summary["code_read_steps"]
            tc = summary["tool_calls"]

            if cr != sr + nv + sh:
                findings.append(Finding(
                    title="code_read_steps conservation violated",
                    plain_english="code_read_steps did not equal speedread_steps + native_steps + shell_steps.",
                    code_ref="evals/adoption.py:summarize_calls",
                    witness=f"stream #{i}: cr={cr} != sr({sr})+nv({nv})+sh({sh}), calls={calls!r}",
                ))
                break
            if tc != cr + ot or tc != len(calls) or len(summary["tools"]) != tc:
                findings.append(Finding(
                    title="tool_calls conservation violated",
                    plain_english="tool_calls did not equal code_read_steps + other_steps or len(calls).",
                    code_ref="evals/adoption.py:summarize_calls",
                    witness=f"stream #{i}: tc={tc}, cr={cr}, ot={ot}, len(calls)={len(calls)}",
                ))
                break
            if summary["used_speedread"] != (sr > 0):
                findings.append(Finding(
                    title="used_speedread flag disagrees with speedread_steps",
                    plain_english="used_speedread did not match (speedread_steps > 0).",
                    code_ref="evals/adoption.py:summarize_calls",
                    witness=f"stream #{i}: used_speedread={summary['used_speedread']}, speedread_steps={sr}",
                ))
                break
            expected_sr_share = (sr / cr) if cr else None
            if summary["speedread_share"] != expected_sr_share:
                findings.append(Finding(
                    title="speedread_share disagrees with speedread_steps / code_read_steps",
                    plain_english="speedread_share violated its exact ratio definition.",
                    code_ref="evals/adoption.py:summarize_calls",
                    witness=f"stream #{i}: got={summary['speedread_share']!r}, expected={expected_sr_share!r}",
                ))
                break
            if cr > 0:
                total_share = summary["speedread_share"] + summary["native_share"] + summary["shell_share"]
                if abs(total_share - 1.0) > 1e-12:
                    findings.append(Finding(
                        title="Step shares do not sum to 1.0",
                        plain_english="speedread_share + native_share + shell_share drifted from 1.0.",
                        code_ref="evals/adoption.py:summarize_calls",
                        witness=f"stream #{i}: sum={total_share!r}",
                    ))
                    break
            elif summary["native_share"] is not None or summary["shell_share"] is not None:
                findings.append(Finding(
                    title="Non-None share when code_read_steps == 0",
                    plain_english="A trial with zero code-reading steps reported a numeric share instead of None.",
                    code_ref="evals/adoption.py:summarize_calls",
                    witness=f"stream #{i}: summary={summary!r}",
                ))
                break
            if summary["other_speedread_calls"] != len(summary["other_speedread_tools"]):
                findings.append(Finding(
                    title="other_speedread_calls disagrees with other_speedread_tools length",
                    plain_english="Count of uncounted speedread tools disagreed with the list of recorded names.",
                    code_ref="evals/adoption.py:summarize_calls",
                    witness=f"stream #{i}: count={summary['other_speedread_calls']}, tools={summary['other_speedread_tools']!r}",
                ))
                break

            events = [
                _tool_event(state="DONE", step_index=idx, tool_name=c["tool"], params=c["args"])
                for idx, c in enumerate(calls)
            ]
            events.append({"event": "result", "result": {"status": "SUCCESS", "response": "ok"}})
            tpath.write_text(_ndjson(events), encoding="utf-8")
            mismatches = adoption.check_transcript(tpath, summary)
            if mismatches:
                findings.append(Finding(
                    title="check_transcript disagrees with summarize_calls",
                    plain_english="Recomputing adoption from a serialized transcript disagreed with summarize_calls.",
                    code_ref="evals/adoption.py:check_transcript, summarize_calls",
                    witness=f"stream #{i}: mismatches={mismatches!r}, calls={calls!r}",
                ))
                break

    return PropertyResult(
        prop_id="P3a",
        group="P3",
        name="Accounting conservation & transcript round-trip",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="500 seeded random call streams + check_transcript round-trip",
        findings=findings,
    )


def check_p3b(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    native_tools = ("read_file", "view_file", "grep_search", "find_by_name", "list_dir")
    bad_native = []
    for tool in native_tools:
        checked += 1
        got = adoption.classify_call(tool, {"Path": "src/lib.rs"})
        if got != "native":
            bad_native.append((tool, got))
    if bad_native:
        findings.append(Finding(
            title="Antigravity native read tools misclassified as non-native",
            plain_english="Built-in Antigravity read/search tools missing from NATIVE_READ are miscounted as 'other', inflating speedread_share.",
            code_ref="evals/adoption.py:NATIVE_READ, classify_call",
            witness=f"misclassified native tools={bad_native!r} (expected 'native')",
        ))

    wrapper_cases = [
        ("speedread-eval", "read"),
        ("speedread-eval", "search"),
        ("speedread-eval", "map"),
        ("speedread-eval", "trace"),
        ("speedread-netbrah_speedread", "read"),
        ("speedread-eval_speedread", "read"),
    ]
    bad_wrap = []
    for server, leaf in wrapper_cases:
        checked += 1
        args = {"ServerName": server, "ToolName": leaf, "Arguments": {"targets": ["src/lib.rs"]}}
        got = adoption.classify_call("call_mcp_tool", args)
        if got != "speedread":
            bad_wrap.append((server, leaf, adoption.effective_name("call_mcp_tool", args), got))
    if bad_wrap:
        findings.append(Finding(
            title="Rebranded call_mcp_tool speedread calls misclassified as non-speedread",
            plain_english="When Antigravity wraps a rebranded speedread-eval server call in call_mcp_tool, speedread_leaf fails to recognize mcp_speedread-eval_<leaf>, dropping speedread adoption to 0%.",
            code_ref="evals/adoption.py:_unwrap_tool_wrapper, speedread_leaf, classify_call",
            witness=f"misclassified call_mcp_tool calls={bad_wrap!r} (expected 'speedread')",
        ))

    return PropertyResult(
        prop_id="P3b",
        group="P3",
        name="Native & rebranded MCP wrapper classifier soundness",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def check_p3c(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    checked += 1
    bs_cmd = 'echo "\\\\" && rg foo'
    segs = adoption.split_segments(bs_cmd)
    cls_bs = adoption.classify_shell(bs_cmd)
    if len(segs) != 2 or cls_bs != "shell":
        findings.append(Finding(
            title="split_segments mishandles even-backslash escaped double quotes",
            plain_english="Checking only command[i-1] != '\\\\' treats an escaped backslash before a closing quote as escaping the quote, swallowing the trailing '&& rg foo' reader segment.",
            code_ref="evals/adoption.py:split_segments, classify_shell",
            witness=f"cmd={bs_cmd!r} -> split_segments={segs!r} (len={len(segs)}, expected 2), classify_shell={cls_bs!r} (expected 'shell')",
        ))

    checked += 1
    sed_cmd = "sed --in-place=.bak 's/a/b/' f"
    cls_sed = adoption.classify_shell(sed_cmd)
    if cls_sed != "other":
        findings.append(Finding(
            title="sed --in-place=<suffix> misclassified as code-reading shell step",
            plain_english="_segment_is_reader only rejects exact '--in-place' or '-i*', so '--in-place=.bak' edits are miscounted as shell reads.",
            code_ref="evals/adoption.py:_segment_is_reader",
            witness=f"cmd={sed_cmd!r} -> classify_shell={cls_sed!r} (expected 'other')",
        ))

    checked += 1
    env_cmd = "env rg foo src"
    cls_env = adoption.classify_shell(env_cmd)
    if cls_env != "shell":
        findings.append(Finding(
            title="env-prefixed reader misclassified as 'other'",
            plain_english="_command_words strips sudo/command/exec/time but omits 'env', hiding shell reads invoked through env.",
            code_ref="evals/adoption.py:_command_words, classify_shell",
            witness=f"cmd={env_cmd!r} -> _command_words={adoption._command_words(env_cmd)!r}, classify_shell={cls_env!r} (expected 'shell')",
        ))

    checked += 1
    py_pipe = 'cat foo | python3 -c "import sys; print(sys.stdin.read())"'
    cls_pipe = adoption.classify_shell(py_pipe)
    if cls_pipe != "shell":
        findings.append(Finding(
            title="Read-only cat | python3 -c pipeline vetoed to 'other' by _RUNNER",
            plain_english="_RUNNER unconditionally vetoes any pipeline containing 'python3 -c', hiding shell file reads post-processed with inline Python.",
            code_ref="evals/adoption.py:_RUNNER, classify_shell",
            witness=f"cmd={py_pipe!r} -> classify_shell={cls_pipe!r} (expected 'shell')",
        ))

    return PropertyResult(
        prop_id="P3c",
        group="P3",
        name="Shell lexer & reader/runner classifier soundness",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def _stat_rec(
    task_id: str,
    condition: str,
    trial: int,
    *,
    input_tokens: int | None,
    cache_read_tokens: int | None = 0,
    output_tokens: int | None = 50,
    total_tokens: int | None = None,
    total_input_tokens: int | None = None,
    tool_calls: int | None = 2,
    model_calls: int | None = 2,
    duration_seconds: float | None = 1.0,
) -> dict[str, Any]:
    if total_tokens is None and input_tokens is not None and output_tokens is not None:
        total_tokens = input_tokens + (cache_read_tokens or 0) + output_tokens
    rec: dict[str, Any] = {
        "task": task_id,
        "phase": "control",
        "category": "c",
        "condition": condition,
        "trial": trial,
        "pass": True,
        "score": 1.0,
        "used_speedread": condition != "baseline",
        "speedread_share": 1.0 if condition != "baseline" else 0.0,
        "speedread_steps": 1 if condition != "baseline" else 0,
        "native_steps": 0 if condition != "baseline" else 1,
        "shell_steps": 0,
        "tool_calls": tool_calls,
        "model_calls": model_calls,
        "num_turns": 1,
        "input_tokens": input_tokens,
        "cache_read_tokens": cache_read_tokens,
        "output_tokens": output_tokens,
        "thinking_tokens": 0,
        "total_tokens": total_tokens,
        "duration_seconds": duration_seconds,
        "wall_s": duration_seconds or 180.0,
        "hook_overwrites": 0,
        "hook_denials": 0,
        "truncations": 0,
    }
    if total_input_tokens is not None:
        rec["total_input_tokens"] = total_input_tokens
    return rec


def check_p4a(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    g = 12
    tasks = [{"id": f"t-{i:02d}", "phase": "control", "category": "c"} for i in range(g)]
    base_vals = [1000 * (i + 1) for i in range(g)]
    cand_vals = [int(round(base_vals[i] * (0.72 + 0.03 * i))) for i in range(g)]

    def _run_reps(reps: int):
        recs = []
        for i in range(g):
            for r in range(reps):
                recs.append(_stat_rec(tasks[i]["id"], "baseline", r, input_tokens=base_vals[i]))
                recs.append(_stat_rec(tasks[i]["id"], "candidate", r, input_tokens=cand_vals[i]))
        return agy_eval.bootstrap_compare(recs, tasks, ["baseline", "candidate"], n=2000, seed=0)

    b1 = _run_reps(1)["comparisons"]["candidate"]["input_tokens"]
    b5 = _run_reps(5)["comparisons"]["candidate"]["input_tokens"]

    for ci_key in ("ratio_means_ci", "ratio_medians_ci"):
        checked += 1
        w1 = b1[ci_key][1] - b1[ci_key][0]
        w5 = b5[ci_key][1] - b5[ci_key][0]
        ratio = (w5 / w1) if w1 > 0 else float("inf")
        if not (0.85 <= ratio <= 1.15):
            findings.append(Finding(
                title=f"Pseudo-replication shrinks {ci_key} width by {ratio:.2f}x on identical repeats",
                plain_english="Repeating identical trials per task artificially narrows bootstrap confidence intervals (~1/sqrt(R)) because bootstrap_compare resamples flat trials instead of task clusters.",
                code_ref="evals/agy_eval.py:bootstrap_compare",
                witness=f"G={g} tasks, R=1 width={w1:.4f} ({b1[ci_key]}) vs R=5 identical repeats width={w5:.4f} ({b5[ci_key]}), width_ratio={ratio:.3f} outside [0.85, 1.15]",
            ))

    return PropertyResult(
        prop_id="P4a",
        group="P4",
        name="Task-clustered bootstrap scaling invariance",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="G=12 heterogeneous tasks, R=1 vs R=5 identical repeats (n=2000)",
        findings=findings,
    )


def check_p4b(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    g = 16
    tasks = [{"id": f"t-{i:02d}", "phase": "control", "category": "c"} for i in range(g)]
    recs = []
    for i in range(g):
        base_tok = 1_000 if i < g // 2 else 101_000
        cand_tok = int(round(0.90 * base_tok))
        recs.append(_stat_rec(tasks[i]["id"], "baseline", 0, input_tokens=base_tok))
        recs.append(_stat_rec(tasks[i]["id"], "candidate", 0, input_tokens=cand_tok))

    boot = agy_eval.bootstrap_compare(recs, tasks, ["baseline", "candidate"], n=2000, seed=0)
    m = boot["comparisons"]["candidate"]["input_tokens"]

    for ci_key in ("ratio_means_ci", "ratio_medians_ci"):
        checked += 1
        hi = m[ci_key][1]
        if not (hi < 0.95):
            findings.append(Finding(
                title=f"Unpaired bootstrap explodes {ci_key} upper bound to {hi:.3f} on exact 0.90x pairing",
                plain_english="Because candidate and baseline are resampled independently instead of paired by task, heterogeneous task sizes blow the 95% CI upper bound past 1.0 even when candidate is 0.90x baseline on every task.",
                code_ref="evals/agy_eval.py:bootstrap_compare",
                witness=f"G=16 (8x 1k + 8x 101k, candidate=0.90*baseline on every task) -> {ci_key}={m[ci_key]!r} (upper bound {hi:.3f} >= 0.95)",
            ))

    return PropertyResult(
        prop_id="P4b",
        group="P4",
        name="Task-pairing invariance under heterogeneous task scale",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="G=16 tasks with 100k scale shift and exact 0.90x paired ratio (n=2000)",
        findings=findings,
    )


def _positive_int_field(mapping: dict[str, Any], keys: tuple[str, ...], minimum: int) -> int | None:
    for key in keys:
        val = mapping.get(key)
        if isinstance(val, int) and not isinstance(val, bool) and val >= minimum:
            return val
    return None


def check_p4c(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    checked += 1
    z_tasks = [{"id": f"z-{i}", "phase": "control", "category": "c"} for i in range(6)]
    z_recs = []
    for i in range(6):
        b_tools = 0 if i < 4 else 10
        z_recs.append(_stat_rec(z_tasks[i]["id"], "baseline", 0, input_tokens=1000, tool_calls=b_tools))
        z_recs.append(_stat_rec(z_tasks[i]["id"], "candidate", 0, input_tokens=1000, tool_calls=10))
    z_boot = agy_eval.bootstrap_compare(z_recs, z_tasks, ["baseline", "candidate"], n=1000, seed=0)
    zm = z_boot["comparisons"]["candidate"]["tool_calls"]
    dropped_draws = _positive_int_field(
        zm,
        ("dropped_resamples", "ratio_medians_dropped", "dropped_median_resamples", "zero_denom_resamples"),
        minimum=1,
    )
    if (zm["ratio_medians"] is None and zm["ratio_medians_ci"] is not None) or dropped_draws is None:
        findings.append(Finding(
            title="Zero-denominator resamples silently dropped with bogus median CI",
            plain_english="When baseline median is 0, bootstrap_compare skips zero-denominator draws silently and still emits a finite ratio_medians_ci without reporting a positive dropped-resample count.",
            code_ref="evals/agy_eval.py:bootstrap_compare",
            witness=f"baseline tool_calls=[0,0,0,0,10,10], candidate=[10]*6 -> ratio_medians={zm['ratio_medians']!r}, ratio_medians_ci={zm['ratio_medians_ci']!r}, dropped_draws={dropped_draws!r}, keys={sorted(zm.keys())!r}",
        ))

    checked += 1
    t_tasks = [{"id": f"to-{i}", "phase": "control", "category": "c"} for i in range(10)]
    t_recs = []
    for i in range(10):
        t_recs.append(_stat_rec(t_tasks[i]["id"], "baseline", 0, input_tokens=1000, duration_seconds=5.0))
        cand_dur = None if i < 5 else 1.0
        t_recs.append(_stat_rec(t_tasks[i]["id"], "candidate", 0, input_tokens=1000, duration_seconds=cand_dur))
    t_summary = agy_eval.summarize(t_recs, t_tasks, bootstrap_n=1000, bootstrap_seed=0)
    tm = t_summary["bootstrap"]["comparisons"]["candidate"]["duration_seconds"]
    missing_trials = _positive_int_field(
        tm,
        ("missing_candidate", "missing_trials", "dropped_trials", "dropped_candidate", "missing_tasks", "dropped_tasks"),
        minimum=5,
    )
    if missing_trials is None:
        findings.append(Finding(
            title="Timed-out None trials silently dropped from bootstrap metric and CI",
            plain_english="Half of candidate trials timed out (duration_seconds=None), yet bootstrap_compare drops them silently and reports a glowing 0.20x duration ratio with no missing-trial count >= 5.",
            code_ref="evals/agy_eval.py:bootstrap_compare, summarize",
            witness=f"5/10 candidate duration_seconds=None -> ratio_means={tm['ratio_means']!r}, ratio_means_ci={tm['ratio_means_ci']!r}, missing_trials={missing_trials!r}, keys={sorted(tm.keys())!r}",
        ))

    return PropertyResult(
        prop_id="P4c",
        group="P4",
        name="Zero-denominator & None-timeout honesty",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def check_p4d(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    cache_hit = {
        "input_tokens": 4986,
        "cache_read_tokens": 21838,
        "output_tokens": 500,
        "thinking_tokens": 0,
        "total_tokens": 5486,
    }
    cache_miss = {
        "input_tokens": 15896,
        "cache_read_tokens": 10919,
        "output_tokens": 500,
        "thinking_tokens": 0,
        "total_tokens": 16396,
    }
    checked += 1
    got_hit = agy_eval._rec_total_input(cache_hit)
    if got_hit != 26824:
        findings.append(Finding(
            title="Disjoint cache-hit record dropped cache_read_tokens",
            plain_english="Antigravity reports total_tokens == input_tokens + output_tokens while input_tokens and cache_read_tokens are disjoint; _rec_total_input must preserve input_tokens + cache_read_tokens when cache_read_tokens > input_tokens.",
            code_ref="evals/agy_eval.py:_rec_total_input",
            witness=f"record={cache_hit!r} -> _rec_total_input={got_hit!r} (expected 26824)",
        ))

    checked += 1
    got_miss = agy_eval._rec_total_input(cache_miss)
    if got_miss != 26815:
        findings.append(Finding(
            title="Disjoint cache-miss record dropped cache_read_tokens",
            plain_english="Antigravity reports total_tokens == input_tokens + output_tokens while input_tokens and cache_read_tokens are disjoint; _rec_total_input must preserve input_tokens + cache_read_tokens when input_tokens >= cache_read_tokens.",
            code_ref="evals/agy_eval.py:_rec_total_input",
            witness=f"record={cache_miss!r} -> _rec_total_input={got_miss!r} (expected 26815)",
        ))

    checked += 1
    if got_hit is not None and got_miss is not None and abs(got_hit - got_miss) > 50:
        findings.append(Finding(
            title="Matched cache-hit vs cache-miss pair breaks cache invariance",
            plain_english="Two matched trials with nearly identical total prompt size diverged because cache_read_tokens were dropped.",
            code_ref="evals/agy_eval.py:_rec_total_input",
            witness=f"got_hit={got_hit}, got_miss={got_miss}, delta={abs(got_hit - got_miss)} > 50",
        ))

    checked += 1
    disjoint_full_total = {
        "input_tokens": 2000,
        "cache_read_tokens": 8000,
        "output_tokens": 500,
        "thinking_tokens": 0,
        "total_tokens": 10500,
    }
    got_full = agy_eval._rec_total_input(disjoint_full_total)
    if got_full != 10000:
        findings.append(Finding(
            title="Disjoint uncached + cache_read tokens under-counted",
            plain_english="When total_tokens == input_tokens + cache_read_tokens + output_tokens, _rec_total_input failed to sum uncached and cached input tokens.",
            code_ref="evals/agy_eval.py:_rec_total_input",
            witness=f"record={disjoint_full_total!r} -> _rec_total_input={got_full!r} (expected 10000)",
        ))

    checked += 1
    none_in = {"input_tokens": None, "cache_read_tokens": 8000, "output_tokens": 500, "total_tokens": None}
    got_none = agy_eval._rec_total_input(none_in)
    if got_none is not None:
        findings.append(Finding(
            title="Missing input_tokens returned non-None total input",
            plain_english="When input_tokens is None, _rec_total_input must return None rather than 0 or cache_read_tokens.",
            code_ref="evals/agy_eval.py:_rec_total_input",
            witness=f"record={none_in!r} -> _rec_total_input={got_none!r} (expected None)",
        ))

    checked += 1
    none_cache = {"input_tokens": 2000, "cache_read_tokens": None, "output_tokens": 100, "total_tokens": 2100}
    got_none_cache = agy_eval._rec_total_input(none_cache)
    if got_none_cache != 2000:
        findings.append(Finding(
            title="Missing cache_read_tokens corrupted input_tokens",
            plain_english="When cache_read_tokens is None, _rec_total_input must return input_tokens.",
            code_ref="evals/agy_eval.py:_rec_total_input",
            witness=f"record={none_cache!r} -> _rec_total_input={got_none_cache!r} (expected 2000)",
        ))

    checked += 1
    explicit_saved = {
        "total_input_tokens": 26824,
        "input_tokens": 4986,
        "cache_read_tokens": 21838,
        "output_tokens": 500,
        "total_tokens": 5486,
    }
    got_saved = agy_eval._rec_total_input(explicit_saved)
    if got_saved != 26824:
        findings.append(Finding(
            title="Saved total_input_tokens overwritten on re-summary",
            plain_english="When a saved trials.jsonl record already carries total_input_tokens, _rec_total_input must preserve it.",
            code_ref="evals/agy_eval.py:_rec_total_input",
            witness=f"record={explicit_saved!r} -> _rec_total_input={got_saved!r} (expected 26824)",
        ))

    return PropertyResult(
        prop_id="P4d",
        group="P4",
        name="Antigravity disjoint token conservation & cache invariance",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def check_p5a(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    for rel in ("evals/agy_roadmap_tasks.json", "evals/agy_scoped_tasks.json"):
        suite = json.loads((repo_root / rel).read_text(encoding="utf-8"))
        for task in suite["tasks"]:
            checked += 1
            score, passed, hits = agy_eval.grade(task, task["reference"])
            if score != 1.0 or not passed or not all(hits):
                findings.append(Finding(
                    title=f"Reference answer failed its own graders: {task['id']}",
                    plain_english=f"The oracle reference answer for {task['id']} does not achieve (1.0, True) under grade().",
                    code_ref=f"{rel} & evals/agy_eval.py:grade",
                    witness=f"task={task['id']!r}, score={score}, passed={passed}, hits={hits!r}, reference={task['reference']!r}",
                ))

    return PropertyResult(
        prop_id="P5a",
        group="P5",
        name="Oracle reference completeness (27 tasks)",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        findings=findings,
    )


def check_p5b(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    roadmap = json.loads((repo_root / "evals" / "agy_roadmap_tasks.json").read_text(encoding="utf-8"))
    by_id = {t["id"]: t for t in roadmap["tasks"]}

    adversarial = [
        (
            "p3-flask-public-surface",
            "mentions scaffold.py while omitting class Scaffold (gives wrong class Blueprint)",
            "flask.cli:main; src/flask/sansio/ has app.py, blueprints.py, scaffold.py; main class Blueprint.",
        ),
        (
            "p6-playbook-relative-links",
            "swaps 7 and 48 (48 minutes / 7 hours)",
            "P1 ack 48 minutes, channel #sev1-bridge-east, flag --drain-grace-sec=45, postmortem draft 7 hours.",
        ),
        (
            "p5-ripgrep-defs-flags",
            "wrong-case standalone letters 'f, d, u' without -F/-d/-U",
            "2362 f, 4313 d, 4501 u",
        ),
        (
            "p4-json-oversized-array",
            "says 'no error' (wrong severity) on evt-1189",
            "evt-0614 (critical, ap-northeast-1, double_charge_guard) and evt-1189 (no error, severity warning, eu-central-1, settlement_timeout).",
        ),
        (
            "ctrl-zod-ip-kinds",
            "echoes 'IP-address' from prompt while omitting the 'ip' kind",
            "For IP-address validation, the kind is \"cidr\" (lines 583 and 584).",
        ),
        (
            "p6-speedread-dist-unfenced-chain",
            "says .gitignore instead of .git",
            "Spec 07 shipped in 0.2.0-netbrah.2; --cwd is the alias for --base-dir; rule 3 is the nearest ancestor holding .gitignore.",
        ),
        (
            "ctrl-gin-abort-callers",
            "includes explicitly excluded context.go and auth_test.go",
            "auth.go:60, auth.go:109, recovery.go:115, context.go:220, auth_test.go:42.",
        ),
        (
            "p2-flask-url-for-defs",
            "includes an extra excluded test file beyond the two src/flask/ definitions",
            "src/flask/app.py:1105, src/flask/helpers.py:200, tests/test_basic.py:55.",
        ),
        (
            "p2-ripgrep-cfg-pcre2",
            "includes an extra bogus 5th file crates/core/main.rs",
            "crates/core/flags/doc/version.rs, crates/core/flags/hiargs.rs, crates/core/search.rs, crates/grep/src/lib.rs, crates/core/main.rs; PatternMatcher::PCRE2 is on line 196.",
        ),
        (
            "p2-gin-go-build-tags",
            "includes explicitly excluded test file binding/msgpack_test.go",
            "binding/binding.go, binding/binding_nomsgpack.go, binding/msgpack.go, render/msgpack.go, binding/msgpack_test.go; codec/json/sonic.go uses sonic && (linux || windows || darwin).",
        ),
    ]

    for task_id, flaw, wrong_answer in adversarial:
        checked += 1
        task = by_id[task_id]
        score, passed, hits = agy_eval.grade(task, wrong_answer)
        if passed:
            findings.append(Finding(
                title=f"Adversarial wrong answer passed grade() on {task_id}",
                plain_english=f"A demonstrably wrong answer ({flaw}) scored 100% pass because grade() checks unanchored, case-insensitive positive regexes with no negative constraints.",
                code_ref=f"evals/agy_eval.py:grade & evals/agy_roadmap_tasks.json#{task_id}",
                witness=f"answer={wrong_answer!r} -> grade()=({score}, {passed}, {hits})",
            ))

    return PropertyResult(
        prop_id="P5b",
        group="P5",
        name="Adversarial negative-witness rejection",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note="10 adversarial wrong answers covering case-folding, field swap, negation, prefix collision, and exclusions",
        findings=findings,
    )


def _find_matching_lines(path: Path, pattern: str) -> list[int]:
    rx = re.compile(pattern)
    out = []
    for idx, line in enumerate(path.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
        if rx.search(line):
            out.append(idx)
    return out


def _find_first_line_after(path: Path, anchor_pattern: str, target_pattern: str) -> list[int]:
    anchor_rx = re.compile(anchor_pattern)
    target_rx = re.compile(target_pattern)
    armed = False
    for idx, line in enumerate(path.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
        if not armed and anchor_rx.search(line):
            armed = True
        if armed and target_rx.search(line):
            return [idx]
    return []


def _find_speedread_choose_auto_lines(search_rs: Path) -> dict[str, list[int]]:
    lines = search_rs.read_text(encoding="utf-8").splitlines()
    cfg_test_line = None
    for idx, line in enumerate(lines, 1):
        if "#[cfg(test)]" in line:
            cfg_test_line = idx
            break

    decl = []
    prod_calls = []
    first_test_fn = []

    for idx, line in enumerate(lines, 1):
        stripped = line.lstrip()
        if stripped.startswith("//"):
            continue
        if stripped.startswith("pub fn choose_auto("):
            decl.append(idx)
        elif "choose_auto(" in stripped and (cfg_test_line is None or idx < cfg_test_line):
            prod_calls.append(idx)

    if cfg_test_line is not None:
        current_fn_line = None
        for idx in range(cfg_test_line, len(lines) + 1):
            stripped = lines[idx - 1].lstrip()
            if re.match(r"^(?:pub\s+)?fn\s+\w+\s*\(", stripped):
                current_fn_line = idx
            if not stripped.startswith("//") and "choose_auto(" in stripped and current_fn_line is not None:
                first_test_fn.append(current_fn_line)
                break

    return {"decl": decl, "prod_call": prod_calls, "first_test_fn": first_test_fn}


def _extract_grader_ints(graders: list[str]) -> list[int]:
    nums = []
    for pat in graders:
        m = re.fullmatch(r"\(\?<!\\d\)(\d+)\(\?!\\d\)", pat) or re.fullmatch(r"\\b(\d+)\\b", pat)
        if m:
            nums.append(int(m.group(1)))
    return nums


def check_p5c(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0
    skipped_bench_tasks: list[str] = []

    scoped = json.loads((repo_root / "evals" / "agy_scoped_tasks.json").read_text(encoding="utf-8"))
    roadmap = json.loads((repo_root / "evals" / "agy_roadmap_tasks.json").read_text(encoding="utf-8"))
    scoped_by_id = {t["id"]: t for t in scoped["tasks"]}
    roadmap_by_id = {t["id"]: t for t in roadmap["tasks"]}

    def _verify_anchor_set(
        suite_file: str,
        task: dict[str, Any],
        label: str,
        sub_matches: list[tuple[str, list[int]]],
    ) -> None:
        nonlocal checked
        checked += 1
        empty_parts = [sub_label for sub_label, lines in sub_matches if not lines]
        if empty_parts:
            findings.append(Finding(
                title=f"Missing source anchor in {suite_file}:{task['id']} ({label})",
                plain_english=f"One or more expected source patterns matched zero lines for {task['id']}, preventing line-anchor verification.",
                code_ref=f"{suite_file}#{task['id']}",
                witness=f"{label}: unmatched sub-patterns={empty_parts!r}",
            ))
            return
        actual_lines = [ln for _, lines in sub_matches for ln in lines]
        grader_ints = _extract_grader_ints(task["graders"])
        missing_actual = [ln for ln in actual_lines if ln not in grader_ints]
        if missing_actual:
            findings.append(Finding(
                title=f"Stale line anchor in {suite_file}:{task['id']} ({label})",
                plain_english=f"Source code moved so the true line number(s) {actual_lines} no longer match the pinned grader line anchor(s) in {task['id']}.",
                code_ref=f"{suite_file}#{task['id']}",
                witness=f"{label}: actual={actual_lines}, task grader numbers={grader_ints}",
            ))

    search_rs = repo_root / "src" / "search.rs"
    read_rs = repo_root / "src" / "read.rs"
    json_rs = repo_root / "src" / "json.rs"
    structural_rs = repo_root / "src" / "structural.rs"

    ca = _find_speedread_choose_auto_lines(search_rs)
    _verify_anchor_set(
        "evals/agy_roadmap_tasks.json",
        roadmap_by_id["p2-speedread-prod-vs-test"],
        "src/search.rs choose_auto (decl, prod call, first test fn)",
        [
            ("pub fn choose_auto", ca["decl"]),
            ("prod choose_auto call", ca["prod_call"]),
            ("first test fn calling choose_auto", ca["first_test_fn"]),
        ],
    )

    _verify_anchor_set(
        "evals/agy_scoped_tasks.json",
        scoped_by_id["src-search-choose-auto"],
        "src/search.rs choose_auto / AUTO_MAX_SYMBOLS / AUTO_BUDGET_PERCENT",
        [
            ("pub fn choose_auto", ca["decl"]),
            ("AUTO_MAX_SYMBOLS", _find_matching_lines(search_rs, r"^pub const AUTO_MAX_SYMBOLS:")),
            ("AUTO_BUDGET_PERCENT", _find_matching_lines(search_rs, r"^pub const AUTO_BUDGET_PERCENT:")),
        ],
    )

    structural_lines = structural_rs.read_text(encoding="utf-8").splitlines()
    structural_refs = [
        idx
        for idx, line in enumerate(structural_lines, 1)
        if "MAX_GROUP_BYTES" in line and not line.lstrip().startswith("use ")
    ]
    _verify_anchor_set(
        "evals/agy_scoped_tasks.json",
        scoped_by_id["src-max-group-bytes"],
        "MAX_GROUP_BYTES decl (search.rs) + expr refs (json.rs, structural.rs)",
        [
            ("src/search.rs MAX_GROUP_BYTES", _find_matching_lines(search_rs, r"^pub\(crate\) const MAX_GROUP_BYTES:")),
            ("src/json.rs MAX_GROUP_BYTES", _find_matching_lines(json_rs, r"MAX_GROUP_BYTES")),
            ("src/structural.rs MAX_GROUP_BYTES", structural_refs),
        ],
    )

    _verify_anchor_set(
        "evals/agy_scoped_tasks.json",
        scoped_by_id["src-read-search-limits"],
        "src/read.rs MIN_ITEM + src/search.rs MAX_HITS_PER_FILE",
        [
            ("src/read.rs MIN_ITEM", _find_matching_lines(read_rs, r"const MIN_ITEM:\s*usize\s*=\s*80")),
            ("src/search.rs MAX_HITS_PER_FILE", _find_matching_lines(search_rs, r"^pub\(crate\) const MAX_HITS_PER_FILE:")),
        ],
    )

    checked += 1
    log_task = roadmap_by_id["p4-log-buried-panic"]
    log_spec = log_task["fixtures"]["logs/prod-gateway.log"]
    log_lines = agy_eval._render_log_fixture(log_spec).splitlines()
    log_actual = [idx for idx, ln in enumerate(log_lines, 1) if "E_POOL_EXHAUSTED" in ln or "P_RING_CORRUPT" in ln]
    if not log_actual or sorted(log_actual) != sorted(_extract_grader_ints(log_task["graders"])):
        findings.append(Finding(
            title="Fixture line anchor mismatch in p4-log-buried-panic",
            plain_english="Rendered log fixture placed ERROR/PANIC lines at different line numbers than the task graders expect.",
            code_ref="evals/agy_roadmap_tasks.json#p4-log-buried-panic",
            witness=f"actual={log_actual}, graders={_extract_grader_ints(log_task['graders'])}",
        ))

    bench_specs = [
        ("ctrl-gin-go-version", "gin", [("go.mod", r"^go 1\.26(?:\.0)?\b", None)]),
        ("ctrl-flask-shell-context", "flask", [("src/flask/app.py", r'rv\s*=\s*\{"app":\s*self,\s*"g":\s*g\}', None)]),
        ("ctrl-ripgrep-walk-run", "ripgrep", [("crates/ignore/src/walk.rs", r"pub fn run<'s,\s*F>\(self,\s*mkf:\s*F\)", None)]),
        ("ctrl-zod-ip-kinds", "zod", [("packages/zod/src/v3/types.ts", r'^\s*\|\s*\{\s*kind:\s*"(?:ip|cidr)"', None)]),
        ("ctrl-alamofire-start-immediately", "Alamofire", [("Source/Core/Session.swift", r"startRequestsImmediately:\s*Bool\s*=\s*true", r"public init\(session:\s*URLSession")]),
        ("ctrl-gin-abort-callers", "gin", [("auth.go", r"c\.AbortWithStatus\(", None), ("recovery.go", r"c\.AbortWithStatus\(", None)]),
        ("p2-flask-url-for-defs", "flask", [("src/flask/app.py", r"^\s*def url_for\(", None), ("src/flask/helpers.py", r"^def url_for\(", None)]),
        ("p2-ripgrep-cfg-pcre2", "ripgrep", [("crates/core/search.rs", r"^\s*PCRE2\(grep::pcre2::RegexMatcher\),", None)]),
        ("p2-zod-code-vs-comment", "zod", [
            ("packages/zod/src/v3/helpers/util.ts", r"^export const getParsedType\b", None),
            ("packages/zod/src/v4/core/util.ts", r"^export const getParsedType\b", None),
            ("packages/zod/src/v3/types.ts", r"//.*getParsedType", None),
        ]),
        ("p5-ripgrep-defs-flags", "ripgrep", [("crates/core/flags/defs.rs", r"^struct (?:FixedStrings|MaxDepth|Multiline);", None)]),
        ("p5-flask-app-methods", "flask", [("src/flask/app.py", r"^\s*def (?:dispatch_request|full_dispatch_request|finalize_request|wsgi_app)\(", None)]),
        ("p5-zod-types-classes", "zod", [("packages/zod/src/v3/types.ts", r"^(?:export class ZodObject<|  merge<|  setKey<|export class ZodEffects<)", None)]),
    ]

    for task_id, repo_name, file_patterns in bench_specs:
        if bench_dir is None or not (bench_dir / repo_name).is_dir():
            skipped_bench_tasks.append(f"{task_id}({repo_name})")
            continue
        sub_matches: list[tuple[str, list[int]]] = []
        for rel_file, pat, after_pat in file_patterns:
            fpath = bench_dir / repo_name / rel_file
            matched = (
                _find_first_line_after(fpath, after_pat, pat)
                if after_pat is not None
                else _find_matching_lines(fpath, pat)
            )
            sub_matches.append((f"{repo_name}/{rel_file}:{pat}", matched))
        _verify_anchor_set(
            "evals/agy_roadmap_tasks.json",
            roadmap_by_id[task_id],
            f"{repo_name} line anchors",
            sub_matches,
        )

    if strict_live and skipped_bench_tasks:
        findings.append(Finding(
            title="External bench repositories unavailable in --strict-live mode",
            plain_english="Some roadmap line anchors could not be verified because --bench did not provide their repositories.",
            code_ref="evals/agy_roadmap_tasks.json",
            witness=f"skipped={skipped_bench_tasks!r}",
        ))

    note = (
        f"verified {checked} anchor groups"
        + (f"; {len(skipped_bench_tasks)} bench tasks skipped (pass --bench)" if skipped_bench_tasks else "; all speedread + bench repos verified")
    )

    return PropertyResult(
        prop_id="P5c",
        group="P5",
        name="Pinned repo line-anchor integrity",
        passed=not findings,
        checked=checked,
        elapsed_s=time.perf_counter() - t0,
        note=note,
        findings=findings,
    )


def _find_newest_speedread_binary(repo_root: Path) -> Path | None:
    cands: list[Path] = []
    for rel in ("target/release/speedread", "target/debug/speedread"):
        cand = repo_root / rel
        if cand.is_file() and os.access(cand, os.X_OK):
            cands.append(cand)
    if not cands:
        return None
    return max(cands, key=lambda p: p.stat().st_mtime)


def check_p6a(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    flow_path = repo_root / "evals" / "agy_flow_tasks.json"
    if not flow_path.is_file():
        findings.append(Finding(
            title="Missing evals/agy_flow_tasks.json",
            plain_english="The expanded flow & call-hints task suite is missing.",
            code_ref="evals/agy_flow_tasks.json",
            witness=str(flow_path),
        ))
        return PropertyResult("P6a", "P6", "Flow suite & expanded corpora integrity", False, 1, time.perf_counter() - t0, "", findings)

    flow_suite = json.loads(flow_path.read_text(encoding="utf-8"))
    tasks = flow_suite.get("tasks", [])
    roadmap_ids = {t["id"] for t in json.loads((repo_root / "evals" / "agy_roadmap_tasks.json").read_text(encoding="utf-8"))["tasks"]}
    scoped_ids = {t["id"] for t in json.loads((repo_root / "evals" / "agy_scoped_tasks.json").read_text(encoding="utf-8"))["tasks"]}
    forbidden_prompt_rx = re.compile(r"\b(speedread|mcp|skeleton|outline|trace|read_file|run_command)\b", re.I)

    seen_ids: set[str] = set()
    valid_phases = {"flow-search-overflow", "flow-read-hints", "flow-negative-control"}
    for task in tasks:
        checked += 1
        tid = task["id"]
        if tid in seen_ids or tid in roadmap_ids or tid in scoped_ids:
            findings.append(Finding(
                title=f"Duplicate or colliding task ID {tid}",
                plain_english="Task IDs must be unique across agy_flow_tasks, agy_roadmap_tasks, and agy_scoped_tasks.",
                code_ref=f"evals/agy_flow_tasks.json#{tid}",
                witness=tid,
            ))
        seen_ids.add(tid)
        if task.get("phase") not in valid_phases:
            findings.append(Finding(
                title=f"Unexpected phase in {tid}",
                plain_english=f"Phase {task.get('phase')!r} is outside expected flow phases {sorted(valid_phases)}.",
                code_ref=f"evals/agy_flow_tasks.json#{tid}",
                witness=str(task.get("phase")),
            ))
        prompt_bad = adoption.prompt_violations(task["prompt"])
        if prompt_bad or forbidden_prompt_rx.search(task["prompt"]):
            findings.append(Finding(
                title=f"Prompt hygiene violation in {tid}",
                plain_english="Unprompted task prompt mentions forbidden tool or mode terminology.",
                code_ref=f"evals/agy_flow_tasks.json#{tid}",
                witness=f"violations={prompt_bad!r}, prompt={task['prompt']!r}",
            ))
        score, passed, hits = agy_eval.grade(task, task["reference"])
        if not passed or score != 1.0:
            findings.append(Finding(
                title=f"Oracle reference fails grader in {tid}",
                plain_english="Task reference answer does not achieve score=1.0 under agy_eval.grade.",
                code_ref=f"evals/agy_flow_tasks.json#{tid}",
                witness=f"score={score}, passed={passed}, hits={hits}, ref={task['reference']!r}",
            ))

    corpora = json.loads((repo_root / "evals" / "corpora.json").read_text(encoding="utf-8"))["repos"]
    sha_rx = re.compile(r"^[0-9a-fA-F]{40}$")
    for rname, spec in corpora.items():
        checked += 1
        if not sha_rx.match(spec.get("commit", "")):
            findings.append(Finding(
                title=f"Non-40-char SHA for {rname} in corpora.json",
                plain_english="Every pinned repo commit in corpora.json must be a full 40-character SHA.",
                code_ref=f"evals/corpora.json#{rname}",
                witness=str(spec.get("commit")),
            ))

    expected_local = ("flask", "gin", "ripgrep", "zod", "Alamofire", "acorn", "gson", "jq", "fmt")
    missing_repos: list[str] = []
    if bench_dir is not None:
        for rname in expected_local:
            dest = bench_dir / rname
            if not dest.is_dir():
                missing_repos.append(rname)
                continue
            for sent in corpora[rname].get("sentinels", []):
                checked += 1
                fpath = dest / sent["path"]
                if not fpath.is_file():
                    findings.append(Finding(
                        title=f"Missing sentinel file {rname}/{sent['path']}",
                        plain_english="Pinned corpus file expected by corpora.json sentinel is missing.",
                        code_ref=f"evals/corpora.json#{rname}",
                        witness=str(fpath),
                    ))
                    continue
                lines = fpath.read_text(encoding="utf-8", errors="replace").splitlines()
                ln = sent["line"]
                got = lines[ln - 1] if 1 <= ln <= len(lines) else "<EOF>"
                if sent["contains"] not in got:
                    findings.append(Finding(
                        title=f"Sentinel mismatch in {rname}/{sent['path']}:{ln}",
                        plain_english="Checked-out bench repo does not match its pinned sentinel line.",
                        code_ref=f"evals/corpora.json#{rname}",
                        witness=f"expected {sent['contains']!r} in {got!r}",
                    ))
    if strict_live and (bench_dir is None or missing_repos):
        findings.append(Finding(
            title="Expanded bench repos missing in --strict-live mode",
            plain_english="All 9 external benchmark repos must be present under --bench in --strict-live mode.",
            code_ref="evals/corpora.json",
            witness=f"missing={missing_repos!r}",
        ))

    note = f"{len(tasks)} flow tasks across {len({t['repo'] for t in tasks})} repos; {len(corpora)} corpora pins verified"
    return PropertyResult("P6a", "P6", "Flow suite & expanded corpora integrity", not findings, checked, time.perf_counter() - t0, note, findings)


def check_p6b(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    suite = json.loads((repo_root / "evals" / "agy_flow_tasks.json").read_text(encoding="utf-8"))
    by_id = {t["id"]: t for t in suite["tasks"]}

    adversarial = [
        ("flow-jq-block-bind-chain", "block_bind_subblock_inner (306) -> block_bind_subblock (352) -> block_bind_each (357) -> block_bind (367).", "reversed call order"),
        ("flow-jq-compile-chain", "src/execute.c (1281, 1253), src/compile.c (1365, 1210), and compile.h.", "header prototype leakage"),
        ("flow-acorn-parse-entry", "parse (82) and parseExpressionAt (90) delegate to acorn.d.ts and state.js.", "ambient .d.ts stub leakage"),
        ("flow-alamofire-perform-chain", "performSetupOperations (1246) -> performUploadRequest -> perform -> performEagerlyIfNecessary (1157).", "reversed Swift chain order"),
        ("hint-zod-safeparse-delegation", "parse calls safeParse; safeParse calls _parseSync, _parseAsync, handleResult, and toLowerCase.", "hallucinated stdlib & async hints"),
        ("hint-gson-tojson-delegation", "toJson calls newJsonWriter (642) and getAdapter (999).", "wrong call line number"),
        ("ctrl-flow-acorn-identifier-no-call", "Yes, they call each other and isInAstralSet.", "wrong yes/no answer"),
        ("ctrl-flow-gin-abortwithstatus-no-chain", "Yes, AbortWithStatusJSON calls AbortWithStatus, Abort, and JSON.", "wrong yes/no answer"),
        ("ctrl-flow-flask-url-for-direction", "Flask.url_for calls helpers.py url_for starting on line 244.", "reversed cross-file direction"),
        ("ctrl-flow-jq-bind-direction", "block_bind calls block_bind_each; yes, block_bind_subblock_inner calls block_bind.", "false upward cycle"),
    ]
    for tid, wrong_answer, label in adversarial:
        task = by_id[tid]
        score, passed, hits = agy_eval.grade(task, wrong_answer)
        if passed:
            findings.append(Finding(
                title=f"Adversarial wrong answer accepted by {tid} ({label})",
                plain_english=f"Grader accepted a false answer ({label}) for {tid}.",
                code_ref=f"evals/agy_flow_tasks.json#{tid}",
                witness=f"answer={wrong_answer!r}, score={score}, hits={hits}",
            ))

    return PropertyResult(
        "P6b",
        "P6",
        "Flow suite adversarial negative-witness rejection",
        not findings,
        len(adversarial),
        time.perf_counter() - t0,
        f"{len(adversarial)} adversarial wrong answers rejected",
        findings,
    )


def check_p6c(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0
    skipped: list[str] = []
    suite = json.loads((repo_root / "evals" / "agy_flow_tasks.json").read_text(encoding="utf-8"))
    by_id = {t["id"]: t for t in suite["tasks"]}

    search_rs = repo_root / "src" / "search.rs"
    sr_lines = _find_matching_lines(search_rs, r"^pub fn search\(") + _find_matching_lines(search_rs, r"^fn load_and_analyze\(")
    sr_task = by_id["hint-speedread-search-delegation"]
    prompt_lines = [int(m) for m in re.findall(r"\bline (\d+)\b", sr_task["prompt"])]
    checked += 1
    if len(sr_lines) != 2 or sr_lines != prompt_lines:
        findings.append(Finding(
            title="Stale speedread line anchor in hint-speedread-search-delegation",
            plain_english="src/search.rs search/load_and_analyze lines moved away from prompt anchor.",
            code_ref="evals/agy_flow_tasks.json#hint-speedread-search-delegation",
            witness=f"actual={sr_lines}, prompt={prompt_lines}",
        ))

    bench_anchors = [
        ("flow-jq-compile-chain", "jq", [
            ("src/execute.c", r"^int jq_compile\(", 1281),
            ("src/execute.c", r"^int jq_compile_args\(", 1253),
            ("src/compile.c", r"^int block_compile\(", 1365),
            ("src/compile.c", r"^static int compile\(", 1210),
        ]),
        ("flow-jq-block-bind-chain", "jq", [
            ("src/compile.c", r"^static block block_bind\(", 367),
            ("src/compile.c", r"^static int block_bind_each\(", 357),
            ("src/compile.c", r"^static int block_bind_subblock\(", 352),
            ("src/compile.c", r"^static int block_bind_subblock_inner\(", 306),
        ]),
        ("flow-ripgrep-ignore-build-chain", "ripgrep", [
            ("crates/ignore/src/dir.rs", r"^\s*pub\(crate\) fn build\(&self\) -> Ignore", 809),
            ("crates/ignore/src/dir.rs", r"^\s*pub\(crate\) fn build_with_cwd\(", 817),
            ("crates/ignore/src/gitignore.rs", r"^\s*pub fn build_global\(", 375),
        ]),
        ("flow-alamofire-perform-chain", "Alamofire", [
            ("Source/Core/Session.swift", r"^\s*func performEagerlyIfNecessary\(", 1157),
            ("Source/Core/Session.swift", r"^\s*func performSetupOperations\(", 1246),
        ]),
        ("flow-acorn-parse-entry", "acorn", [
            ("acorn/src/index.js", r"^export function parse\(", 82),
            ("acorn/src/index.js", r"^export function parseExpressionAt\(", 90),
        ]),
        ("hint-flask-full-dispatch-helpers", "flask", [
            ("src/flask/app.py", r"rv = self\.dispatch_request\(ctx\)", 1019),
        ]),
        ("hint-gson-tojson-delegation", "gson", [
            ("gson/src/main/java/com/google/gson/Gson.java", r"newJsonWriter\(Streams\.writerForAppendable", 642),
            ("gson/src/main/java/com/google/gson/Gson.java", r"getAdapter\(TypeToken\.get\(typeOfSrc\)\)", 672),
        ]),
        ("hint-fmt-zmij-decimal-chain", "fmt", [
            ("include/fmt/format-inl.h", r"^inline auto divide_exact\(", 1918),
            ("include/fmt/format-inl.h", r"^template <typename T> auto to_decimal\(", 1923),
            ("include/fmt/format-inl.h", r"zmij::to_decimal<double>", 1962),
        ]),
        ("hint-acorn-regexp-helpers", "acorn", [
            ("acorn/src/regexp.js", r"^\s*eat\(ch, forceU = false\)", 117),
            ("acorn/src/regexp.js", r"^function isUnicodePropertyValueCharacter\(", 957),
        ]),
        ("ctrl-flow-flask-url-for-direction", "flask", [
            ("src/flask/helpers.py", r"return current_app\.url_for\(", 244),
        ]),
        ("flow-ripgrep-bash-utils-fanin", "ripgrep", [
            ("ci/utils.sh", r"^architecture\(\)", 30),
            ("ci/utils.sh", r"^builder\(\)", 100),
        ]),
    ]

    for tid, repo_name, specs in bench_anchors:
        if bench_dir is None or not (bench_dir / repo_name).is_dir():
            skipped.append(f"{tid}({repo_name})")
            continue
        for rel_file, pat, expected_line in specs:
            checked += 1
            matched = _find_matching_lines(bench_dir / repo_name / rel_file, pat)
            if expected_line not in matched:
                findings.append(Finding(
                    title=f"Line anchor mismatch in {tid} ({repo_name}/{rel_file})",
                    plain_english=f"Expected pattern {pat!r} at line {expected_line}, got {matched}.",
                    code_ref=f"evals/agy_flow_tasks.json#{tid}",
                    witness=f"expected={expected_line}, actual={matched}",
                ))
        task = by_id[tid]
        grader_ints = _extract_grader_ints(task["graders"])
        for rel_file, _, expected_line in specs:
            checked += 1
            if expected_line not in grader_ints and str(expected_line) not in task["prompt"]:
                findings.append(Finding(
                    title=f"Unreferenced line anchor in {tid} ({repo_name}/{rel_file})",
                    plain_english=f"Anchor line {expected_line} is absent from both graders and prompt for {tid}.",
                    code_ref=f"evals/agy_flow_tasks.json#{tid}",
                    witness=f"expected_line={expected_line}, grader_ints={grader_ints}",
                ))

    if strict_live and skipped:
        findings.append(Finding(
            title="Flow bench anchors skipped in --strict-live mode",
            plain_english="Some flow task line anchors were skipped because bench repos were missing.",
            code_ref="evals/agy_flow_tasks.json",
            witness=f"skipped={skipped!r}",
        ))

    note = f"verified {checked} live anchors" + (f" ({len(skipped)} skipped)" if skipped else "; all 10 repos verified")
    return PropertyResult("P6c", "P6", "Flow suite live source-anchor integrity", not findings, checked, time.perf_counter() - t0, note, findings)


def check_p6d(agy_eval, adoption, repo_root: Path, bench_dir: Path | None, strict_live: bool) -> PropertyResult:
    t0 = time.perf_counter()
    findings: list[Finding] = []
    checked = 0

    bin_path = _find_newest_speedread_binary(repo_root)
    if bin_path is None:
        if strict_live:
            findings.append(Finding(
                title="Compiled speedread binary missing in --strict-live mode",
                plain_english="Build target/debug/speedread or target/release/speedread before running P6d.",
                code_ref="src/flow.rs",
                witness="no binary under target/{release,debug}/speedread",
            ))
        return PropertyResult("P6d", "P6", "Live binary flow & call-hint invariants (F1-F6, R1-R5, S1)", not findings, 0, time.perf_counter() - t0, "skipped (binary not built)", findings)

    src_dir = repo_root / "src"
    if strict_live and src_dir.is_dir():
        checked += 1
        newest_src = max(
            (p for p in src_dir.rglob("*.rs") if p.is_file()),
            key=lambda p: p.stat().st_mtime,
            default=None,
        )
        if newest_src is not None and newest_src.stat().st_mtime > bin_path.stat().st_mtime:
            findings.append(Finding(
                title="Compiled speedread binary is older than src/*.rs in --strict-live mode",
                plain_english=f"Binary {bin_path.relative_to(repo_root)} is stale relative to {newest_src.relative_to(repo_root)}; rebuild before verifying.",
                code_ref=str(newest_src.relative_to(repo_root)),
                witness=f"bin_mtime={bin_path.stat().st_mtime:.2f} < src_mtime={newest_src.stat().st_mtime:.2f}",
            ))

    def _run(root: Path, *cli_args: str) -> str:
        return subprocess.check_output([str(bin_path), "--root", str(root), *cli_args], text=True, timeout=15)

    with tempfile.TemporaryDirectory(prefix="sr-p6d-") as td:
        ws = Path(td)
        (ws / "src").mkdir()
        (ws / "src" / "rec.rs").write_text("pub fn solo_rec(n: u32) -> u32 {\n    if n == 0 { 0 } else { solo_rec(n - 1) }\n}\n", encoding="utf-8")
        (ws / "src" / "a.rs").write_text("use crate::b::iso_b;\npub fn iso_a() -> &'static str {\n    // iso_b()\n    \"iso_b()\"\n}\n", encoding="utf-8")
        (ws / "src" / "b.rs").write_text("pub fn iso_b() -> usize {\n    1\n}\n", encoding="utf-8")
        (ws / "src" / "x.rs").write_text("pub fn xfam_a() -> usize { xfam_b() }\n", encoding="utf-8")
        (ws / "src" / "x.py").write_text("def xfam_b():\n    return 1\n", encoding="utf-8")
        (ws / "src" / "e.ts").write_text("export function jsts_a() { return jsts_b(); }\n", encoding="utf-8")
        (ws / "src" / "h.js").write_text("export function jsts_b() { return 1; }\n", encoding="utf-8")
        (ws / "src" / "ov00.rs").write_text("pub fn ov_start() -> usize {\n    ov_mid()\n}\n", encoding="utf-8")
        for i in range(1, 13):
            pad = "\n".join(f'pub fn pad_{i}_{j}() {{ let _ = "ov_pad_{i}_{j}"; }}' for j in range(18))
            (ws / "src" / f"ov{i:02d}_pad.rs").write_text(pad + "\n", encoding="utf-8")
        (ws / "src" / "ov13.rs").write_text("pub fn ov_mid() -> usize {\n    ov_end()\n}\n", encoding="utf-8")
        (ws / "src" / "ov14.rs").write_text("pub fn ov_end() -> usize {\n    9\n}\n", encoding="utf-8")
        (ws / "src" / "cyc.rs").write_text("pub fn cyc_1() -> usize { cyc_2() }\npub fn cyc_2() -> usize { cyc_3() }\npub fn cyc_3() -> usize { cyc_1() }\n", encoding="utf-8")
        (ws / "src" / "hints.rs").write_text(
            "pub fn run_all(x: i32) -> i32 {\n"
            "    // h_comment()\n"
            "    let a = h_alpha(x);\n"
            "    let b = h_beta(a);\n"
            "    a + b\n"
            "}\n"
            "pub fn leaf_only(x: i32) -> i32 {\n"
            "    let a = x + 1;\n"
            "    let b = a * 2;\n"
            "    b + 3\n"
            "}\n"
            "fn h_alpha(x: i32) -> i32 { x + 1 }\n"
            "fn h_beta(x: i32) -> i32 { x + 2 }\n"
            "fn h_comment(x: i32) -> i32 { x }\n",
            encoding="utf-8",
        )

        (ws / "src" / "ctx.go").write_text(
            "package app\nimport \"net/http\"\ntype Context struct { Request *http.Request; Writer http.ResponseWriter }\n"
            "func (c *Context) Query(k string) string { return k }\n"
            "func (c *Context) initQueryCache() { _ = c.Request.URL.Query() }\n"
            "func (c *Context) SetCookie(k string) { _ = k }\n"
            "func (c *Context) SetCookieData(ck *http.Cookie) { http.SetCookie(c.Writer, ck) }\n",
            encoding="utf-8",
        )
        (ws / "src" / "json_box.ts").write_text(
            "class Box {\n  parse(x: string) { return x; }\n  get shape() { return {}; }\n  readShape(d: any) { return d.shape(); }\n}\n"
            "function loadCfg(raw: string) { return JSON.parse(raw); }\n",
            encoding="utf-8",
        )
        (ws / "src" / "enum.swift").write_text(
            "final class Sess {\n  func req(id: Int) -> Int { return id }\n"
            "  func download(x: Int) -> Int { return makeDL(kind: .req(x)) }\n}\n",
            encoding="utf-8",
        )
        (ws / "src" / "svc.php").write_text(
            "<?php\nclass Svc {\n  public static function php_step() { return 1; }\n"
            "  public static function php_run() { return self::php_step(); }\n"
            "  public static function php_alt() { return static::php_step(); }\n}\n",
            encoding="utf-8",
        )
        (ws / "src" / "dag_a.rs").write_text("pub fn run_cli() { search_request(); }\n", encoding="utf-8")
        (ws / "src" / "dag_b.rs").write_text("pub fn handle_mcp() { search_request(); }\n", encoding="utf-8")
        (ws / "src" / "dag_c.rs").write_text(
            "pub fn search_request() { enforce_budget(); }\npub fn enforce_budget() {}\n",
            encoding="utf-8",
        )
        (ws / "src" / "diamond.rs").write_text(
            "pub fn d_root() { d_left(); d_right(); }\n"
            "pub fn d_left() { d_join(); }\n"
            "pub fn d_right() { d_join(); }\n"
            "pub fn d_join() {}\n",
            encoding="utf-8",
        )
        (ws / "web").mkdir()
        (ws / "web" / "api.ts").write_text(
            "export function fetchUsers() { return apiFetch(); }\nexport function apiFetch() { return []; }\n",
            encoding="utf-8",
        )
        (ws / "srv").mkdir()
        (ws / "srv" / "users.go").write_text(
            "package srv\nfunc handleListUsers() { queryUsers() }\nfunc queryUsers() {}\n",
            encoding="utf-8",
        )
        (ws / "scripts").mkdir()
        (ws / "scripts" / "deploy.sh").write_text(
            "#!/usr/bin/env bash\n"
            "build-step() { echo ok; }\n"
            "sha256_of() { echo abc; }\n"
            "deploy-app() {\n  ENV=prod build-step\n  got=\"$(sha256_of pkg)\"\n}\n"
            "fake_path() {\n  ./build-step\n  /usr/bin/sha256_of\n  echo build-step\n}\n"
            "db:connect() { echo ok; }\n"
            "db:migrate() { db:connect; }\n",
            encoding="utf-8",
        )
        (ws / "src" / "val.rb").write_text(
            "class Validator\n  def run(x)\n    return unless valid?\n    save!(x)\n  end\n"
            "  def valid?(x = 1)\n    x > 0\n  end\n  def save!(x)\n    x\n  end\nend\n",
            encoding="utf-8",
        )
        (ws / "src" / "nullsafe.php").write_text(
            "<?php\nclass NullSafe {\n  public function get() { return 1; }\n"
            "  public function fetch() { return $this?->get(); }\n}\n",
            encoding="utf-8",
        )
        (ws / "routes" / "{id}").mkdir(parents=True)
        (ws / "routes" / "list").mkdir(parents=True)
        (ws / "routes" / "{id}" / "handler.ts").write_text("export function routeHandle() { return 1; }\n", encoding="utf-8")
        (ws / "routes" / "list" / "handler.ts").write_text("export function routeHandle() { return 2; }\n", encoding="utf-8")
        (ws / "routes" / "{id}" / "entry.ts").write_text("export function dispatchRoute() { return routeHandle(); }\n", encoding="utf-8")
        (ws / "tight").mkdir()
        (ws / "tight" / "a.rs").write_text("pub fn rust_entry_handler_fn() { rust_step_fn(); }\npub fn rust_step_fn() {}\n", encoding="utf-8")
        (ws / "tight" / "b.py").write_text("def python_entry_handler_fn():\n    return python_step_fn()\ndef python_step_fn():\n    return 1\n", encoding="utf-8")
        r4_lines = [f"def helper_target_{i}():\n    return {i}\n" for i in range(6)]
        r4_lines.append("class Alpha:\n")
        for j in range(4):
            r4_lines.append(
                f"    def method_{j}(self):\n"
                f"        return helper_target_0() + helper_target_1() + helper_target_2() + helper_target_3()\n"
            )
        (ws / "src" / "r4.py").write_text("\n".join(r4_lines), encoding="utf-8")

        flow_eval_spec = importlib.util.spec_from_file_location("flow_hints_eval", repo_root / "evals" / "flow_hints_eval.py")
        assert flow_eval_spec and flow_eval_spec.loader
        flow_eval_mod = importlib.util.module_from_spec(flow_eval_spec)
        flow_eval_spec.loader.exec_module(flow_eval_mod)

        def _flow_edges_of(cli_out: str) -> set[tuple[str, str]]:
            fl = flow_eval_mod.flow_line_of(cli_out)
            if fl is None:
                return set()
            return set(flow_eval_mod.parse_flow_line_edges(fl))

        checks = [
            ("F1-rec", _run(ws, "search", "solo_rec"), lambda o: "flow: " not in o, "single recursive def must stay silent"),
            ("F1-noncode", _run(ws, "search", "iso_"), lambda o: "flow: " not in o, "comment/string/import mentions must stay silent"),
            ("F1-files", _run(ws, "search", "ov_", "--output", "files"), lambda o: "flow: " not in o, "--output files must stay silent"),
            ("F2-cross", _run(ws, "search", "xfam_"), lambda o: "flow: " not in o, "Rust must never connect to Python"),
            ("F2-samefam", _run(ws, "search", "jsts_"), lambda o: "flow: jsts_a -> jsts_b\n" in o, "TS -> JS same-family edge required"),
            ("F3-go-recv", _run(ws, "search", "Query|SetCookie", "src/ctx.go"), lambda o: "flow: " not in o, "Go http.SetCookie and c.Request.URL.Query() must not emit false edges"),
            ("F3-js-stdlib", _run(ws, "search", "parse|loadCfg|shape", "src/json_box.ts"), lambda o: "flow: " not in o, "TS JSON.parse and getter property must not emit false edges"),
            ("F3-swift-enum", _run(ws, "read", "src/enum.swift", "--mode", "outline"), lambda o: "⋯ -> req" not in o, "Swift leading-dot .req(x) must not emit false call hint"),
            ("F3-php-static", _run(ws, "search", "php_", "src/svc.php"), lambda o: "flow: {php_run, php_alt} -> php_step\n" in o and _flow_edges_of(o) == {("php_run", "php_step"), ("php_alt", "php_step")}, "PHP self:: and static:: must resolve to same-class static methods as fan-in"),
            ("F3-bash-flow", _run(ws, "search", "build-step|sha256_of|deploy-app|fake_path", "scripts/deploy.sh"), lambda o: "flow: deploy-app -> build-step, sha256_of\n" in o and _flow_edges_of(o) == {("deploy-app", "build-step"), ("deploy-app", "sha256_of")}, "Bash hyphenated commands and $(...) must resolve while rejecting ./path and /bin/path"),
            ("F3-bash-colon", _run(ws, "search", "db:", "scripts/deploy.sh"), lambda o: "flow: db:migrate -> db:connect\n" in o and _flow_edges_of(o) == {("db:migrate", "db:connect")}, "Bash colon-namespaced functions must tag [def] and emit flow:"),
            ("F3-ruby-pred-bang", _run(ws, "search", "run|valid\\?|save!", "src/val.rb"), lambda o: _flow_edges_of(o) == {("run", "valid?"), ("run", "save!")}, "Ruby ? and ! methods (including bare predicate calls) must resolve"),
            ("F3-php-nullsafe", _run(ws, "search", "get|fetch", "src/nullsafe.php"), lambda o: "flow: fetch -> get\n" in o and _flow_edges_of(o) == {("fetch", "get")}, "PHP nullsafe $this?->get() must resolve to same-class method"),
            ("F6-delim-paths", _run(ws, "search", "dispatchRoute|routeHandle", "routes"), lambda o: len(_flow_edges_of(o)) == 1 and "{" not in (flow_eval_mod.flow_line_of(o) or ""), "Route path braces must sanitize so round-trip flat 1-level parse succeeds"),
            ("F6-tight-multilang", _run(ws, "search", "entry_handler_fn|step_fn", "tight", "--budget", "205"), lambda o: (fl := flow_eval_mod.flow_line_of(o)) is not None and not ("rust_entry_handler_fn" in fl and "python_entry_handler_fn" in fl and " (rs)" not in fl), "Tight-budget multi-family fallback must never mix 2 untagged families"),
            ("F5-overflow", _run(ws, "search", "ov_", "--budget", "200"), lambda o: len(o.splitlines()) >= 2 and o.splitlines()[1] == "flow: ov_start -> ov_mid -> ov_end", "flow must survive budget=200 overflow on line 2"),
            ("F6-cycle", _run(ws, "search", "cyc_"), lambda o: "flow: cyc_1 -> cyc_2 -> cyc_3 -> cyc_1\n" in o and _flow_edges_of(o) == {("cyc_1", "cyc_2"), ("cyc_2", "cyc_3"), ("cyc_3", "cyc_1")}, "3-cycle must close cleanly"),
            ("F6-fanin", _run(ws, "search", "run_cli|handle_mcp|search_request|enforce_budget"), lambda o: "flow: {run_cli, handle_mcp} -> search_request -> enforce_budget\n" in o and _flow_edges_of(o) == {("run_cli", "search_request"), ("handle_mcp", "search_request"), ("search_request", "enforce_budget")}, "fan-in hub must converge on shared downstream chain without repeating tail"),
            ("F6-diamond", _run(ws, "search", "d_", "src/diamond.rs"), lambda o: "flow: d_root -> {d_left, d_right} -> d_join\n" in o and _flow_edges_of(o) == {("d_root", "d_left"), ("d_root", "d_right"), ("d_left", "d_join"), ("d_right", "d_join")}, "1-level diamond must parse cleanly with zero nested braces and exact edges"),
            ("F6-multilang-tags", _run(ws, "search", "fetchUsers|apiFetch|handleListUsers|queryUsers"), lambda o: "flow: handleListUsers -> queryUsers (go); fetchUsers -> apiFetch (ts)\n" in o and _flow_edges_of(o) == {("handleListUsers", "queryUsers"), ("fetchUsers", "apiFetch")}, "multi-family result must emit short family tags"),
            ("F6-singlelang-notags", _run(ws, "search", "fetchUsers|apiFetch", "web/api.ts"), lambda o: "flow: fetchUsers -> apiFetch\n" in o, "single-language query must emit zero family tags"),
            ("R1-full", _run(ws, "read", "src/hints.rs", "--mode", "full"), lambda o: "⋯" not in o and "-> h_alpha" not in o, "Mode::Full must emit zero call hints"),
            ("R2-skeleton", _run(ws, "read", "src/hints.rs", "--mode", "skeleton"), lambda o: "⋯ -> h_alpha, h_beta\n" in o and "h_comment\n" not in o and "-> h_comment" not in o, "skeleton hints must include real calls and skip comments"),
            ("R4-outline-nondisp", _run(ws, "read", "src/r4.py", "--mode", "outline", "--budget", "250"), lambda o: all(f"def method_{j}(self)" in o for j in range(4)) and "⋯ truncated" not in o, "call hints must drop before displacing nested outline methods"),
            ("R5-outline", _run(ws, "read", "src/hints.rs", "--mode", "outline"), lambda o: "pub fn run_all(x: i32) -> i32 ⋯ -> h_alpha, h_beta\n" in o and "leaf_only(x: i32) -> i32\n" in o, "outline hints must use non-colliding separator and stay silent on leaf"),
        ]
        for label, out, pred, desc in checks:
            checked += 1
            try:
                ok = pred(out)
            except Exception as exc:
                ok = False
                desc = f"{desc} (raised {exc})"
            if not ok:
                findings.append(Finding(
                    title=f"Binary invariant {label} failed",
                    plain_english=desc,
                    code_ref="src/flow.rs",
                    witness=out[:400],
                ))

        checked += 1
        def _body_bytes(cli_out: str) -> int:
            lines = cli_out.splitlines()[1:]
            body = [ln for ln in lines if not ln.startswith(("[skeleton]:", "[outline]:", "[collapsed]:", "Output cut"))]
            return sum(len(ln.encode("utf-8")) + 1 for ln in body)

        full_body_b = _body_bytes(_run(ws, "read", "src/hints.rs", "--mode", "full"))
        sk_body_b = _body_bytes(_run(ws, "read", "src/hints.rs", "--mode", "skeleton"))
        if sk_body_b > full_body_b:
            findings.append(Finding(
                title="R3 skeleton monotonicity violated",
                plain_english=f"Skeleton body ({sk_body_b} bytes) exceeded full body ({full_body_b} bytes).",
                code_ref="src/render.rs",
                witness=f"sk_body_bytes={sk_body_b} > full_body_bytes={full_body_b}",
            ))

        checked += 1
        schema = flow_eval_mod.verify_mcp_schema_lock(bin_path)
        if not schema["passed"]:
            findings.append(Finding(
                title="S1 MCP tools/list schema lock failed",
                plain_english="Shipped MCP tool descriptions, instructions, or schema properties drifted from baseline.",
                code_ref="src/server.rs",
                witness=json.dumps(schema),
            ))

    note = f"{checked - len(findings)}/{checked} live binary checks passed ({bin_path.relative_to(repo_root)})"
    return PropertyResult("P6d", "P6", "Live binary flow & call-hint invariants (F1-F6, R1-R5, S1)", not findings, checked, time.perf_counter() - t0, note, findings)


REGISTRY = [
    ("P1a", "P1", check_p1a),
    ("P1b", "P1", check_p1b),
    ("P1c", "P1", check_p1c),
    ("P1d", "P1", check_p1d),
    ("P2a", "P2", check_p2a),
    ("P2b", "P2", check_p2b),
    ("P2c", "P2", check_p2c),
    ("P2d", "P2", check_p2d),
    ("P3a", "P3", check_p3a),
    ("P3b", "P3", check_p3b),
    ("P3c", "P3", check_p3c),
    ("P4a", "P4", check_p4a),
    ("P4b", "P4", check_p4b),
    ("P4c", "P4", check_p4c),
    ("P4d", "P4", check_p4d),
    ("P5a", "P5", check_p5a),
    ("P5b", "P5", check_p5b),
    ("P5c", "P5", check_p5c),
    ("P6a", "P6", check_p6a),
    ("P6b", "P6", check_p6b),
    ("P6c", "P6", check_p6c),
    ("P6d", "P6", check_p6d),
]


def select_checks(filters: list[str] | None):
    if not filters:
        return list(REGISTRY)
    tokens: set[str] = set()
    for raw in filters:
        for item in raw.split(","):
            tok = item.strip()
            if tok:
                tokens.add(tok.upper())
    selected = [
        entry for entry in REGISTRY
        if entry[0].upper() in tokens or entry[1].upper() in tokens
    ]
    if not selected:
        valid = sorted({e[0] for e in REGISTRY} | {e[1] for e in REGISTRY})
        raise SystemExit(f"unknown --property filter {filters!r}; valid: {', '.join(valid)}")
    return selected


@dataclass
class MutantSpec:
    mutant_id: str
    expected_prop: str
    group: str
    description: str
    make_patches: Any


@dataclass
class SelfTestRow:
    case_id: str
    expected_prop: str
    group: str
    description: str
    ok: bool
    outcome: str
    elapsed_s: float
    detail: str


@contextlib.contextmanager
def _monkey_patch(patches: list[tuple[Any, str, Any]]):
    originals = [(obj, attr, getattr(obj, attr)) for obj, attr, _ in patches]
    try:
        for obj, attr, replacement in patches:
            setattr(obj, attr, replacement)
        yield
    finally:
        for obj, attr, original in reversed(originals):
            setattr(obj, attr, original)


def _build_self_test_mutants(agy_eval, adoption) -> list[MutantSpec]:
    def _patch_p1a():
        def _mut_calls_from_agy(text):
            parsed = adoption.parse_agy_stream_events(text)
            if not parsed["saw_agy"]:
                return None
            return [
                {"tool": r["tool"], "args": r["args"]}
                for r in parsed["calls"]
                if r.get("state") != "CANCELLED"
            ]

        return [(adoption, "calls_from_agy", _mut_calls_from_agy)]

    def _patch_p1b():
        def _mut_first_id(*values):
            for val in values:
                if val:
                    return val
            return None

        return [(adoption, "_first_id", _mut_first_id)]

    def _patch_p2a():
        return [(agy_eval, "_discover_global_plugins", lambda: [])]

    def _patch_p2c():
        def _mut_copy_repo_snapshot(repo_dir, ws_dir):
            repo_root = Path(repo_dir).resolve()
            ws_path = Path(ws_dir)

            def _ignore(src, names):
                if Path(src).resolve() == repo_root:
                    drop = set(agy_eval._SNAPSHOT_ALWAYS_DROP) | {"evals"}
                    return [n for n in names if n in drop]
                return []

            shutil.copytree(repo_root, ws_path, dirs_exist_ok=True, ignore=_ignore, symlinks=True)

        return [(agy_eval, "copy_repo_snapshot", _mut_copy_repo_snapshot)]

    def _patch_p3a():
        orig = adoption.summarize_calls

        def _mut_summarize_calls(calls):
            res = orig(calls)
            res["code_read_steps"] = res["speedread_steps"] + res["native_steps"]
            return res

        return [(adoption, "summarize_calls", _mut_summarize_calls)]

    def _patch_p3c():
        return [(adoption, "_CMD_WRAPPERS", adoption._CMD_WRAPPERS - {"env"})]

    def _patch_p4b():
        def _mut_unpaired_bootstrap(recs, tasks, conds, baseline_condition=None, n=4000, seed=0):
            base = agy_eval._select_baseline_condition(conds, baseline_condition)
            if len(conds) < 2 or not base:
                return None
            others = [c for c in conds if c != base]
            task_ids = [t["id"] for t in tasks] if tasks else sorted({r["task"] for r in recs})
            task_id_set = set(task_ids)
            b_recs = [r for r in recs if r["condition"] == base and r["task"] in task_id_set]
            comparisons = {}
            for cond in others:
                c_recs = [r for r in recs if r["condition"] == cond and r["task"] in task_id_set]
                c_metrics = {}
                for key, label in agy_eval.BOOTSTRAP_METRICS:
                    pa, pb = [], []
                    for tid in task_ids:
                        va = [float(v) for r in c_recs if r["task"] == tid and (v := agy_eval._metric_value(r, key)) is not None]
                        vb = [float(v) for r in b_recs if r["task"] == tid and (v := agy_eval._metric_value(r, key)) is not None]
                        if va and vb:
                            pa.append(sum(va) / len(va))
                            pb.append(sum(vb) / len(vb))
                    g = len(pa)
                    if not g:
                        continue
                    med_a, med_b = agy_eval._median(pa), agy_eval._median(pb)
                    mean_a, mean_b = sum(pa) / g, sum(pb) / g
                    ratio_med = (med_a / med_b) if med_b else None
                    ratio_mean = (mean_a / mean_b) if mean_b else None
                    rng = random.Random(f"unpaired:{seed}:{cond}:{key}")
                    indices = range(g)
                    med_draws, mean_draws = [], []
                    for _ in range(n):
                        ra = [pa[i] for i in rng.choices(indices, k=g)]
                        rb = [pb[i] for i in rng.choices(indices, k=g)]
                        mb = agy_eval._median(rb)
                        if mb:
                            med_draws.append(agy_eval._median(ra) / mb)
                        ab = sum(rb) / g
                        if ab:
                            mean_draws.append((sum(ra) / g) / ab)
                    med_ci = None
                    if ratio_med is not None and med_draws:
                        med_draws.sort()
                        med_ci = [agy_eval._percentile(med_draws, 2.5), agy_eval._percentile(med_draws, 97.5)]
                    mean_ci = None
                    if ratio_mean is not None and mean_draws:
                        mean_draws.sort()
                        mean_ci = [agy_eval._percentile(mean_draws, 2.5), agy_eval._percentile(mean_draws, 97.5)]
                    c_metrics[key] = {
                        "label": label,
                        "ratio_medians": ratio_med,
                        "ratio_medians_ci": med_ci,
                        "ratio_means": ratio_mean,
                        "ratio_means_ci": mean_ci,
                        "paired_tasks": g,
                    }
                if c_metrics:
                    comparisons[cond] = c_metrics
            return {"baseline": base, "resamples": n, "comparisons": comparisons} if comparisons else None

        return [(agy_eval, "bootstrap_compare", _mut_unpaired_bootstrap)]

    def _patch_p4d():
        return [(agy_eval, "_rec_total_input", lambda r: r.get("input_tokens"))]

    def _patch_p5b():
        def _mut_grade(task, answer):
            text = answer or ""
            hits = [bool(re.search(pat, text, re.I)) for pat in task["graders"]]
            score = (sum(hits) / len(hits) if hits else 1.0)
            return score, all(hits), hits

        return [(agy_eval, "grade", _mut_grade)]

    return [
        MutantSpec("M-P1a-stream-diverge", "P1a", "P1", "calls_from_agy drops CANCELLED tool events", _patch_p1a),
        MutantSpec("M-P1b-step-id-zero", "P1b", "P1", "_first_id treats step_id=0 as falsy", _patch_p1b),
        MutantSpec("M-P2a-global-shadow", "P2a", "P2", "_discover_global_plugins omits host plugins", _patch_p2a),
        MutantSpec("M-P2c-nested-strip", "P2c", "P2", "copy_repo_snapshot strips root instructions only", _patch_p2c),
        MutantSpec("M-P3a-conservation", "P3a", "P3", "summarize_calls omits shell_steps from code_read_steps", _patch_p3a),
        MutantSpec("M-P3c-env-wrapper", "P3c", "P3", "_CMD_WRAPPERS omits env prefix", _patch_p3c),
        MutantSpec("M-P4b-unpaired-boot", "P4b", "P4", "bootstrap_compare resamples conditions independently", _patch_p4b),
        MutantSpec("M-P4d-drop-cache-read", "P4d", "P4", "_rec_total_input drops cache_read_tokens", _patch_p4d),
        MutantSpec("M-P5b-ignore-forbidden", "P5b", "P5", "grade ignores forbidden negative constraints", _patch_p5b),
    ]


def run_self_test(
    agy_eval,
    adoption,
    selected,
    repo_root: Path,
    bench_dir: Path | None,
    strict_live: bool,
    as_json: bool,
) -> int:
    t_all = time.perf_counter()
    check_by_id = {pid: fn for pid, _grp, fn in REGISTRY}
    selected_ids = {pid for pid, _grp, _fn in selected}

    t_faith = time.perf_counter()
    faithful_results = [
        fn(agy_eval, adoption, repo_root, bench_dir, strict_live)
        for _pid, _grp, fn in selected
    ]
    faith_elapsed = time.perf_counter() - t_faith
    faith_failed = [r.prop_id for r in faithful_results if not r.passed]
    faith_vacuous = [r.prop_id for r in faithful_results if r.checked <= 0]
    faith_ok = not faith_failed and not faith_vacuous
    if faith_ok:
        faith_detail = f"{len(faithful_results)}/{len(faithful_results)} properties passed (non-vacuous)"
    else:
        parts = []
        if faith_failed:
            parts.append(f"failed={faith_failed}")
        if faith_vacuous:
            parts.append(f"vacuous={faith_vacuous}")
        faith_detail = "; ".join(parts)

    rows: list[SelfTestRow] = [
        SelfTestRow(
            case_id="Faithful",
            expected_prop="ALL",
            group="ALL",
            description="Unmodified eval modules (false-positive control)",
            ok=faith_ok,
            outcome="PASS" if faith_ok else "FAIL",
            elapsed_s=faith_elapsed,
            detail=faith_detail,
        )
    ]

    mutants = [m for m in _build_self_test_mutants(agy_eval, adoption) if m.expected_prop in selected_ids]
    for m in mutants:
        t_m = time.perf_counter()
        check_fn = check_by_id[m.expected_prop]
        with _monkey_patch(m.make_patches()):
            res = check_fn(agy_eval, adoption, repo_root, bench_dir, strict_live)
        m_elapsed = time.perf_counter() - t_m
        caught = (not res.passed) and (res.checked > 0) and bool(res.findings)
        detail = (
            res.findings[0].title
            if caught
            else f"vacuous pass on {m.expected_prop} (passed={res.passed}, checked={res.checked}, findings={len(res.findings)})"
        )
        rows.append(
            SelfTestRow(
                case_id=m.mutant_id,
                expected_prop=m.expected_prop,
                group=m.group,
                description=m.description,
                ok=caught,
                outcome="CAUGHT" if caught else "MISSED",
                elapsed_s=m_elapsed,
                detail=detail,
            )
        )

    total_s = time.perf_counter() - t_all
    mutant_rows = rows[1:]
    caught_count = sum(1 for r in mutant_rows if r.ok)
    all_ok = faith_ok and bool(mutant_rows) and (caught_count == len(mutant_rows))

    if as_json:
        payload = {
            "mode": "self-test",
            "repo": str(repo_root),
            "passed": all_ok,
            "faithful_passed": faith_ok,
            "mutants_caught": caught_count,
            "mutants_total": len(mutant_rows),
            "elapsed_s": round(total_s, 3),
            "cases": [
                {
                    "id": r.case_id,
                    "expected_prop": r.expected_prop,
                    "group": r.group,
                    "description": r.description,
                    "ok": r.ok,
                    "outcome": r.outcome,
                    "elapsed_s": round(r.elapsed_s, 4),
                    "detail": r.detail,
                }
                for r in rows
            ],
        }
        print(json.dumps(payload, indent=2))
        return 0 if all_ok else 1

    verdict = "PASS" if all_ok else "FAIL"
    print(
        f"verify-evals --self-test: {verdict} "
        f"(faithful={'PASS' if faith_ok else 'FAIL'}, "
        f"mutants={caught_count}/{len(mutant_rows)} caught, "
        f"{total_s:.2f}s)"
    )
    print(f"  {'CASE':<24} {'TARGET':<6} {'OUTCOME':<7} {'TIME':>6}  DIAGNOSTIC")
    for r in rows:
        print(f"  {r.case_id:<24} {r.expected_prop:<6} {r.outcome:<7} {r.elapsed_s:>5.2f}s  {r.detail}")

    return 0 if all_ok else 1


def build_parser() -> argparse.ArgumentParser:
    default_repo = Path(__file__).resolve().parents[4]
    ap = argparse.ArgumentParser(description="Formal verifier for speedread evals/.")
    ap.add_argument("--property", action="append", default=None, help="Filter by property group (P1..P6) or ID (P1a..P6d).")
    ap.add_argument("--bench", default=None, help="Path to benchmark corpora directory (e.g. <bench-dir>).")
    ap.add_argument("--repo", default=str(default_repo), help="Path to speedread repository root.")
    ap.add_argument("--strict-live", action="store_true", help="Fail if bench repos are missing or host ~/.gemini/config/plugins has unshadowed global plugins.")
    ap.add_argument("--json", action="store_true", dest="as_json", help="Emit machine-readable JSON output.")
    ap.add_argument("--self-test", action="store_true", help="Run mutation self-proof: verify faithful control passes and every single-defect mutant fails on its expected property.")
    return ap


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    repo_root = Path(args.repo).resolve()
    bench_dir = Path(args.bench).resolve() if args.bench else None
    if bench_dir is not None and not bench_dir.is_dir():
        raise SystemExit(f"bench directory not found: {bench_dir}")

    agy_eval, adoption = load_eval_modules(repo_root)
    selected = select_checks(args.property)

    if args.self_test:
        return run_self_test(
            agy_eval,
            adoption,
            selected,
            repo_root,
            bench_dir,
            args.strict_live,
            args.as_json,
        )

    t_all = time.perf_counter()
    results: list[PropertyResult] = []
    for _pid, _grp, fn in selected:
        results.append(fn(agy_eval, adoption, repo_root, bench_dir, args.strict_live))
    total_s = time.perf_counter() - t_all

    passed_count = sum(1 for r in results if r.passed)
    failed_count = len(results) - passed_count

    if args.as_json:
        payload = {
            "repo": str(repo_root),
            "bench": str(bench_dir) if bench_dir else None,
            "strict_live": args.strict_live,
            "passed": passed_count,
            "failed": failed_count,
            "elapsed_s": round(total_s, 3),
            "results": [
                {
                    "id": r.prop_id,
                    "group": r.group,
                    "name": r.name,
                    "passed": r.passed,
                    "checked": r.checked,
                    "elapsed_s": round(r.elapsed_s, 4),
                    "note": r.note,
                    "findings": [
                        {
                            "title": f.title,
                            "plain_english": f.plain_english,
                            "code_ref": f.code_ref,
                            "witness": f.witness,
                        }
                        for f in r.findings
                    ],
                }
                for r in results
            ],
        }
        print(json.dumps(payload, indent=2))
        return 0 if failed_count == 0 else 1

    print(f"verify-evals: {passed_count}/{len(results)} passed, {failed_count} failed in {total_s:.2f}s (repo={repo_root})")
    for r in results:
        status = "PASS" if r.passed else "FAIL"
        suffix = f" — {r.note}" if r.note else ""
        print(f"  {status:<4} {r.prop_id:<4} {r.name} [{r.checked} checks, {r.elapsed_s:.2f}s]{suffix}")
        for f in r.findings:
            print(f"         finding : {f.title}")
            print(f"         harm    : {f.plain_english}")
            print(f"         where   : {f.code_ref}")
            print(f"         witness : {f.witness}")

    return 0 if failed_count == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
