#!/usr/bin/env python3

import json
import os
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
        for leaf in ("read", "search", "map"):
            name = f"mcp_speedread-netbrah_speedread_{leaf}"
            self.assertEqual(adoption.speedread_leaf(name), leaf)
            self.assertTrue(adoption.is_counted_speedread_tool(name))
            self.assertEqual(self.kind(name), "speedread")
        self.assertEqual(adoption.speedread_leaf("mcp_custom-plugin_speedread_read"), "read")
        self.assertTrue(adoption.is_counted_speedread_tool("mcp_custom-plugin_speedread_read"))
        self.assertEqual(self.kind("mcp_custom-plugin_speedread_search"), "speedread")
        self.assertEqual(adoption.speedread_leaf("mcp_speedread-netbrah_speedread_trace"), "trace")
        self.assertFalse(adoption.is_counted_speedread_tool("mcp_speedread-netbrah_speedread_trace"))
        self.assertEqual(self.kind("mcp_speedread-netbrah_speedread_trace"), "other")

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
            {"tool": "read_file", "args": {"Path": "src/lib.rs"}},
            {"tool": "run_command", "args": {"CommandLine": "cat src/lib.rs"}},
            {"tool": "edit_file", "args": {"Path": "src/lib.rs"}},
        ]
        s = adoption.summarize_calls(calls)
        self.assertTrue(s["used_speedread"])
        self.assertEqual(s["speedread_steps"], 2)
        self.assertEqual(s["native_steps"], 1)
        self.assertEqual(s["shell_steps"], 1)
        self.assertEqual(s["other_steps"], 2)
        self.assertEqual(s["code_read_steps"], 4)
        self.assertAlmostEqual(s["speedread_share"], 0.5)
        self.assertEqual(s["other_speedread_calls"], 1)
        self.assertEqual(s["other_speedread_tools"], ["mcp_speedread-netbrah_speedread_trace"])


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
            (plugin_src / "rules" / "speedread.md").write_text("---\ntrigger: always_on\n---\n")
            (plugin_src / "hooks.json").write_text('{"speedread-read-guard":{}}\n')
            (plugin_src / "scripts").mkdir(parents=True)
            (plugin_src / "scripts" / "agy_pre_tool_use.py").write_text("#!/usr/bin/env python3\n")
            (plugin_src / "skills" / "speedread" / "scripts").mkdir(parents=True)
            (plugin_src / "skills" / "speedread" / "scripts" / "speedread.sh").write_text("#!/bin/sh\n")

            overlay = tmp / "overlay"
            (overlay / "rules").mkdir(parents=True)
            (overlay / "scripts").mkdir(parents=True)
            (overlay / "mcp_config.json").write_text('{"mcpServers":{"speedread":{"overlaid":true}}}\n')
            (overlay / "rules" / "speedread.md").write_text("# speedread rule\n")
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
            self.assertEqual(meta["version"], "0.2.1-netbrah.99")
            self.assertFalse((base_plug / "mcp_config.json").exists())
            self.assertFalse((base_plug / "rules").exists())
            self.assertFalse((base_plug / "hooks.json").exists())
            self.assertFalse((base_plug / "skills").exists())

            ws_avail = agy_eval.prepare_workspace(fake_repo, "available", overlay_dir=overlay, root_dir=tmp)
            avail_plug = ws_avail / ".agents" / "plugins" / "speedread-netbrah"
            avail_mcp = json.loads((avail_plug / "mcp_config.json").read_text())
            self.assertNotIn("tools", avail_mcp["mcpServers"]["speedread"])
            self.assertFalse((avail_plug / "hooks.json").exists())
            self.assertFalse((avail_plug / "rules").exists())
            self.assertFalse((avail_plug / "scripts").exists())
            self.assertTrue((avail_plug / "skills" / "speedread" / "scripts" / "speedread.sh").is_file())

            ws_plug = agy_eval.prepare_workspace(fake_repo, "plugin", overlay_dir=overlay, root_dir=tmp)
            plug_dst = ws_plug / ".agents" / "plugins" / "speedread-netbrah"
            self.assertTrue(json.loads((plug_dst / "mcp_config.json").read_text())["mcpServers"]["speedread"]["overlaid"])
            self.assertTrue((plug_dst / "rules" / "speedread.md").is_file())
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
            plug_dst = ws_ext / ".agents" / "plugins" / "speedread-netbrah"
            self.assertTrue((plug_dst / "mcp_config.json").is_file())
            self.assertFalse((plug_dst / "hooks.json").exists())

            before = set(tmp.iterdir())
            with self.assertRaises(FileNotFoundError):
                agy_eval.prepare_workspace(
                    ext_repo, "plugin", overlay_dir=tmp / "missing-overlay", root_dir=tmp
                )
            self.assertEqual(set(tmp.iterdir()), before)


class TasksAndGradingTests(unittest.TestCase):
    def test_scoped_tasks_are_unprompted_and_match_repo_facts(self):
        suite = json.loads((HERE / "agy_scoped_tasks.json").read_text())
        self.assertEqual(len(suite["tasks"]), 3)
        for task in suite["tasks"]:
            self.assertEqual(adoption.prompt_violations(task["prompt"]), [], task["id"])
            score, passed, hits = agy_eval.grade(task, task["reference"])
            self.assertTrue(passed, f"{task['id']} reference failed hits={hits}")
            self.assertEqual(score, 1.0)

        search_lines = (REPO / "src" / "search.rs").read_text().splitlines()
        self.assertIn("AUTO_MAX_SYMBOLS: usize = 3", search_lines[56])
        self.assertIn("AUTO_BUDGET_PERCENT: usize = 25", search_lines[57])
        self.assertIn("pub fn choose_auto(", search_lines[126])
        self.assertIn("MAX_HITS_PER_FILE: usize = 400", search_lines[247])
        self.assertIn("MAX_GROUP_BYTES: usize = 1 << 20", search_lines[249])
        self.assertIn("allocation limit", search_lines[286])

        read_lines = (REPO / "src" / "read.rs").read_text().splitlines()
        self.assertIn("const MIN_ITEM: usize = 80", read_lines[1231])

        json_lines = (REPO / "src" / "json.rs").read_text().splitlines()
        self.assertIn("MAX_GROUP_BYTES", json_lines[207])
        self.assertIn("MAX_GROUP_BYTES", json_lines[256])

        struct_lines = (REPO / "src" / "structural.rs").read_text().splitlines()
        self.assertIn("MAX_GROUP_BYTES", struct_lines[472])
        self.assertIn("MAX_GROUP_BYTES", struct_lines[736])


class EndToEndDryRunTests(unittest.TestCase):
    def test_run_trial_summarize_and_markdown_with_stub_agy(self):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            stub = tmp / "fake_agy.py"
            stub.write_text(textwrap.dedent("""\
                #!/usr/bin/env python3
                import json, sys
                from pathlib import Path
                has_hooks = (Path.cwd() / ".agents" / "plugins" / "speedread-netbrah" / "hooks.json").exists()
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 0, "step_type": "agent_response", "state": "DONE",
                }}))
                print(json.dumps({"event": "step_update", "step_update": {
                    "step_index": 1, "step_type": "tool", "state": "DONE",
                    "tool_name": "mcp_speedread-netbrah_speedread_read" if has_hooks else "read_file",
                    "tool_info": {
                        "name": "mcp_speedread-netbrah_speedread_read" if has_hooks else "read_file",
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
                    "response": "choose_auto line 127; AUTO_MAX_SYMBOLS = 3 line 57; AUTO_BUDGET_PERCENT = 25 line 58.",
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
            self.assertIn("src-search-choose-auto", md)


if __name__ == "__main__":
    unittest.main()
