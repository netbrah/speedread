#!/usr/bin/env python3
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
PLUGIN_DIR = REPO_ROOT / "plugins" / "speedread-netbrah"
HOOK_SCRIPT = PLUGIN_DIR / "scripts" / "agy_pre_tool_use.py"


def load_hook_module():
    prev = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    try:
        spec = importlib.util.spec_from_file_location("agy_pre_tool_use", HOOK_SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod
    finally:
        sys.dont_write_bytecode = prev


class TestAntigravityConfigFiles(unittest.TestCase):
    def test_mcp_config_preserves_launcher_and_eager_tools(self):
        cfg = json.loads((PLUGIN_DIR / "mcp_config.json").read_text())
        srv = cfg["mcpServers"]["speedread"]
        self.assertEqual(srv["command"], "sh")
        self.assertEqual(
            srv["args"],
            [
                "${PLUGIN_ROOT}/skills/speedread/scripts/speedread.sh",
                "mcp",
                "--unrestricted",
                "--no-cwd-root",
                "--budget",
                "2800",
                "--max-budget",
                "3200",
            ],
        )
        self.assertEqual(
            srv["tools"],
            {
                "read": {"eager": True},
                "search": {"eager": True},
                "map": {"eager": True},
                "trace": {"eager": True},
            },
        )

    def test_hooks_json_schema_and_matcher(self):
        cfg = json.loads((PLUGIN_DIR / "hooks.json").read_text())
        self.assertIn("speedread-read-guard", cfg)
        self.assertNotIn("hooks", cfg)
        entries = cfg["speedread-read-guard"]["PreToolUse"]
        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0]["matcher"], "read_file")
        handler = entries[0]["hooks"][0]
        self.assertEqual(handler["type"], "command")
        self.assertIsInstance(handler["timeout"], int)
        self.assertGreater(handler["timeout"], 0)

    def test_rules_speedread_md_guardrails_and_cursor_isolation(self):
        self.assertFalse((PLUGIN_DIR / "rules" / "AGENTS.md").exists())
        text = (PLUGIN_DIR / "rules" / "speedread.md").read_text()
        self.assertTrue(text.startswith("---\n"))
        _, fm, body = text.split("---\n", 2)
        self.assertIn("trigger: always_on", fm)
        self.assertIn("description:", fm)
        body_lines = [line for line in body.splitlines() if line and not line.startswith("#")]
        first_sentence = body_lines[0]
        self.assertIn("mcp_speedread-netbrah_speedread_read", first_sentence)
        self.assertIn("mcp_speedread-netbrah_speedread_search", first_sentence)
        self.assertIn("mcp_speedread-netbrah_speedread_map", first_sentence)
        self.assertIn("mcp_speedread-netbrah_speedread_trace", first_sentence)
        self.assertIn("edit_file", body)
        self.assertIn('output="matches"', body)
        self.assertIn('output="auto"', body)
        self.assertIn('output="symbols"', body)
        self.assertIn("code_only=true", body)
        self.assertIn("inline (`→`)", body)
        self.assertIn("(`⋯ ->`)", body)
        self.assertIn("`flow:`", body)
        self.assertNotIn("`links:` trailer", body)
        self.assertIn("base_dir", body)
        self.assertNotIn("call_mcp_tool", body)
        self.assertNotIn("small files", body.lower())
        self.assertNotIn("tiny configs", body.lower())

        cursor_manifest = json.loads((PLUGIN_DIR / ".cursor-plugin" / "plugin.json").read_text())
        self.assertEqual(cursor_manifest.get("rules"), [])


class TestPreToolUseGuard(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_hook_module()

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.ws = Path(self.tmp.name) / "repo"
        self.ws.mkdir()

    def tearDown(self):
        self.tmp.cleanup()

    def _payload(self, path, ws=None, tool="read_file", artifact_dir=None, **extra_args):
        args = {"Path": str(path), **extra_args}
        p = {
            "toolCall": {"name": tool, "args": args},
            "cwd": str(ws or self.ws),
            "workspacePaths": [str(ws or self.ws)],
        }
        if artifact_dir is not None:
            p["artifactDirectoryPath"] = str(artifact_dir)
        return p

    def test_denies_unbounded_over_800_lines(self):
        f = self.ws / "big.go"
        f.write_text("package main\n" * 850)
        res = self.mod.decide(self._payload(f))
        self.assertEqual(res["decision"], "deny")
        self.assertIn("mcp_speedread-netbrah_speedread_read", res["reason"])
        self.assertIn("targets=", res["reason"])

    def test_denies_page_sized_range_on_large_file(self):
        f = self.ws / "big.go"
        f.write_text("package main\n" * 850)
        res = self.mod.decide(self._payload(f, StartLine=1, EndLine=800))
        self.assertEqual(res["decision"], "deny")

    def test_allows_page_sized_range_on_file_within_ceiling(self):
        f = self.ws / "medium.go"
        f.write_text("package main\n" * 600)
        self.assertEqual(
            self.mod.decide(self._payload(f, StartLine=1, EndLine=800)),
            {"decision": "allow"},
        )

    def test_allows_bounded_range_up_to_300_lines(self):
        f = self.ws / "big.go"
        f.write_text("package main\n" * 1200)
        self.assertEqual(
            self.mod.decide(self._payload(f, StartLine=100, EndLine=399)),
            {"decision": "allow"},
        )

    def test_allows_unbounded_file_within_800_lines_and_46kb(self):
        f = self.ws / "ok.go"
        f.write_text("var x = 1\n" * 750)
        self.assertLessEqual(f.stat().st_size, 46_080)
        self.assertEqual(self.mod.decide(self._payload(f)), {"decision": "allow"})

    def test_denies_minified_single_line_over_46kb(self):
        f = self.ws / "bundle.js"
        f.write_text("a" * 60_000)
        self.assertEqual(self.mod.decide(self._payload(f))["decision"], "deny")

    def test_denies_unbounded_tail_past_128kb_with_over_800_lines_left(self):
        f = self.ws / "huge.go"
        f.write_text(("x = " + "a" * 30 + "\n") * 10_000)
        res = self.mod.decide(self._payload(f, StartLine=5000))
        self.assertEqual(res["decision"], "deny")

    def test_allows_unbounded_tail_with_under_800_lines_left(self):
        f = self.ws / "huge.go"
        f.write_text(("x = " + "a" * 30 + "\n") * 10_000)
        self.assertEqual(
            self.mod.decide(self._payload(f, StartLine=9500)),
            {"decision": "allow"},
        )

    def test_allows_byte_offset_and_missing_file(self):
        f = self.ws / "big.go"
        f.write_text("package main\n" * 1200)
        self.assertEqual(
            self.mod.decide(self._payload(f, ByteOffset=0)),
            {"decision": "allow"},
        )
        self.assertEqual(
            self.mod.decide(self._payload(self.ws / "missing.go")),
            {"decision": "allow"},
        )

    def test_allows_non_code_and_multimodal_including_mpeg_ts(self):
        for name, data in [
            ("README.md", b"# doc\n" * 2000),
            ("data.json", b'{"a":1}\n' * 2000),
            ("img.png", b"\x89PNG\r\n\x1a\n" + b"\x00" * 60_000),
            ("clip.ts", b"\x47\x40\x00\x10" + b"\x00" * 60_000),
        ]:
            f = self.ws / name
            f.write_bytes(data)
            self.assertEqual(
                self.mod.decide(self._payload(f)),
                {"decision": "allow"},
                msg=f"expected allow for {name}",
            )

    def test_allows_metadata_artifacts_and_lazy_mcp_schemas(self):
        mcp_dir = Path(self.tmp.name) / ".gemini" / "antigravity-cli" / "mcp" / "speedread"
        mcp_dir.mkdir(parents=True)
        schema = mcp_dir / "trace.py"
        schema.write_text("x = 1\n" * 1000)
        self.assertEqual(
            self.mod.decide(self._payload(schema, ws=mcp_dir.parent.parent)),
            {"decision": "allow"},
        )

        art_dir = self.ws / "artifacts"
        art_dir.mkdir()
        art_py = art_dir / "dump.py"
        art_py.write_text("x = 1\n" * 1000)
        self.assertEqual(
            self.mod.decide(self._payload(art_py, artifact_dir=art_dir)),
            {"decision": "allow"},
        )

        skill = self.ws / "SKILL.md"
        skill.write_text("x\n" * 1000)
        self.assertEqual(self.mod.decide(self._payload(skill)), {"decision": "allow"})

    def test_guards_scratch_workspace_under_dot_gemini_and_artifact_dir(self):
        art_dir = Path(self.tmp.name) / ".gemini" / "antigravity-cli" / "brain" / "id1"
        scratch_ws = art_dir / "scratch" / "repo"
        scratch_ws.mkdir(parents=True)
        inside = scratch_ws / "main.py"
        inside.write_text("x = 1\n" * 900)
        self.assertEqual(
            self.mod.decide(self._payload(inside, ws=scratch_ws, artifact_dir=art_dir))["decision"],
            "deny",
        )

        outside = Path(self.tmp.name) / "outside.py"
        outside.write_text("x = 1\n" * 900)
        self.assertEqual(
            self.mod.decide(self._payload(outside, ws=scratch_ws, artifact_dir=art_dir)),
            {"decision": "allow"},
        )

    def test_multi_root_workspace_suggests_matching_base_dir(self):
        ws2 = Path(self.tmp.name) / "repo-two"
        ws2.mkdir()
        f = ws2 / "big.rs"
        f.write_text("fn f() {}\n" * 900)
        payload = {
            "toolCall": {"name": "read_file", "args": {"Path": str(f)}},
            "cwd": str(self.ws),
            "workspacePaths": [str(self.ws), str(ws2)],
        }
        res = self.mod.decide(payload)
        self.assertEqual(res["decision"], "deny")
        self.assertIn(f'base_dir="{os.path.realpath(ws2)}"', res["reason"])

    def test_escape_hatch_and_fail_open_via_hooks_json_command(self):
        f = self.ws / "big.go"
        f.write_text("package main\n" * 900)
        cmd = json.loads((PLUGIN_DIR / "hooks.json").read_text())[
            "speedread-read-guard"
        ]["PreToolUse"][0]["hooks"][0]["command"]

        p = subprocess.run(
            ["sh", "-c", cmd],
            input=json.dumps(self._payload(f)),
            text=True,
            capture_output=True,
            cwd=PLUGIN_DIR,
            check=True,
        )
        self.assertEqual(json.loads(p.stdout)["decision"], "deny")

        env = {**os.environ, "SPEEDREAD_HOOK_DISABLE": "1"}
        p2 = subprocess.run(
            ["sh", "-c", cmd],
            input=json.dumps(self._payload(f)),
            text=True,
            capture_output=True,
            cwd=PLUGIN_DIR,
            env=env,
            check=True,
        )
        self.assertEqual(json.loads(p2.stdout), {"decision": "allow"})

        p3 = subprocess.run(
            ["sh", "-c", cmd],
            input="{not-valid-json",
            text=True,
            capture_output=True,
            cwd=PLUGIN_DIR,
            check=True,
        )
        self.assertEqual(json.loads(p3.stdout), {"decision": "allow"})

        fallback_cmd = cmd.replace("command -v python3", "false")
        p4 = subprocess.run(
            ["sh", "-c", fallback_cmd],
            input=json.dumps(self._payload(f)),
            text=True,
            capture_output=True,
            cwd=PLUGIN_DIR,
            check=True,
        )
        self.assertEqual(json.loads(p4.stdout), {"decision": "allow"})


if __name__ == "__main__":
    unittest.main()
