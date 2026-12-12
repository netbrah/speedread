#!/usr/bin/env python3

import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
sys.path.insert(0, str(HERE))

import adoption  # noqa: E402
import agy_eval  # noqa: E402


class AntigravityAdoptionTests(unittest.TestCase):
    def kind(self, tool, args=None):
        return adoption.classify_call(tool, args or {})

    def test_antigravity_direct_mcp_names(self):
        for leaf in ("read", "search", "map", "trace"):
            name = f"mcp_speedread-netbrah_speedread_{leaf}"
            self.assertEqual(adoption.speedread_leaf(name), leaf)
            self.assertTrue(adoption.is_counted_speedread_tool(name))
            self.assertEqual(self.kind(name), "speedread")
        self.assertEqual(adoption.speedread_leaf("mcp_custom-plugin_speedread_read"), "read")
        self.assertTrue(adoption.is_counted_speedread_tool("mcp_custom-plugin_speedread_read"))
        self.assertEqual(self.kind("mcp_custom-plugin_speedread_search"), "speedread")
        self.assertEqual(adoption.speedread_leaf("mcp_speedread-netbrah_speedread_context"), "context")
        self.assertFalse(adoption.is_counted_speedread_tool("mcp_speedread-netbrah_speedread_context"))
        self.assertEqual(self.kind("mcp_speedread-netbrah_speedread_context"), "other")

    def test_call_mcp_tool_unwrapping(self):
        self.assertEqual(
            adoption.effective_name(
                "call_mcp_tool",
                {"ServerName": "speedread-netbrah_speedread", "ToolName": "read", "Arguments": {"targets": ["src/lib.rs"]}},
            ),
            "mcp_speedread-netbrah_speedread_read",
        )
        self.assertEqual(
            self.kind(
                "call_mcp_tool",
                {"ServerName": "speedread-netbrah_speedread", "ToolName": "search", "Arguments": '{"pattern":"foo"}'},
            ),
            "speedread",
        )
        self.assertEqual(
            self.kind(
                "call_mcp_tool",
                {"ServerName": "speedread-netbrah_speedread", "ToolName": "trace", "Arguments": {}},
            ),
            "speedread",
        )
        self.assertEqual(
            self.kind(
                "call_mcp_tool",
                {"ServerName": "speedread-netbrah_speedread", "ToolName": "context", "Arguments": {}},
            ),
            "other",
        )
        self.assertEqual(
            self.kind(
                "call_mcp_tool",
                {"ServerName": "other_server", "ToolName": "read", "Arguments": {}},
            ),
            "other",
        )

    def test_run_command_and_native_tools(self):
        self.assertEqual(self.kind("read_file", {"Path": "src/search.rs"}), "native")
        self.assertEqual(self.kind("edit_file", {"Path": "src/search.rs"}), "other")
        self.assertEqual(self.kind("write_file", {"Path": "src/search.rs"}), "other")
        self.assertEqual(self.kind("run_command", {"CommandLine": "rg -n choose_auto src/"}), "shell")
        self.assertEqual(self.kind("run_command", {"CommandLine": "sed -n '1,20p' src/search.rs"}), "shell")
        self.assertEqual(self.kind("run_command", {"CommandLine": "cargo test"}), "other")
        self.assertEqual(self.kind("run_command", {"CommandLine": "cat src/search.rs && cargo test"}), "other")

    def test_summarize_calls_antigravity_mix(self):
        calls = [
            {"tool": "mcp_speedread-netbrah_speedread_map", "args": {}},
            {"tool": "call_mcp_tool", "args": {"ServerName": "speedread-netbrah_speedread", "ToolName": "read", "Arguments": {}}},
            {"tool": "call_mcp_tool", "args": {"ServerName": "speedread-netbrah_speedread", "ToolName": "trace", "Arguments": {}}},
            {"tool": "call_mcp_tool", "args": {"ServerName": "speedread-netbrah_speedread", "ToolName": "context", "Arguments": {}}},
            {"tool": "read_file", "args": {"Path": "src/lib.rs"}},
            {"tool": "run_command", "args": {"CommandLine": "cat src/lib.rs"}},
            {"tool": "edit_file", "args": {"Path": "src/lib.rs"}},
        ]
        s = adoption.summarize_calls(calls)
        self.assertTrue(s["used_speedread"])
        self.assertEqual(s["speedread_steps"], 3)
        self.assertEqual(s["native_steps"], 1)
        self.assertEqual(s["shell_steps"], 1)
        self.assertEqual(s["other_steps"], 2)
        self.assertEqual(s["code_read_steps"], 5)
        self.assertAlmostEqual(s["speedread_share"], 0.6)
        self.assertEqual(s["other_speedread_calls"], 1)
        self.assertEqual(s["other_speedread_tools"], ["mcp_speedread-netbrah_speedread_context"])

    def test_trace_only_trial_counts_as_used_speedread(self):
        s = adoption.summarize_calls([
            {"tool": "mcp_speedread-eval_speedread_trace", "args": {"target": "#block_bind"}},
        ])
        self.assertTrue(s["used_speedread"])
        self.assertEqual(s["speedread_steps"], 1)
        self.assertEqual(s["code_read_steps"], 1)
        self.assertAlmostEqual(s["speedread_share"], 1.0)
        self.assertEqual(s["other_speedread_calls"], 0)


class ParseAgyStreamTests(unittest.TestCase):
    def _ndjson(self, events):
        return "\n".join(json.dumps(e) for e in events) + "\n"

    def test_dedupes_running_and_completed_tool_steps(self):
        events = [
            {"event": "step_update", "step_update": {
                "step_index": 1, "step_type": "tool", "state": "RUNNING",
                "tool_name": "read_file", "tool_info": {"name": "read_file", "parameters": {"Path": "src/search.rs"}},
            }},
            {"event": "step_update", "step_update": {
                "step_index": 1, "step_type": "tool", "state": "DONE",
                "tool_name": "read_file", "tool_info": {"name": "read_file", "parameters": {"Path": "src/search.rs"}, "output": "ok"},
            }},
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "RUNNING",
                "tool_name": "mcp_speedread-netbrah_speedread_read",
                "tool_info": {"name": "mcp_speedread-netbrah_speedread_read", "parameters": {"targets": ["src/search.rs#choose_auto"]}},
            }},
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "DONE",
                "tool_name": "mcp_speedread-netbrah_speedread_read",
                "tool_info": {"name": "mcp_speedread-netbrah_speedread_read", "parameters": {"targets": ["src/search.rs#choose_auto"]}, "output": "==> src/search.rs"},
            }},
        ]
        parsed = agy_eval.parse_agy_stream(self._ndjson(events))
        self.assertEqual(parsed["bad_lines"], 0)
        self.assertEqual(len(parsed["calls"]), 2)
        summary = adoption.summarize_calls(parsed["calls"])
        self.assertEqual(summary["native_steps"], 1)
        self.assertEqual(summary["speedread_steps"], 1)

    def test_detects_hook_overwrites_and_denials(self):
        events = [
            {"event": "step_update", "step_update": {
                "step_index": 3, "step_type": "tool", "state": "DONE",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": {"CommandLine": "sh .agents/plugins/speedread-netbrah/skills/speedread/scripts/speedread.sh search MAX_GROUP_BYTES"},
                    "output": "[hook] Rewrote CommandLine to speedread.sh",
                },
            }},
            {"event": "step_update", "step_update": {
                "step_index": 4, "step_type": "tool", "state": "DONE",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": {"CommandLine": "echo hi"},
                    "output": "Notice: CommandLine modified by PreToolUse hook",
                },
            }},
            {"event": "step_update", "step_update": {
                "step_index": 5, "step_type": "tool", "state": "ERROR",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": {"CommandLine": "cat src/search.rs"},
                    "output": "Tool call denied by PreToolUse hook: use speedread instead",
                },
            }},
            {"event": "step_update", "step_update": {
                "step_index": 6, "step_type": "tool", "state": "DONE",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": {"CommandLine": "sh skills/speedread/scripts/speedread.sh search MAX_GROUP_BYTES"},
                    "output": "==> src/search.rs",
                },
            }},
        ]
        ndjson = self._ndjson(events)
        parsed = agy_eval.parse_agy_stream(ndjson)
        self.assertEqual(parsed["hook_overwrites"], 2)
        self.assertEqual(parsed["hook_denials"], 1)
        summary = adoption.summarize_calls(parsed["calls"])
        self.assertEqual(summary["shell_steps"], 1)
        self.assertEqual(summary["other_steps"], 3)
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "t.jsonl"
            p.write_text(ndjson)
            self.assertEqual(adoption.check_transcript(p, summary), [])

    def test_counts_completed_agent_responses_and_result_metadata(self):
        events = [
            {"event": "step_update", "step_update": {
                "step_index": 0, "step_type": "agent_response", "state": "RUNNING",
            }},
            {"event": "step_update", "step_update": {
                "step_index": 0, "step_type": "agent_response", "state": "DONE",
            }},
            {"event": "step_update", "step_update": {
                "step_index": 0, "step_type": "agent_response", "state": "DONE",
            }},
            {"event": "step_update", "step_update": {
                "step_index": 6, "step_type": "agent_response", "state": "DONE",
            }},
            {"event": "result", "result": {
                "conversation_id": "conv-123",
                "status": "SUCCESS",
                "response": "choose_auto is on line 127",
                "duration_seconds": 4.25,
                "num_turns": 1,
                "usage": {
                    "input_tokens": 1200,
                    "output_tokens": 80,
                    "thinking_tokens": 40,
                    "cache_read_tokens": 900,
                    "total_tokens": 1280,
                },
            }},
        ]
        parsed = agy_eval.parse_agy_stream(self._ndjson(events))
        self.assertEqual(parsed["conversation_id"], "conv-123")
        self.assertEqual(parsed["status"], "SUCCESS")
        self.assertEqual(parsed["answer"], "choose_auto is on line 127")
        self.assertEqual(parsed["duration_seconds"], 4.25)
        self.assertEqual(parsed["num_turns"], 1)
        self.assertEqual(parsed["model_calls"], 2)
        self.assertEqual(parsed["usage"]["cache_read_tokens"], 900)
        self.assertEqual(parsed["truncations"], 0)

    def test_counts_tool_output_truncations_without_double_counting(self):
        events = [
            {"event": "step_update", "step_update": {
                "step_index": 1, "step_type": "tool", "state": "RUNNING",
                "tool_name": "read_file",
                "tool_info": {"name": "read_file", "parameters": {"Path": "a.rs"}, "output": "The tool's output was truncated"},
            }},
            {"event": "step_update", "step_update": {
                "step_index": 1, "step_type": "tool", "state": "DONE",
                "tool_name": "read_file",
                "tool_info": {"name": "read_file", "parameters": {"Path": "a.rs"}, "output": "line1\nThe tool's output was truncated"},
            }},
            {"event": "step_update", "step_update": {
                "step_index": 1, "step_type": "tool", "state": "DONE",
                "tool_name": "read_file",
                "tool_info": {"name": "read_file", "parameters": {"Path": "a.rs"}, "output": "line1\nThe tool's output was truncated"},
            }},
            {"event": "step_update", "step_update": {
                "step_index": 2, "step_type": "tool", "state": "DONE",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": {"CommandLine": "cat huge.log"},
                    "output": "The tool's output was truncated\n...\nthe tool's output was truncated",
                },
            }},
            {"event": "step_update", "step_update": {
                "step_index": 3, "step_type": "tool", "state": "DONE",
                "tool_name": "mcp_speedread-netbrah_speedread_read",
                "tool_info": {"name": "mcp_speedread-netbrah_speedread_read", "parameters": {"targets": ["a.rs"]}, "output": "==> a.rs"},
            }},
        ]
        parsed = agy_eval.parse_agy_stream(self._ndjson(events))
        self.assertEqual(len(parsed["calls"]), 3)
        self.assertEqual(parsed["truncations"], 3)


class WorkspaceStagingTests(unittest.TestCase):
    def test_baseline_shadow_and_plugin_overlay(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            fake_repo = tmp / "repo"
            (fake_repo / ".git").mkdir(parents=True)
            (fake_repo / ".git" / "HEAD").write_text("ref: refs/heads/main\n")
            (fake_repo / "target" / "debug").mkdir(parents=True)
            (fake_repo / "target" / "debug" / "bin").write_text("x")
            (fake_repo / "AGENTS.md").write_text("SHOULD NOT BE COPIED")
            (fake_repo / "GEMINI.md").write_text("SHOULD NOT BE COPIED")
            (fake_repo / ".gemini").mkdir()
            (fake_repo / ".gemini" / "settings.json").write_text("{}")
            (fake_repo / "evals").mkdir()
            (fake_repo / "evals" / "agy_scoped_tasks.json").write_text('{"reference":"secret"}\n')
            (fake_repo / "src").mkdir()
            (fake_repo / "src" / "lib.rs").write_text("pub fn ok() {}\n")
            plugin_src = fake_repo / "plugins" / "speedread-netbrah"
            (plugin_src / ".antigravity-plugin").mkdir(parents=True)
            (plugin_src / ".antigravity-plugin" / "plugin.json").write_text('{"name":"speedread-netbrah"}\n')
            (plugin_src / "mcp_config.json").write_text(
                '{"mcpServers":{"speedread":{"command":"sh","tools":{"read":{"eager":true}}}}}\n'
            )
            (plugin_src / "rules").mkdir(parents=True)
            (plugin_src / "rules" / "speedread.md").write_text(
                "---\ntrigger: always_on\n---\nUse `mcp_speedread-netbrah_speedread_read`.\n"
            )
            (plugin_src / "hooks.json").write_text('{"speedread-read-guard":{}}\n')
            (plugin_src / "scripts").mkdir(parents=True)
            (plugin_src / "scripts" / "agy_pre_tool_use.py").write_text(
                "#!/usr/bin/env python3\nMSG = 'Call mcp_speedread-netbrah_speedread_read'\n"
            )
            (plugin_src / "skills" / "speedread" / "scripts").mkdir(parents=True)
            (plugin_src / "skills" / "speedread" / "scripts" / "speedread.sh").write_text("#!/bin/sh\n")

            overlay = tmp / "overlay"
            (overlay / "rules").mkdir(parents=True)
            (overlay / "scripts").mkdir(parents=True)
            (overlay / "mcp_config.json").write_text('{"mcpServers":{"speedread":{"overlaid":true}}}\n')
            (overlay / "rules" / "speedread.md").write_text(
                "# speedread rule\nCall `mcp_speedread-netbrah_speedread_search`.\n"
            )
            (overlay / "hooks.json").write_text('{"speedread-read-guard":{}}\n')
            (overlay / "scripts" / "pretool.sh").write_text("#!/bin/sh\nexit 0\n")
            (overlay / "scripts" / "pretool.sh").chmod(0o644)

            ws_base = agy_eval.prepare_workspace(fake_repo, "baseline", root_dir=tmp)
            self.assertFalse((ws_base / ".git").exists())
            self.assertFalse((ws_base / "target").exists())
            self.assertFalse((ws_base / "AGENTS.md").exists())
            self.assertFalse((ws_base / "GEMINI.md").exists())
            self.assertFalse((ws_base / ".gemini").exists())
            self.assertFalse((ws_base / "evals").exists())
            self.assertTrue((ws_base / "src" / "lib.rs").is_file())
            base_plug = ws_base / ".agents" / "plugins" / "speedread-netbrah"
            meta = json.loads((base_plug / ".antigravity-plugin" / "plugin.json").read_text())
            self.assertEqual(meta["version"], agy_eval.SHADOW_VERSION)
            self.assertFalse((base_plug / "mcp_config.json").exists())
            self.assertFalse((base_plug / "rules").exists())
            self.assertFalse((base_plug / "hooks.json").exists())
            self.assertFalse((base_plug / "skills").exists())
            self.assertFalse((ws_base / ".agents" / "plugins" / "speedread-eval").exists())

            ws_avail = agy_eval.prepare_workspace(fake_repo, "available", overlay_dir=overlay, root_dir=tmp)
            avail_shadow = ws_avail / ".agents" / "plugins" / "speedread-netbrah"
            self.assertFalse((avail_shadow / "mcp_config.json").exists())
            avail_plug = ws_avail / ".agents" / "plugins" / "speedread-eval"
            avail_meta = json.loads((avail_plug / ".antigravity-plugin" / "plugin.json").read_text())
            self.assertEqual(avail_meta["name"], "speedread-eval")
            avail_mcp = json.loads((avail_plug / "mcp_config.json").read_text())
            self.assertNotIn("tools", avail_mcp["mcpServers"]["speedread"])
            self.assertFalse((avail_plug / "hooks.json").exists())
            self.assertFalse((avail_plug / "rules").exists())
            self.assertFalse((avail_plug / "scripts").exists())
            self.assertTrue((avail_plug / "skills" / "speedread" / "scripts" / "speedread.sh").is_file())

            ws_plug = agy_eval.prepare_workspace(fake_repo, "plugin", overlay_dir=overlay, root_dir=tmp)
            plug_shadow = ws_plug / ".agents" / "plugins" / "speedread-netbrah"
            self.assertFalse((plug_shadow / "mcp_config.json").exists())
            plug_dst = ws_plug / ".agents" / "plugins" / "speedread-eval"
            self.assertTrue(json.loads((plug_dst / "mcp_config.json").read_text())["mcpServers"]["speedread"]["overlaid"])
            self.assertIn(
                "mcp_speedread-eval_speedread_search",
                (plug_dst / "rules" / "speedread.md").read_text(),
            )
            self.assertNotIn(
                "mcp_speedread-netbrah_speedread_",
                (plug_dst / "rules" / "speedread.md").read_text(),
            )
            self.assertIn(
                "mcp_speedread-eval_speedread_read",
                (plug_dst / "scripts" / "agy_pre_tool_use.py").read_text(),
            )
            self.assertTrue((plug_dst / "hooks.json").is_file())
            mode = (plug_dst / "scripts" / "pretool.sh").stat().st_mode
            self.assertTrue(bool(mode & stat.S_IXUSR))

    def test_external_repo_fallback_and_cleanup_on_staging_failure(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            ext_repo = tmp / "external-repo"
            (ext_repo / "src").mkdir(parents=True)
            (ext_repo / "src" / "main.py").write_text("print('hi')\n")

            ws_ext = agy_eval.prepare_workspace(ext_repo, "available", root_dir=tmp)
            plug_dst = ws_ext / ".agents" / "plugins" / "speedread-eval"
            self.assertTrue((plug_dst / "mcp_config.json").is_file())
            self.assertFalse((plug_dst / "hooks.json").exists())

            before = set(tmp.iterdir())
            with self.assertRaises(FileNotFoundError):
                agy_eval.prepare_workspace(
                    ext_repo, "plugin", overlay_dir=tmp / "missing-overlay", root_dir=tmp
                )
            self.assertEqual(set(tmp.iterdir()), before)

    def test_candidate_and_plugin_bin_inject_env_without_mutating_source(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            fake_repo = tmp / "repo"
            (fake_repo / "src").mkdir(parents=True)
            (fake_repo / "src" / "lib.rs").write_text("pub fn ok() {}\n")
            plugin_src = fake_repo / "plugins" / "speedread-netbrah"
            (plugin_src / ".antigravity-plugin").mkdir(parents=True)
            (plugin_src / ".antigravity-plugin" / "plugin.json").write_text('{"name":"speedread-netbrah"}\n')
            orig_mcp = json.dumps({
                "mcpServers": {
                    "speedread": {
                        "command": "sh",
                        "args": ["${PLUGIN_ROOT}/skills/speedread/scripts/speedread.sh", "mcp"],
                        "tools": {"read": {"eager": True}},
                    }
                }
            }, indent=2) + "\n"
            (plugin_src / "mcp_config.json").write_text(orig_mcp)

            cand_bin = tmp / "speedread-candidate"
            cand_bin.write_text("#!/bin/sh\nexit 0\n")
            cand_bin.chmod(0o755)
            plug_bin = tmp / "speedread-release"
            plug_bin.write_text("#!/bin/sh\nexit 0\n")
            plug_bin.chmod(0o755)
            non_exec = tmp / "not-exec"
            non_exec.write_text("hi\n")
            non_exec.chmod(0o644)

            ws_cand = agy_eval.prepare_workspace(
                fake_repo, "candidate", root_dir=tmp, candidate_bin=cand_bin
            )
            self.assertFalse(
                (ws_cand / ".agents" / "plugins" / "speedread-netbrah" / "mcp_config.json").exists()
            )
            cand_cfg = json.loads(
                (ws_cand / ".agents" / "plugins" / "speedread-eval" / "mcp_config.json").read_text()
            )
            self.assertEqual(
                cand_cfg["mcpServers"]["speedread"]["env"]["SPEEDREAD_BIN"],
                str(cand_bin.resolve()),
            )
            self.assertEqual(
                cand_cfg["mcpServers"]["speedread"]["env"]["SPEEDREAD_NO_DOWNLOAD"],
                "1",
            )
            self.assertEqual((plugin_src / "mcp_config.json").read_text(), orig_mcp)

            ws_plug_pinned = agy_eval.prepare_workspace(
                fake_repo, "plugin", root_dir=tmp, plugin_bin=plug_bin
            )
            plug_cfg = json.loads(
                (ws_plug_pinned / ".agents" / "plugins" / "speedread-eval" / "mcp_config.json").read_text()
            )
            self.assertEqual(
                plug_cfg["mcpServers"]["speedread"]["env"]["SPEEDREAD_BIN"],
                str(plug_bin.resolve()),
            )
            self.assertEqual(
                plug_cfg["mcpServers"]["speedread"]["env"]["SPEEDREAD_NO_DOWNLOAD"],
                "1",
            )

            ws_plug_default = agy_eval.prepare_workspace(fake_repo, "plugin", root_dir=tmp)
            default_cfg = json.loads(
                (ws_plug_default / ".agents" / "plugins" / "speedread-eval" / "mcp_config.json").read_text()
            )
            self.assertNotIn("env", default_cfg["mcpServers"]["speedread"])
            self.assertEqual((plugin_src / "mcp_config.json").read_text(), orig_mcp)

            with self.assertRaises(ValueError):
                agy_eval.prepare_workspace(fake_repo, "candidate", root_dir=tmp)
            with self.assertRaises(ValueError):
                agy_eval.prepare_workspace(fake_repo, "candidate", root_dir=tmp, candidate_bin=non_exec)

    def test_bench_multi_repo_resolution_and_task_fixtures_staging(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            default_repo = tmp / "speedread"
            (default_repo / "src").mkdir(parents=True)
            (default_repo / "src" / "lib.rs").write_text("pub fn a() {}\n")
            (default_repo / "seed.txt").write_text("seeded\n")
            bench = tmp / "bench"
            (bench / "flask" / "src").mkdir(parents=True)
            (bench / "flask" / "src" / "app.py").write_text("x = 1\n")

            self.assertEqual(
                agy_eval.resolve_task_repo({"id": "t0"}, default_repo, bench_dir=bench),
                default_repo.resolve(),
            )
            self.assertEqual(
                agy_eval.resolve_task_repo({"id": "t1", "repo": "speedread"}, default_repo, bench_dir=bench),
                default_repo.resolve(),
            )
            self.assertEqual(
                agy_eval.resolve_task_repo({"id": "t2", "repo": "flask"}, default_repo, bench_dir=bench),
                (bench / "flask").resolve(),
            )
            with self.assertRaises(FileNotFoundError):
                agy_eval.resolve_task_repo({"id": "t3", "repo": "flask"}, default_repo, bench_dir=None)
            with self.assertRaises(FileNotFoundError):
                agy_eval.resolve_task_repo({"id": "t4", "repo": "missing"}, default_repo, bench_dir=bench)

            fixtures = {
                "notes/info.md": "# Hello\n",
                "copied/seed.txt": {"from": "seed.txt"},
                "logs/app.log": {
                    "kind": "log",
                    "total_lines": 120,
                    "entries": {"77": "2026-11-18T03:01:17Z ERROR code=E_TEST"},
                },
                "data/events.json": {
                    "kind": "json_array",
                    "count": 50,
                    "meta": {"service": "test"},
                    "overrides": {"23": {"id": "evt-0023", "severity": "critical", "reason": "boom"}},
                },
            }
            ws = agy_eval.prepare_workspace(
                bench / "flask",
                "baseline",
                root_dir=tmp,
                fixtures=fixtures,
                fixture_root=default_repo,
            )
            self.assertTrue((ws / "src" / "app.py").is_file())
            self.assertEqual((ws / "notes" / "info.md").read_text(), "# Hello\n")
            self.assertEqual((ws / "copied" / "seed.txt").read_text(), "seeded\n")
            log_lines = (ws / "logs" / "app.log").read_text().splitlines()
            self.assertEqual(len(log_lines), 120)
            self.assertEqual(log_lines[76], "2026-11-18T03:01:17Z ERROR code=E_TEST")
            events = json.loads((ws / "data" / "events.json").read_text())
            self.assertEqual(events["service"], "test")
            self.assertEqual(len(events["events"]), 50)
            self.assertEqual(events["events"][23]["severity"], "critical")

            with self.assertRaises(ValueError):
                agy_eval.stage_task_fixtures(ws, {"../escape.txt": "bad"})
            with self.assertRaises(ValueError):
                agy_eval.stage_task_fixtures(ws, {"/tmp/escape.txt": "bad"})


class TasksAndGradingTests(unittest.TestCase):
    def test_scoped_tasks_are_unprompted_and_match_repo_facts(self):
        suite = json.loads((HERE / "agy_scoped_tasks.json").read_text())
        self.assertEqual(len(suite["tasks"]), 3)
        for task in suite["tasks"]:
            self.assertEqual(adoption.prompt_violations(task["prompt"]), [], task["id"])
            score, passed, hits = agy_eval.grade(task, task["reference"])
            self.assertTrue(passed, f"{task['id']} reference failed hits={hits}")
            self.assertEqual(score, 1.0)

        search_text = (REPO / "src" / "search.rs").read_text()
        self.assertIn("AUTO_MAX_SYMBOLS: usize = 3", search_text)
        self.assertIn("AUTO_BUDGET_PERCENT: usize = 25", search_text)
        self.assertIn("pub fn choose_auto(", search_text)
        self.assertIn("MAX_HITS_PER_FILE: usize = 400", search_text)
        self.assertIn("MAX_GROUP_BYTES: usize = 1 << 20", search_text)
        self.assertIn("allocation limit", search_text)

        read_text = (REPO / "src" / "read.rs").read_text()
        self.assertIn("const MIN_ITEM: usize = 80", read_text)

        json_text = (REPO / "src" / "json.rs").read_text()
        self.assertIn("MAX_GROUP_BYTES", json_text)

        struct_text = (REPO / "src" / "structural.rs").read_text()
        self.assertIn("MAX_GROUP_BYTES", struct_text)

    def test_roadmap_tasks_are_valid_unprompted_and_stageable(self):
        suite = json.loads((HERE / "agy_roadmap_tasks.json").read_text())
        tasks = suite["tasks"]
        self.assertEqual(len(tasks), 26)
        ids = [t["id"] for t in tasks]
        self.assertEqual(len(ids), len(set(ids)))

        expected_phases = {
            "control",
            "phase-2-search",
            "phase-3-map",
            "phase-4-structured",
            "phase-5-render",
            "phase-6-markdown",
        }
        self.assertEqual({t.get("phase") for t in tasks}, expected_phases)

        forbidden_rx = re.compile(
            r"\b(speedread|mcp|skeleton|outline|trace|read_file|run_command)\b",
            re.I,
        )
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            for idx, task in enumerate(tasks):
                self.assertTrue(task.get("category"), task["id"])
                self.assertTrue(task.get("repo"), task["id"])
                self.assertEqual(adoption.prompt_violations(task["prompt"]), [], task["id"])
                self.assertIsNone(forbidden_rx.search(task["prompt"]), task["id"])
                self.assertTrue(task.get("graders"), task["id"])
                for pat in task["graders"]:
                    re.compile(pat, re.I)
                for pat in task.get("forbidden", []):
                    re.compile(pat, re.I)
                score, passed, hits = agy_eval.grade(task, task["reference"])
                self.assertTrue(passed, f"{task['id']} reference failed hits={hits}")
                self.assertEqual(score, 1.0)
                if task.get("fixtures"):
                    ws = tmp / f"fx-{idx}"
                    ws.mkdir()
                    staged = agy_eval.stage_task_fixtures(ws, task["fixtures"], repo_root=REPO)
                    self.assertTrue(all(p.is_file() for p in staged))

        search_text = (REPO / "src" / "search.rs").read_text()
        self.assertIn("pub fn choose_auto(", search_text)
        self.assertIn("choose_auto(", search_text)
        self.assertIn("fn choose_auto_boundary_is_the_closed_inequality()", search_text)
        lib_mods = re.findall(r"^pub mod \w+;", (REPO / "src" / "lib.rs").read_text(), re.M)
        self.assertEqual(len(lib_mods), 26)
        self.assertIn("mimalloc::MiMalloc", (REPO / "src" / "main.rs").read_text())
        self.assertIn(
            "memory_a_request_freed_is_returned_to_the_system",
            (REPO / "docs" / "specs" / "02-bounded-discovery.md").read_text(),
        )
        self.assertIn("1455 ms", (REPO / "docs" / "specs" / "eval.md").read_text())
        self.assertIn("0.2.0-netbrah.2", (REPO / "docs" / "specs" / "07-distribution.md").read_text())
        self.assertIn("--cwd", (REPO / "docs" / "specs" / "01-path-and-scope-contract.md").read_text())


class EndToEndDryRunTests(unittest.TestCase):
    def test_run_trial_summarize_and_markdown_with_stub_agy(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            stub = tmp / "fake_agy.py"
            stub.write_text(textwrap.dedent("""\
                #!/usr/bin/env python3
                import json, sys
                from pathlib import Path
                has_hooks = (Path.cwd() / ".agents" / "plugins" / "speedread-eval" / "hooks.json").exists()
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 0, "step_type": "agent_response", "state": "DONE",
                }}))
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 1, "step_type": "tool", "state": "DONE",
                    "tool_name": "mcp_speedread-eval_speedread_read" if has_hooks else "read_file",
                    "tool_info": {
                        "name": "mcp_speedread-eval_speedread_read" if has_hooks else "read_file",
                        "parameters": {"targets": ["src/search.rs"]},
                        "output": "ok",
                    },
                }}))
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 2, "step_type": "agent_response", "state": "DONE",
                }}))
                print(json.dumps({"event": "result", "result": {
                    "conversation_id": "c-1",
                    "status": "SUCCESS",
                    "response": "choose_auto line 128; AUTO_MAX_SYMBOLS = 3 line 58; AUTO_BUDGET_PERCENT = 25 line 59.",
                    "duration_seconds": 1.5,
                    "num_turns": 1,
                    "usage": {"input_tokens": 500, "output_tokens": 20, "thinking_tokens": 10, "cache_read_tokens": 300, "total_tokens": 520},
                }}))
            """))
            stub.chmod(0o755)
            overlay = tmp / "overlay"
            overlay.mkdir()
            (overlay / "hooks.json").write_text("{}\n")

            out_dir = tmp / "out"
            (out_dir / "transcripts").mkdir(parents=True)
            task = json.loads((HERE / "agy_scoped_tasks.json").read_text())["tasks"][0]
            args = agy_eval.build_arg_parser().parse_args([
                "--overlay-dir", str(overlay),
                "--model", "gemini-4-carbon-low",
                "--out", str(out_dir),
            ])
            recs = [
                agy_eval.run_trial(task, "baseline", 0, args, out_dir, REPO, agy_bin=str(stub)),
                agy_eval.run_trial(task, "plugin", 0, args, out_dir, REPO, agy_bin=str(stub)),
            ]
            self.assertTrue(recs[0]["pass"])
            self.assertFalse(recs[0]["used_speedread"])
            self.assertEqual(recs[0]["native_steps"], 1)
            self.assertEqual(recs[0]["model_calls"], 2)
            self.assertTrue(recs[1]["pass"])
            self.assertTrue(recs[1]["used_speedread"])
            self.assertEqual(recs[1]["speedread_steps"], 1)
            self.assertEqual(recs[1]["model_calls"], 2)

            summary = agy_eval.summarize(recs, [task])
            self.assertEqual(summary["conditions"]["baseline"]["pass_rate"], 1.0)
            self.assertEqual(summary["conditions"]["baseline"]["model_calls"], 2.0)
            self.assertEqual(summary["conditions"]["plugin"]["used_speedread"], 1.0)
            self.assertEqual(summary["conditions"]["plugin"]["speedread_share"], 1.0)
            md = agy_eval.markdown(summary, {
                "model": "gemini-4-carbon-low", "tasks": 1, "trials": 1, "date": "2026-12-10",
            })
            self.assertIn("Pass rate", md)
            self.assertIn("Model calls", md)
            self.assertIn("Cache read tokens", md)
            self.assertIn("Truncations (total)", md)
            self.assertIn("src-search-choose-auto", md)

    def test_parallel_jobs_bench_candidate_and_bootstrap_end_to_end(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            default_repo = tmp / "speedread"
            (default_repo / "src").mkdir(parents=True)
            (default_repo / "src" / "lib.rs").write_text("pub fn ok() {}\n")
            plugin_src = default_repo / "plugins" / "speedread-netbrah"
            (plugin_src / ".antigravity-plugin").mkdir(parents=True)
            (plugin_src / ".antigravity-plugin" / "plugin.json").write_text('{"name":"speedread-netbrah"}\n')
            (plugin_src / "mcp_config.json").write_text(json.dumps({
                "mcpServers": {
                    "speedread": {
                        "command": "sh",
                        "args": ["speedread.sh", "mcp"],
                        "tools": {"read": {"eager": True}},
                    }
                }
            }) + "\n")

            bench = tmp / "bench"
            (bench / "repo-a").mkdir(parents=True)
            (bench / "repo-a" / "main.py").write_text("VALUE = 42\n")

            cand_bin = tmp / "fake-candidate"
            cand_bin.write_text("#!/bin/sh\nexit 0\n")
            cand_bin.chmod(0o755)

            stub = tmp / "fake_agy.py"
            stub.write_text(textwrap.dedent("""\
                #!/usr/bin/env python3
                import json, time
                from pathlib import Path
                time.sleep(0.03)
                cfg = json.loads((Path.cwd() / ".agents" / "plugins" / "speedread-eval" / "mcp_config.json").read_text())
                is_cand = "SPEEDREAD_BIN" in (cfg["mcpServers"]["speedread"].get("env") or {})
                has_fx = (Path.cwd() / "logs" / "sample.log").is_file()
                out_text = "ok" if is_cand else "The tool's output was truncated"
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 0, "step_type": "agent_response", "state": "DONE",
                }}))
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 1, "step_type": "tool", "state": "DONE",
                    "tool_name": "mcp_speedread-eval_speedread_read",
                    "tool_info": {
                        "name": "mcp_speedread-eval_speedread_read",
                        "parameters": {"targets": ["main.py"]},
                        "output": out_text,
                    },
                }}))
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 2, "step_type": "agent_response", "state": "DONE",
                }}))
                resp = "E_FX" if has_fx else "VALUE=42"
                print(json.dumps({"event": "result", "result": {
                    "conversation_id": "c-par",
                    "status": "SUCCESS",
                    "response": resp,
                    "duration_seconds": 1.0 if is_cand else 2.0,
                    "num_turns": 1,
                    "usage": {
                        "input_tokens": 400 if is_cand else 1000,
                        "output_tokens": 20,
                        "thinking_tokens": 5,
                        "cache_read_tokens": 100,
                        "total_tokens": 420 if is_cand else 1020,
                    },
                }}))
            """))
            stub.chmod(0o755)

            tasks = [
                {
                    "id": "t-repo-a",
                    "phase": "control",
                    "repo": "repo-a",
                    "category": "control: py",
                    "prompt": "What is VALUE in main.py?",
                    "graders": ["42"],
                    "reference": "VALUE=42",
                },
                {
                    "id": "t-fixture",
                    "phase": "phase-4-structured",
                    "repo": "speedread",
                    "category": "structured: log",
                    "prompt": "Find error code in logs/sample.log.",
                    "graders": ["E_FX"],
                    "reference": "E_FX",
                    "fixtures": {"logs/sample.log": "ERROR E_FX\n"},
                },
            ]
            out_dir = tmp / "out"
            (out_dir / "transcripts").mkdir(parents=True)
            args = agy_eval.build_arg_parser().parse_args([
                "--bench", str(bench),
                "--conditions", "plugin,candidate",
                "--candidate-bin", str(cand_bin),
                "--jobs", "2",
                "--trials", "1",
                "--out", str(out_dir),
            ])
            recs = agy_eval.run_suite(
                tasks, ["plugin", "candidate"], args, out_dir, default_repo, agy_bin=str(stub)
            )
            self.assertEqual(len(recs), 4)
            self.assertEqual(
                [(r["task"], r["condition"]) for r in recs],
                [
                    ("t-repo-a", "plugin"),
                    ("t-repo-a", "candidate"),
                    ("t-fixture", "plugin"),
                    ("t-fixture", "candidate"),
                ],
            )
            self.assertTrue(all(r["pass"] for r in recs))
            self.assertEqual(len((out_dir / "trials.jsonl").read_text().splitlines()), 4)
            self.assertEqual(sum(r["truncations"] for r in recs if r["condition"] == "plugin"), 2)
            self.assertEqual(sum(r["truncations"] for r in recs if r["condition"] == "candidate"), 0)

            summary = agy_eval.summarize(recs, tasks, bootstrap_n=500, bootstrap_seed=7)
            self.assertEqual(summary["bootstrap"]["baseline"], "plugin")
            cand_boot = summary["bootstrap"]["comparisons"]["candidate"]
            self.assertAlmostEqual(cand_boot["input_tokens"]["ratio_medians"], 0.4)
            self.assertAlmostEqual(cand_boot["input_tokens"]["ratio_means"], 0.4)
            self.assertEqual(cand_boot["input_tokens"]["lower_on_tasks"], 2)
            self.assertEqual(cand_boot["input_tokens"]["paired_tasks"], 2)
            self.assertEqual(cand_boot["duration_seconds"]["lower_on_tasks"], 2)
            self.assertIn("control", summary["phases"])
            self.assertIn("phase-4-structured", summary["phases"])
            self.assertIn("control: py", summary["categories"])

            md = agy_eval.markdown(summary, {
                "model": "gemini-4-carbon-low", "tasks": 2, "trials": 1, "date": "2026-12-10",
            })
            self.assertIn("## Bootstrap 95% CI vs `plugin`", md)
            self.assertIn("## Per phase", md)
            self.assertIn("## Per category", md)
            self.assertIn("phase-4-structured", md)
            self.assertIn("Truncations (total)", md)


class BootstrapStatsTests(unittest.TestCase):
    def _rec(self, task, cond, inp, mcalls, tcalls, dur, phase="control", cat="c1", trunc=0):
        return {
            "task": task,
            "phase": phase,
            "category": cat,
            "condition": cond,
            "trial": 0,
            "pass": True,
            "score": 1.0,
            "used_speedread": cond != "baseline",
            "speedread_share": 1.0 if cond != "baseline" else 0.0,
            "speedread_steps": tcalls if cond != "baseline" else 0,
            "native_steps": 0 if cond != "baseline" else tcalls,
            "shell_steps": 0,
            "tool_calls": tcalls,
            "model_calls": mcalls,
            "num_turns": 1,
            "input_tokens": inp,
            "cache_read_tokens": 0,
            "output_tokens": 50,
            "thinking_tokens": 0,
            "total_tokens": inp + 50,
            "duration_seconds": dur,
            "wall_s": dur,
            "hook_overwrites": 0,
            "hook_denials": 0,
            "truncations": trunc,
        }

    def test_bootstrap_ci_bounds_determinism_and_baseline_selection(self):
        tasks = [
            {"id": "t1", "phase": "control", "category": "c1"},
            {"id": "t2", "phase": "control", "category": "c1"},
            {"id": "t3", "phase": "phase-2-search", "category": "c2"},
        ]
        recs = [
            self._rec("t1", "baseline", 1000, 4, 4, 4.0),
            self._rec("t2", "baseline", 2000, 6, 6, 8.0),
            self._rec("t3", "baseline", 3000, 8, 8, 12.0, phase="phase-2-search", cat="c2"),
            self._rec("t1", "plugin", 500, 2, 2, 2.0),
            self._rec("t2", "plugin", 1000, 3, 3, 4.0),
            self._rec("t3", "plugin", 3500, 8, 9, 10.0, phase="phase-2-search", cat="c2"),
        ]
        s1 = agy_eval.summarize(recs, tasks, bootstrap_n=800, bootstrap_seed=42)
        s2 = agy_eval.summarize(recs, tasks, bootstrap_n=800, bootstrap_seed=42)
        self.assertEqual(s1["bootstrap"], s2["bootstrap"])
        self.assertEqual(s1["bootstrap"]["baseline"], "baseline")
        pm = s1["bootstrap"]["comparisons"]["plugin"]
        for key in ("input_tokens", "model_calls", "tool_calls", "duration_seconds"):
            m = pm[key]
            lo, hi = m["ratio_medians_ci"]
            self.assertLessEqual(lo, m["ratio_medians"])
            self.assertLessEqual(m["ratio_medians"], hi)
            mlo, mhi = m["ratio_means_ci"]
            self.assertLessEqual(mlo, m["ratio_means"])
            self.assertLessEqual(m["ratio_means"], mhi)
        self.assertEqual(pm["input_tokens"]["lower_on_tasks"], 2)
        self.assertEqual(pm["input_tokens"]["paired_tasks"], 3)
        self.assertEqual(pm["duration_seconds"]["lower_on_tasks"], 3)

        single = agy_eval.summarize(
            [r for r in recs if r["condition"] == "plugin"], tasks, bootstrap_n=200
        )
        self.assertNotIn("bootstrap", single)

        override = agy_eval.summarize(
            recs, tasks, baseline_condition="plugin", bootstrap_n=200, bootstrap_seed=0
        )
        self.assertEqual(override["bootstrap"]["baseline"], "plugin")
        self.assertIn("baseline", override["bootstrap"]["comparisons"])


class HardeningRegressionTests(unittest.TestCase):
    def _ndjson(self, events):
        return "\n".join(json.dumps(e) for e in events) + "\n"

    def test_p1_stream_parser_in_flight_zero_ids_turns_params_and_deltas(self):
        active_only = self._ndjson([
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "ACTIVE", "step_id": 0, "tool_name": "read_file",
                "tool_info": {"name": "read_file", "parameters": {"Path": "src/lib.rs"}},
            }},
        ])
        self.assertEqual(agy_eval.parse_agy_stream(active_only)["calls"], [])
        self.assertEqual(adoption.calls_from_agy(active_only), [])

        zero_id_stream = self._ndjson([
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "ACTIVE", "step_id": 0, "tool_name": "run_command",
                "tool_info": {"name": "run_command", "parameters": {"CommandLine": "rg foo src"}},
            }},
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "ERROR", "step_id": 0, "tool_name": "run_command",
                "tool_info": {"name": "run_command", "output": "Tool call denied by PreToolUse hook"},
            }},
            {"event": "step_update", "step_update": {
                "step_type": "agent_response", "step_id": 0, "state": "DONE", "text": "turn1",
            }},
            {"event": "step_update", "step_update": {
                "step_type": "agent_response", "step_id": 0, "state": "DONE", "text": "turn1",
            }},
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "DONE", "step_id": 0, "tool_name": "read_file",
                "tool_info": {"name": "read_file", "parameters": "[1, 2]"},
            }},
        ])
        parsed = agy_eval.parse_agy_stream(zero_id_stream)
        self.assertEqual(len(parsed["calls"]), 2)
        self.assertEqual(parsed["calls"][0]["args"], {"CommandLine": "rg foo src"})
        self.assertEqual(parsed["calls"][1]["args"], {"_raw": "[1, 2]"})
        self.assertEqual(parsed["model_calls"], 1)
        self.assertEqual(
            [{"tool": c["tool"], "args": c["args"]} for c in parsed["calls"]],
            adoption.calls_from_agy(zero_id_stream),
        )

        tc_stream = self._ndjson([
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "DONE", "step_index": 0, "tool_name": "read_file",
                "tool_info": {"name": "read_file", "tool_call_id": "tc-1", "parameters": {"Path": "a.rs"}},
            }},
            {"event": "step_update", "step_update": {
                "step_type": "tool", "state": "DONE", "step_index": 0, "tool_name": "run_command",
                "tool_info": {"name": "run_command", "tool_call_id": "tc-2", "parameters": {"CommandLine": "rg x"}},
            }},
        ])
        self.assertEqual(len(agy_eval.parse_agy_stream(tc_stream)["calls"]), 2)
        self.assertEqual(len(adoption.calls_from_agy(tc_stream)), 2)

        delta_only = self._ndjson([
            {"event": "text_delta", "text": "Line 128; "},
            {"event": "text_delta", "text_delta": {"text": "FnMut."}},
            {"event": "result", "result": {"status": "SUCCESS", "response": "   \n"}},
        ])
        self.assertEqual(agy_eval.parse_agy_stream(delta_only)["answer"], "Line 128; FnMut.")
        self.assertEqual(adoption.calls_from_agy(delta_only), [])

        su_delta = self._ndjson([
            {"event": "step_update", "step_update": {
                "step_type": "agent_response", "step_index": 0, "state": "ACTIVE", "text_delta": "Early narration ",
            }},
            {"event": "step_update", "step_update": {
                "step_type": "tool", "step_index": 1, "state": "DONE", "tool_name": "read_file",
                "parameters": {"Path": "src/lib.rs"},
                "tool_info": {"name": "read_file", "parameters": None},
            }},
            {"event": "step_update", "step_update": {
                "step_type": "agent_response", "step_index": 2, "state": "ACTIVE", "text_delta": "Part 1 ",
            }},
            {"event": "step_update", "step_update": {
                "step_type": "agent_response", "step_index": 2, "state": "DONE", "text_delta": "Part 2",
            }},
        ])
        su_parsed = agy_eval.parse_agy_stream(su_delta)
        self.assertEqual(su_parsed["answer"], "Part 1 Part 2")
        self.assertEqual(su_parsed["calls"][0]["args"], {"Path": "src/lib.rs"})

    def test_p2_global_shadow_nested_strip_rebrand_and_containment(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            fake_home = tmp / "home"
            rtk_dir = fake_home / ".gemini" / "config" / "plugins" / "rtk"
            rtk_dir.mkdir(parents=True)
            (rtk_dir / "plugin.json").write_text('{"name":"rtk","version":"1.0.0"}\n')
            (rtk_dir / "hooks.json").write_text('{"rtk":{}}\n')

            outside = tmp / "outside"
            outside.mkdir()
            secret = outside / "secret.txt"
            secret.write_text("SECRET\n")

            repo = tmp / "repo"
            (repo / "src" / "nested" / ".agents" / "rules").mkdir(parents=True)
            (repo / "src" / "nested" / "AGENTS.md").write_text("bias\n")
            (repo / "src" / "nested" / ".mcp.json").write_text("{}\n")
            (repo / "src" / "nested" / ".agents" / "rules" / "r.md").write_text("bias\n")
            os.symlink(secret, repo / "link_secret.txt")
            os.symlink(outside, repo / "link_outside")

            overlay = tmp / "overlay"
            (overlay / "scripts").mkdir(parents=True)
            (overlay / "scripts" / "extra.sh").write_text("echo mcp_speedread-netbrah_speedread_read\n")
            (overlay / "skills" / "speedread").mkdir(parents=True)
            (overlay / "skills" / "speedread" / "SKILL.md").write_text("Call mcp_speedread-netbrah_speedread_search\n")

            fake_bin = tmp / "sr-bin"
            fake_bin.write_text("#!/bin/sh\nexit 0\n")
            fake_bin.chmod(0o755)

            old_home = os.environ.get("HOME")
            os.environ["HOME"] = str(fake_home)
            try:
                ws = agy_eval.prepare_workspace(
                    repo,
                    "candidate",
                    overlay_dir=overlay,
                    candidate_bin=fake_bin,
                    root_dir=tmp,
                    plugin_source_dir=REPO / "plugins" / "speedread-netbrah",
                )
            finally:
                if old_home is None:
                    os.environ.pop("HOME", None)
                else:
                    os.environ["HOME"] = old_home

            rtk_shadow = ws / ".agents" / "plugins" / "rtk"
            self.assertTrue((rtk_shadow / ".antigravity-plugin" / "plugin.json").is_file())
            self.assertTrue((rtk_shadow / "plugin.json").is_file())
            self.assertFalse((rtk_shadow / "hooks.json").exists())
            self.assertFalse((ws / "src" / "nested" / "AGENTS.md").exists())
            self.assertFalse((ws / "src" / "nested" / ".mcp.json").exists())
            self.assertFalse((ws / "src" / "nested" / ".agents").exists())

            eval_dst = ws / ".agents" / "plugins" / "speedread-eval"
            self.assertFalse((eval_dst / "mcp.json").exists())
            self.assertFalse((eval_dst / ".mcp.json").exists())
            self.assertNotIn("mcp_speedread-netbrah_speedread_", (eval_dst / "scripts" / "extra.sh").read_text())
            self.assertNotIn("mcp_speedread-netbrah_speedread_", (eval_dst / "skills" / "speedread" / "SKILL.md").read_text())

            for bad_fx in (
                {"a.txt": {"from": "../outside/secret.txt"}},
                {"a.txt": {"from": str(secret)}},
                {"a.txt": {"from": "link_secret.txt"}},
                {"a.txt": {"from": "."}},
                {"a.txt": {"from": ""}},
                {"link_outside/pwn.txt": "x"},
                {"link_secret.txt": "x"},
                {".": "x"},
                {"": "x"},
            ):
                with self.assertRaises(ValueError):
                    agy_eval.stage_task_fixtures(ws, bad_fx, repo_root=repo)

            broken = ws / ".agents" / "plugins" / "broken-shadow"
            os.symlink(tmp / "does-not-exist", broken)
            agy_eval._write_plugin_shadow(broken, "broken-shadow")
            self.assertTrue((broken / ".antigravity-plugin" / "plugin.json").is_file())

    def test_p3_native_wrapper_and_shell_edge_cases(self):
        for tool in ("read_file", "view_file", "grep_search", "find_by_name", "list_dir"):
            self.assertEqual(adoption.classify_call(tool, {"Path": "src/lib.rs"}), "native")
        for leaf in ("read", "search", "map", "trace"):
            self.assertEqual(
                adoption.classify_call("call_mcp_tool", {"ServerName": "speedread-eval", "ToolName": leaf}),
                "speedread",
            )
        self.assertEqual(adoption.split_segments('echo "\\\\" && rg foo'), ['echo "\\\\"', "rg foo"])
        self.assertEqual(adoption.classify_shell('echo "\\\\" && rg foo'), "shell")
        self.assertEqual(adoption.classify_shell("sed --in-place=.bak 's/a/b/' f"), "other")
        self.assertEqual(adoption.classify_shell("env rg foo src"), "shell")
        self.assertEqual(adoption.classify_shell("/usr/bin/env rg foo src"), "shell")
        self.assertEqual(adoption.classify_shell(r"rg \' src && pytest"), "other")
        self.assertEqual(adoption.classify_shell("cat foo && make -j4"), "other")
        self.assertEqual(adoption.classify_shell('cat foo | python3 -c "import sys; print(sys.stdin.read())"'), "shell")

    def test_p4_paired_clustered_bootstrap_and_token_conservation(self):
        tasks = [{"id": f"t-{i}", "phase": "control", "category": "c"} for i in range(8)]
        recs = []
        for i, t in enumerate(tasks):
            base_v = 1000 if i < 4 else 101000
            cand_v = int(round(0.9 * base_v))
            for r in range(3):
                recs.append({
                    "task": t["id"], "phase": "control", "category": "c", "condition": "baseline",
                    "trial": None if (i == 0 and r == 0) else r, "pass": True, "score": 1.0, "used_speedread": False,
                    "input_tokens": base_v, "cache_read_tokens": 0, "output_tokens": 50,
                    "total_tokens": base_v + 50, "tool_calls": 0 if i < 5 else 10,
                    "model_calls": 2, "duration_seconds": 5.0,
                })
                recs.append({
                    "task": t["id"], "phase": "control", "category": "c", "condition": "candidate",
                    "trial": r, "pass": True, "score": 1.0, "used_speedread": True,
                    "input_tokens": cand_v, "cache_read_tokens": 0, "output_tokens": 50,
                    "total_tokens": cand_v + 50, "tool_calls": 10,
                    "model_calls": 2, "duration_seconds": None if i < 3 else 1.0,
                })
        recs.append({
            "task": "outside-suite", "phase": "control", "category": "c", "condition": "candidate",
            "trial": 0, "pass": True, "score": 1.0, "used_speedread": True,
            "input_tokens": None, "cache_read_tokens": None, "output_tokens": None,
            "total_tokens": None, "tool_calls": 0, "model_calls": 0, "duration_seconds": None,
        })
        boot = agy_eval.bootstrap_compare(recs, tasks, ["baseline", "candidate"], n=500, seed=0)
        m_in = boot["comparisons"]["candidate"]["input_tokens"]
        self.assertAlmostEqual(m_in["ratio_means_ci"][1], 0.9)
        self.assertAlmostEqual(m_in["ratio_medians_ci"][1], 0.9)

        m_tc = boot["comparisons"]["candidate"]["tool_calls"]
        self.assertIsNone(m_tc["ratio_medians"])
        self.assertIsNone(m_tc["ratio_medians_ci"])
        self.assertGreater(m_tc["dropped_resamples"], 0)

        m_dur = boot["comparisons"]["candidate"]["duration_seconds"]
        self.assertEqual(m_dur["missing_candidate"], 9)
        self.assertEqual(m_dur["missing_trials"], 9)

        self.assertEqual(
            agy_eval._rec_total_input({
                "input_tokens": 4986, "cache_read_tokens": 21838, "output_tokens": 500, "total_tokens": 5486,
            }),
            26824,
        )
        self.assertEqual(
            agy_eval._rec_total_input({
                "input_tokens": 15896, "cache_read_tokens": 10919, "output_tokens": 500, "total_tokens": 16396,
            }),
            26815,
        )
        self.assertIsNone(
            agy_eval._rec_total_input({
                "input_tokens": None, "cache_read_tokens": 8000, "output_tokens": 500, "total_tokens": None,
            })
        )
        self.assertEqual(
            agy_eval._rec_total_input({
                "input_tokens": 2000, "cache_read_tokens": None, "output_tokens": 100, "total_tokens": 2100,
            }),
            2000,
        )
        self.assertEqual(
            agy_eval._rec_total_input({
                "total_input_tokens": 26824, "input_tokens": 4986, "cache_read_tokens": 21838, "output_tokens": 500, "total_tokens": 5486,
            }),
            26824,
        )

    def test_p5_grade_forbidden_and_case_sensitivity(self):
        task = {
            "graders": ["auth\\.go", "(?-i:\\bScaffold\\b)"],
            "forbidden": [
                "(?<!other than )\\bcontext\\.go\\b",
                "(?<![A-Za-z0-9_./-])(?!(?:auth|context)\\.go\\b)[A-Za-z0-9_./-]+\\.go\\b",
            ],
        }
        self.assertEqual(agy_eval.grade(task, "auth.go defines Scaffold")[:2], (1.0, True))
        self.assertEqual(
            agy_eval.grade(
                task,
                "Other than `context.go`, [auth.go](file:///private/var/tmp/ws/auth.go#L1) defines `Scaffold`.",
            )[:2],
            (1.0, True),
        )
        self.assertEqual(agy_eval.grade(task, "auth.go mentions scaffold.py")[:2], (0.5, False))
        self.assertEqual(agy_eval.grade(task, "auth.go, auth_test.go, Scaffold")[:2], (0.0, False))


if __name__ == "__main__":
    unittest.main()
