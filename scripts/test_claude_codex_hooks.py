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
CLAUDE_HOOK_SCRIPT = PLUGIN_DIR / "scripts" / "claude_pre_tool_use.py"
CODEX_HOOK_SCRIPT = PLUGIN_DIR / "scripts" / "codex_pre_tool_use.py"


def load_module(name: str, path: Path):
    prev = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    try:
        spec = importlib.util.spec_from_file_location(name, path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod
    finally:
        sys.dont_write_bytecode = prev


class TestClaudeAndCodexConfigFiles(unittest.TestCase):
    def test_claude_manifest_and_hooks_json(self):
        manifest = json.loads((PLUGIN_DIR / ".claude-plugin" / "plugin.json").read_text())
        self.assertEqual(manifest.get("hooks"), "./hooks/claude-hooks.json")
        self.assertNotIn("extensions", manifest)

        hooks_cfg = json.loads((PLUGIN_DIR / "hooks" / "claude-hooks.json").read_text())
        self.assertIn("hooks", hooks_cfg)
        entries = hooks_cfg["hooks"]["PreToolUse"]
        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0]["matcher"], "Read")
        handler = entries[0]["hooks"][0]
        self.assertEqual(handler["type"], "command")
        self.assertEqual(handler["command"], "sh")
        self.assertEqual(handler["args"][0], "-c")
        self.assertEqual(
            handler["args"][-1],
            "${CLAUDE_PLUGIN_ROOT}/scripts/claude_pre_tool_use.py",
        )
        self.assertIsInstance(handler["timeout"], int)
        self.assertGreater(handler["timeout"], 0)
        self.assertTrue(os.access(CLAUDE_HOOK_SCRIPT, os.X_OK))

    def test_codex_marketplace_manifest_and_hooks_json(self):
        mkt = json.loads((REPO_ROOT / ".agents" / "plugins" / "marketplace.json").read_text())
        self.assertEqual(mkt["name"], "netbrah-speedread")
        self.assertEqual(len(mkt["plugins"]), 1)
        entry = mkt["plugins"][0]
        self.assertEqual(entry["name"], "speedread-netbrah")
        self.assertEqual(
            entry["source"],
            {"source": "local", "path": "./plugins/speedread-netbrah"},
        )
        self.assertEqual(
            entry["policy"],
            {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
        )

        self.assertFalse((PLUGIN_DIR / ".codex-plugin" / "plugin.json").exists())
        root_manifest = json.loads((PLUGIN_DIR / "plugin.json").read_text())
        ext = root_manifest["extensions"]["com.openai"]
        self.assertEqual(ext["hooks"], "./hooks/codex-hooks.json")
        logo_rel = ext["interface"]["logo"].removeprefix("./")
        self.assertTrue((PLUGIN_DIR / logo_rel).is_file())

        hooks_cfg = json.loads((PLUGIN_DIR / "hooks" / "codex-hooks.json").read_text())
        self.assertIn("hooks", hooks_cfg)
        entries = hooks_cfg["hooks"]["PreToolUse"]
        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0]["matcher"], "Bash")
        handler = entries[0]["hooks"][0]
        self.assertEqual(handler["type"], "command")
        self.assertIn("${PLUGIN_ROOT}/scripts/codex_pre_tool_use.py", handler["command"])
        self.assertNotIn("statusMessage", handler)
        self.assertIsInstance(handler["timeout"], int)
        self.assertGreater(handler["timeout"], 0)
        self.assertTrue(os.access(CODEX_HOOK_SCRIPT, os.X_OK))

    def test_mcp_json_resolves_both_plugin_root_and_cursor_plugin_root(self):
        cfg = json.loads((PLUGIN_DIR / "mcp.json").read_text())
        srv = cfg["mcpServers"]["speedread"]
        self.assertEqual(srv["type"], "stdio")
        self.assertEqual(srv["command"], "sh")
        self.assertIn("${PLUGIN_ROOT}", srv["args"])
        self.assertIn("${CURSOR_PLUGIN_ROOT}", srv["args"])

        with tempfile.TemporaryDirectory() as tmp:
            stub_root = Path(tmp) / "plugin with spaces"
            script = stub_root / "skills" / "speedread" / "scripts" / "speedread.sh"
            script.parent.mkdir(parents=True)
            script.write_text("#!/bin/sh\nprintf 'ok %s\\n' \"$*\"\n")

            for sub_var in ("${PLUGIN_ROOT}", "${CURSOR_PLUGIN_ROOT}"):
                args = [
                    str(stub_root) if a == sub_var else a
                    for a in srv["args"]
                ]
                proc = subprocess.run(
                    [srv["command"], *args],
                    text=True,
                    capture_output=True,
                    cwd=tmp,
                    check=True,
                )
                self.assertEqual(proc.stdout.strip(), "ok mcp --unrestricted --no-cwd-root")


class TestClaudePreToolUseGuard(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_module("claude_pre_tool_use", CLAUDE_HOOK_SCRIPT)

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.ws = Path(self.tmp.name) / "repo"
        self.ws.mkdir()

    def tearDown(self):
        self.tmp.cleanup()

    def _payload(self, path, cwd=None, tool="Read", transcript=None, **extra_input):
        tool_input = {"file_path": str(path), **extra_input}
        payload = {
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": tool_input,
            "cwd": str(cwd or self.ws),
        }
        if transcript is not None:
            payload["transcript_path"] = str(transcript)
        return payload

    def test_denies_unbounded_read_over_800_lines(self):
        f = self.ws / "big.rs"
        f.write_text("fn f() {}\n" * 850)
        res = self.mod.decide(self._payload(f))
        hso = res["hookSpecificOutput"]
        self.assertEqual(hso["hookEventName"], "PreToolUse")
        self.assertEqual(hso["permissionDecision"], "deny")
        self.assertIn("mcp__plugin_speedread-netbrah_speedread__read", hso["permissionDecisionReason"])
        self.assertIn("limit <= 300", hso["permissionDecisionReason"])
        self.assertIn("Edit", hso["permissionDecisionReason"])

    def test_allows_bounded_offset_limit_for_read_before_edit(self):
        f = self.ws / "big.rs"
        f.write_text("fn f() {}\n" * 1500)
        for kwargs in [
            {"offset": 1, "limit": 50},
            {"offset": 200, "limit": 300},
            {"limit": 300},
        ]:
            self.assertEqual(
                self.mod.decide(self._payload(f, **kwargs)),
                {},
                msg=f"expected allow for {kwargs}",
            )

    def test_denies_large_limit_on_oversized_file_but_allows_on_small_file(self):
        big = self.ws / "big.go"
        big.write_text("package main\n" * 900)
        res = self.mod.decide(self._payload(big, offset=1, limit=800))
        self.assertEqual(res["hookSpecificOutput"]["permissionDecision"], "deny")

        medium = self.ws / "medium.go"
        medium.write_text("package main\n" * 600)
        self.assertEqual(self.mod.decide(self._payload(medium, offset=1, limit=800)), {})

    def test_allows_file_within_ceiling_and_denies_minified_over_46kb(self):
        ok = self.ws / "ok.go"
        ok.write_text("var x = 1\n" * 750)
        self.assertLessEqual(ok.stat().st_size, 46_080)
        self.assertEqual(self.mod.decide(self._payload(ok)), {})

        minified = self.ws / "bundle.js"
        minified.write_text("a" * 60_000)
        res = self.mod.decide(self._payload(minified))
        self.assertEqual(res["hookSpecificOutput"]["permissionDecision"], "deny")

    def test_unbounded_tail_from_offset(self):
        huge = self.ws / "huge.py"
        huge.write_text(("x = " + "a" * 30 + "\n") * 10_000)
        res = self.mod.decide(self._payload(huge, offset=5000))
        self.assertEqual(res["hookSpecificOutput"]["permissionDecision"], "deny")
        self.assertEqual(self.mod.decide(self._payload(huge, offset=9500)), {})

    def test_allows_non_code_binary_pages_non_read_and_external_metadata(self):
        for name, data in [
            ("README.md", b"# doc\n" * 2000),
            ("data.json", b'{"a":1}\n' * 2000),
            ("img.png", b"\x89PNG\r\n\x1a\n" + b"\x00" * 60_000),
            ("clip.ts", b"\x47\x40\x00\x10" + b"\x00" * 60_000),
            ("SKILL.md", b"x\n" * 1500),
        ]:
            f = self.ws / name
            f.write_bytes(data)
            self.assertEqual(self.mod.decide(self._payload(f)), {}, msg=name)

        big = self.ws / "big.py"
        big.write_text("x = 1\n" * 1000)
        self.assertEqual(self.mod.decide(self._payload(big, pages="1-5")), {})
        self.assertEqual(self.mod.decide(self._payload(big, tool="Edit")), {})
        self.assertEqual(self.mod.decide(self._payload(big, tool="Grep")), {})
        self.assertEqual(self.mod.decide(self._payload(big, transcript=big)), {})

        outside = Path(self.tmp.name) / "outside.py"
        outside.write_text("x = 1\n" * 1000)
        self.assertEqual(self.mod.decide(self._payload(outside)), {})

        fake_home = Path(self.tmp.name) / "home"
        claude_meta = fake_home / ".claude" / "skills" / "helper.py"
        claude_meta.parent.mkdir(parents=True)
        claude_meta.write_text("x = 1\n" * 1000)
        agents_meta = fake_home / ".agents" / "skills" / "helper.py"
        agents_meta.parent.mkdir(parents=True)
        agents_meta.write_text("x = 1\n" * 1000)
        prev_home = os.environ.get("HOME")
        os.environ["HOME"] = str(fake_home)
        try:
            self.assertEqual(self.mod.decide(self._payload(claude_meta, cwd=fake_home / ".claude")), {})
            self.assertEqual(self.mod.decide(self._payload(agents_meta, cwd=fake_home / ".agents")), {})
        finally:
            if prev_home is None:
                os.environ.pop("HOME", None)
            else:
                os.environ["HOME"] = prev_home

    def test_claude_project_dir_guards_sibling_files_from_subdir_cwd(self):
        sub = self.ws / "subdir"
        sub.mkdir()
        big = self.ws / "src" / "big.ts"
        big.parent.mkdir()
        big.write_text("export const x = 1;\n" * 900)
        prev = os.environ.get("CLAUDE_PROJECT_DIR")
        os.environ["CLAUDE_PROJECT_DIR"] = str(self.ws)
        try:
            res = self.mod.decide(self._payload(big, cwd=sub))
            self.assertEqual(res["hookSpecificOutput"]["permissionDecision"], "deny")
            self.assertIn(f'base_dir="{os.path.realpath(self.ws)}"', res["hookSpecificOutput"]["permissionDecisionReason"])
        finally:
            if prev is None:
                os.environ.pop("CLAUDE_PROJECT_DIR", None)
            else:
                os.environ["CLAUDE_PROJECT_DIR"] = prev

    def test_subprocess_via_claude_hooks_json_and_disable_and_fail_open(self):
        f = self.ws / "big.go"
        f.write_text("package main\n" * 900)
        handler = json.loads((PLUGIN_DIR / "hooks" / "claude-hooks.json").read_text())[
            "hooks"
        ]["PreToolUse"][0]["hooks"][0]
        args = [
            a.replace("${CLAUDE_PLUGIN_ROOT}", str(PLUGIN_DIR))
            for a in handler["args"]
        ]

        p = subprocess.run(
            [handler["command"], *args],
            input=json.dumps(self._payload(f)),
            text=True,
            capture_output=True,
            check=True,
        )
        self.assertEqual(json.loads(p.stdout)["hookSpecificOutput"]["permissionDecision"], "deny")

        p2 = subprocess.run(
            [handler["command"], *args],
            input=json.dumps(self._payload(f)),
            text=True,
            capture_output=True,
            env={**os.environ, "SPEEDREAD_HOOK_DISABLE": "1"},
            check=True,
        )
        self.assertEqual(json.loads(p2.stdout), {})

        p3 = subprocess.run(
            [handler["command"], *args],
            input="{not-valid-json",
            text=True,
            capture_output=True,
            check=True,
        )
        self.assertEqual(json.loads(p3.stdout), {})

        fallback_args = [a.replace("command -v python3", "false") for a in args]
        p4 = subprocess.run(
            [handler["command"], *fallback_args],
            input=json.dumps(self._payload(f)),
            text=True,
            capture_output=True,
            check=True,
        )
        self.assertEqual(json.loads(p4.stdout), {})


class TestCodexPreToolUseGuard(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_module("codex_pre_tool_use", CODEX_HOOK_SCRIPT)

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.ws = Path(self.tmp.name) / "repo"
        self.ws.mkdir()
        self.big = self.ws / "big.go"
        self.big.write_text("package main\n" * 900)
        self.medium = self.ws / "medium.go"
        self.medium.write_text("package main\n" * 600)
        self.huge = self.ws / "huge.go"
        self.huge.write_text(("x = " + "a" * 30 + "\n") * 10_000)

    def tearDown(self):
        self.tmp.cleanup()

    def _payload(self, command: str, cwd=None, tool="Bash", transcript=None):
        p = {
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": {"command": command},
            "cwd": str(cwd or self.ws),
        }
        if transcript is not None:
            p["transcript_path"] = str(transcript)
        return p

    def test_denies_oversized_simple_file_dumps(self):
        for cmd in [
            "cat big.go",
            "cat -n big.go",
            "/bin/cat -- big.go",
            "nl -ba big.go",
            "nl -b a big.go",
            "head -n 1000 big.go",
            "head -1000 big.go",
            "head -c 60000 big.go",
            "tail -n 1000 big.go",
            "tail -n +1 big.go",
            "tail -n +5000 huge.go",
            "sed -n '1,1000p' big.go",
            "sed -n '1,$p' big.go",
            "sed -n '5000,$p' huge.go",
            "sed -n -e '1,1000p' big.go",
            "bat big.go",
            "bat -r 1:1000 big.go",
            "bat -r 1:100 -r 200:900 big.go",
        ]:
            res = self.mod.decide(self._payload(cmd))
            self.assertIn("hookSpecificOutput", res, msg=f"expected deny for: {cmd}")
            hso = res["hookSpecificOutput"]
            self.assertEqual(hso["hookEventName"], "PreToolUse")
            self.assertEqual(hso["permissionDecision"], "deny")
            self.assertIn("mcp__speedread__read", hso["permissionDecisionReason"])
            self.assertIn(f'base_dir="{os.path.realpath(self.ws)}"', hso["permissionDecisionReason"])

    def test_allows_bounded_slices_and_files_within_ceiling(self):
        for cmd in [
            "head big.go",
            "head -n 300 big.go",
            "head -200 big.go",
            "head -c 4096 big.go",
            "tail big.go",
            "tail -n 300 big.go",
            "tail -n +9500 huge.go",
            "tail -f big.go",
            "sed -n '1,300p' big.go",
            "sed -n '100,399p' big.go",
            "sed -n '42p' big.go",
            "sed -n '9500,$p' huge.go",
            "bat -r 1:200 big.go",
            "bat -r 1:100 -r 200:300 big.go",
            "cat medium.go",
            "sed -n '1,1000p' medium.go",
        ]:
            self.assertEqual(self.mod.decide(self._payload(cmd)), {}, msg=f"expected allow for: {cmd}")

    def test_never_blocks_git_builds_edits_redirects_pipes_or_compound_commands(self):
        for cmd in [
            "git status",
            "git diff big.go",
            "git show HEAD:big.go",
            "cargo test",
            "cargo build --release",
            "npm run build",
            "python3 -m unittest",
            "rg package big.go",
            "sed -i '' 's/main/app/g' big.go",
            "sed -ni '1,1000p' big.go",
            "sed -n '/package/p' big.go",
            "cat big.go > copy.go",
            "cat big.go >> copy.go",
            "cat big.go | grep package",
            "cat big.go | wc -l",
            "cat big.go && echo ok",
            "cat big.go; echo ok",
            "cat $(echo big.go)",
            "cat big.go\necho hi",
        ]:
            self.assertEqual(self.mod.decide(self._payload(cmd)), {}, msg=f"expected allow for: {cmd}")

    def test_allows_non_code_binary_external_missing_glob_and_non_bash(self):
        (self.ws / "README.md").write_text("# doc\n" * 2000)
        (self.ws / "clip.ts").write_bytes(b"\x47\x40\x00\x10" + b"\x00" * 60_000)
        outside = Path(self.tmp.name) / "outside.go"
        outside.write_text("package main\n" * 1000)

        for cmd in [
            "cat README.md",
            "cat clip.ts",
            "cat missing.go",
            "cat *.go",
            f"cat {outside}",
        ]:
            self.assertEqual(self.mod.decide(self._payload(cmd)), {}, msg=f"expected allow for: {cmd}")

        self.assertEqual(self.mod.decide(self._payload("cat big.go", tool="apply_patch")), {})
        self.assertEqual(self.mod.decide(self._payload("cat big.go", transcript=self.big)), {})

    def test_denies_minified_single_line_over_46kb(self):
        bundle = self.ws / "bundle.js"
        bundle.write_text("a" * 60_000)
        res = self.mod.decide(self._payload("cat bundle.js"))
        self.assertEqual(res["hookSpecificOutput"]["permissionDecision"], "deny")

    def test_subprocess_via_codex_hooks_json_and_disable_and_fail_open(self):
        cmd = json.loads((PLUGIN_DIR / "hooks" / "codex-hooks.json").read_text())[
            "hooks"
        ]["PreToolUse"][0]["hooks"][0]["command"]
        env = {**os.environ, "PLUGIN_ROOT": str(PLUGIN_DIR)}

        p = subprocess.run(
            ["sh", "-c", cmd],
            input=json.dumps(self._payload("cat big.go")),
            text=True,
            capture_output=True,
            env=env,
            check=True,
        )
        self.assertEqual(json.loads(p.stdout)["hookSpecificOutput"]["permissionDecision"], "deny")

        p2 = subprocess.run(
            ["sh", "-c", cmd],
            input=json.dumps(self._payload("cat big.go")),
            text=True,
            capture_output=True,
            env={**env, "SPEEDREAD_HOOK_DISABLE": "1"},
            check=True,
        )
        self.assertEqual(json.loads(p2.stdout), {})

        p3 = subprocess.run(
            ["sh", "-c", cmd],
            input="{not-valid-json",
            text=True,
            capture_output=True,
            env=env,
            check=True,
        )
        self.assertEqual(json.loads(p3.stdout), {})

        fallback_cmd = cmd.replace("command -v python3", "false")
        p4 = subprocess.run(
            ["sh", "-c", fallback_cmd],
            input=json.dumps(self._payload("cat big.go")),
            text=True,
            capture_output=True,
            env=env,
            check=True,
        )
        self.assertEqual(json.loads(p4.stdout), {})


if __name__ == "__main__":
    unittest.main()
