#!/usr/bin/env python3
"""Tests for speedread-netbrah's native Hermes Agent plugin.

Pure-Python guard and MCP-bridge tests run everywhere (including GitHub CI);
``hermes_sdk.testing.TestHost`` tests run whenever ``hermes_sdk`` is importable
(for example via ``hermes --run-module unittest``).
"""

from __future__ import annotations

import importlib.util
import os
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
PLUGIN_DIR = REPO_ROOT / "plugins" / "speedread-netbrah"
LAUNCHER = PLUGIN_DIR / "skills" / "speedread" / "scripts" / "speedread.sh"

_HAS_HERMES_SDK = False
try:
    from hermes_sdk import tool as hermes_tool
    from hermes_sdk.hooks import ToolProposed
    from hermes_sdk.surface import PromptSession
    from hermes_sdk.testing import FakeServices, TestHost

    _HAS_HERMES_SDK = True
except ImportError:
    pass


def _load_package_module(pkg_name: str, submodule: str | None = None):
    """Import plugin package or a submodule without mutating sys.path."""
    init_spec = importlib.util.spec_from_file_location(
        pkg_name,
        PLUGIN_DIR / "__init__.py",
        submodule_search_locations=[str(PLUGIN_DIR)],
    )
    assert init_spec is not None and init_spec.loader is not None
    if submodule is None:
        pkg = importlib.util.module_from_spec(init_spec)
        sys.modules[pkg_name] = pkg
        init_spec.loader.exec_module(pkg)
        return pkg

    # Create a lightweight namespace parent so submodules import without hermes_sdk.
    if pkg_name not in sys.modules:
        import types

        ns = types.ModuleType(pkg_name)
        ns.__path__ = [str(PLUGIN_DIR)]
        ns.__package__ = pkg_name
        sys.modules[pkg_name] = ns
    scripts_pkg = f"{pkg_name}.scripts"
    if scripts_pkg not in sys.modules:
        import types

        sns = types.ModuleType(scripts_pkg)
        sns.__path__ = [str(PLUGIN_DIR / "scripts")]
        sns.__package__ = scripts_pkg
        sys.modules[scripts_pkg] = sns

    sub_path = PLUGIN_DIR / f"{submodule}.py"
    sub_name = f"{pkg_name}.{submodule}"
    spec = importlib.util.spec_from_file_location(sub_name, sub_path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[sub_name] = mod
    spec.loader.exec_module(mod)
    return mod


def _find_speedread_bin() -> str | None:
    if env_bin := os.environ.get("SPEEDREAD_BIN"):
        if os.path.isfile(env_bin) and os.access(env_bin, os.X_OK):
            return env_bin
    for candidate in (
        REPO_ROOT / "target" / "release" / "speedread",
        REPO_ROOT / "target" / "debug" / "speedread",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    return shutil.which("speedread")


def _write_big_py(path: Path, lines: int = 900) -> None:
    path.write_text(
        "".join(f"def fn_{i}():\n    return {i}\n" for i in range(lines // 2 + 5)),
        encoding="utf-8",
    )


class TestHermesGuardPure(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.guard = _load_package_module("_sr_pure_pkg", "_hermes_guard")

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.ws = Path(self._tmp.name) / "ws"
        self.ws.mkdir()
        self.outside = Path(self._tmp.name) / "outside"
        self.outside.mkdir()
        self.big_py = self.ws / "big.py"
        _write_big_py(self.big_py, lines=900)
        self.small_py = self.ws / "small.py"
        self.small_py.write_text("x = 1\n", encoding="utf-8")
        self.big_txt = self.ws / "big.txt"
        self.big_txt.write_text("line\n" * 1200, encoding="utf-8")
        self.outside_py = self.outside / "big.py"
        _write_big_py(self.outside_py, lines=900)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_read_file_blocks_oversized_unbounded_workspace_code(self) -> None:
        with mock.patch.dict(os.environ, {"SPEEDREAD_HOOK_DISABLE": ""}, clear=False):
            reason = self.guard.evaluate_tool_call(
                "read_file", {"path": str(self.big_py)}, session_cwd=str(self.ws)
            )
            self.assertIsNotNone(reason)
            assert reason is not None
            self.assertIn("speedread_read", reason)
            self.assertIn("limit <= 300", reason)

            # Default Hermes limit=2000 also blocks
            reason_default = self.guard.evaluate_tool_call(
                "read_file",
                {"path": str(self.big_py), "offset": 1, "limit": 2000},
                session_cwd=str(self.ws),
            )
            self.assertIsNotNone(reason_default)

    def test_read_file_allows_bounded_slices_small_noncode_dirs_outside_and_meta(self) -> None:
        with mock.patch.dict(os.environ, {"SPEEDREAD_HOOK_DISABLE": ""}, clear=False):
            # Bounded slice <= 300 lines
            self.assertIsNone(
                self.guard.evaluate_tool_call(
                    "read_file",
                    {"path": str(self.big_py), "offset": 10, "limit": 200},
                    session_cwd=str(self.ws),
                )
            )
            # Negative tail offset within 300 lines
            self.assertIsNone(
                self.guard.evaluate_tool_call(
                    "read_file",
                    {"path": str(self.big_py), "offset": -100},
                    session_cwd=str(self.ws),
                )
            )
            # Small code file, non-code file, directory, outside workspace
            for target in (self.small_py, self.big_txt, self.ws, self.outside_py):
                self.assertIsNone(
                    self.guard.evaluate_tool_call(
                        "read_file", {"path": str(target)}, session_cwd=str(self.ws)
                    )
                )
            # Hermes metadata folder exempt even if cwd is inside ~/.hermes
            meta_home = Path(self._tmp.name) / "fakehome"
            hermes_file = meta_home / ".hermes" / "plugins" / "demo" / "big.py"
            hermes_file.parent.mkdir(parents=True)
            _write_big_py(hermes_file, lines=900)
            with mock.patch.dict(os.environ, {"HOME": str(meta_home)}, clear=False):
                self.assertIsNone(
                    self.guard.evaluate_tool_call(
                        "read_file",
                        {"path": str(hermes_file)},
                        session_cwd=str(meta_home / ".hermes"),
                    )
                )
            # Source checkout inside ~/.hermes/hermes-agent IS guarded when it is the active workspace
            hermes_src = meta_home / ".hermes" / "hermes-agent" / "agent" / "big.py"
            hermes_src.parent.mkdir(parents=True)
            _write_big_py(hermes_src, lines=900)
            with mock.patch.dict(os.environ, {"HOME": str(meta_home), "HERMES_HOME": str(meta_home / ".hermes")}, clear=False):
                self.assertIsNotNone(
                    self.guard.evaluate_tool_call(
                        "read_file",
                        {"path": str(hermes_src)},
                        session_cwd=str(meta_home / ".hermes" / "hermes-agent"),
                    )
                )
                # Sibling metadata under ~/.hermes/plugins stays exempt
                self.assertIsNone(
                    self.guard.evaluate_tool_call(
                        "read_file",
                        {"path": str(hermes_file)},
                        session_cwd=str(meta_home / ".hermes" / "hermes-agent"),
                    )
                )

    def test_terminal_blocks_oversized_dumps_and_allows_bounded_or_pipes(self) -> None:
        with mock.patch.dict(os.environ, {"SPEEDREAD_HOOK_DISABLE": ""}, clear=False):
            for cmd in (
                "cat big.py",
                "head -n 500 big.py",
                "sed -n '1,500p' big.py",
                "nl big.py",
                "bat big.py",
            ):
                reason = self.guard.evaluate_tool_call(
                    "terminal", {"command": cmd}, session_cwd=str(self.ws)
                )
                self.assertIsNotNone(reason, f"expected block for: {cmd}")
                assert reason is not None
                self.assertIn("speedread_read", reason)

            for cmd in (
                "sed -n '1,100p' big.py",
                "head -n 50 big.py",
                "tail -n 80 big.py",
                "cat big.py | wc -l",
                "cat big.txt",
                "cat small.py",
                f"cat {self.outside_py}",
                "git status",
            ):
                self.assertIsNone(
                    self.guard.evaluate_tool_call(
                        "terminal", {"command": cmd}, session_cwd=str(self.ws)
                    ),
                    f"expected allow for: {cmd}",
                )

    def test_opt_outs(self) -> None:
        with mock.patch.dict(os.environ, {"SPEEDREAD_HOOK_DISABLE": "1"}, clear=False):
            self.assertIsNone(
                self.guard.evaluate_tool_call(
                    "read_file", {"path": str(self.big_py)}, session_cwd=str(self.ws)
                )
            )
        with mock.patch.dict(os.environ, {"SPEEDREAD_HOOK_DISABLE": ""}, clear=False):
            self.assertIsNone(
                self.guard.evaluate_tool_call(
                    "read_file",
                    {"path": str(self.big_py)},
                    session_cwd=str(self.ws),
                    setting_disabled=True,
                )
            )


class TestMcpBridgeLive(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.bridge_mod = _load_package_module("_sr_pure_pkg", "_mcp_bridge")
        cls.bin = _find_speedread_bin()

    def test_persistent_bridge_supports_map_search_read_trace_and_etag_diff(self) -> None:
        if not self.bin:
            self.skipTest("no speedread binary available")
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp)
            app = ws / "app.py"
            app.write_text(
                "def helper(x):\n    return x + 1\n\ndef entry(v):\n    return helper(v)\n",
                encoding="utf-8",
            )
            with mock.patch.dict(os.environ, {"SPEEDREAD_BIN": self.bin}, clear=False):
                bridge = self.bridge_mod.SpeedreadMcpBridge(LAUNCHER)
                try:
                    mapped = bridge.call_tool("map", {"base_dir": str(ws), "symbols": True})
                    self.assertIn("app.py", mapped)
                    self.assertIn("helper", mapped)

                    searched = bridge.call_tool("search", {"pattern": "helper", "base_dir": str(ws)})
                    self.assertIn("app.py", searched)

                    traced = bridge.call_tool("trace", {"target": "#helper", "base_dir": str(ws)})
                    self.assertIn("entry", traced)

                    first_read = bridge.call_tool("read", {"targets": [str(app)], "base_dir": str(ws)})
                    m = re.search(r"@([0-9a-f]{16})", first_read)
                    self.assertIsNotNone(m, f"missing etag in: {first_read}")
                    assert m is not None
                    etag = m.group(1)

                    # Edit file and request @etag diff on the same persistent worker
                    app.write_text(
                        "def helper(x):\n    return x + 2\n\ndef entry(v):\n    return helper(v)\n",
                        encoding="utf-8",
                    )
                    diff_read = bridge.call_tool(
                        "read", {"targets": [f"{app}@{etag}"], "base_dir": str(ws)}
                    )
                    self.assertIn("x + 2", diff_read)
                    self.assertIn("helper", diff_read)
                finally:
                    bridge.close()


@unittest.skipUnless(_HAS_HERMES_SDK, "hermes_sdk not installed in this Python")
class TestHermesSdkIntegration(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.pkg = _load_package_module("_sr_hermes_pkg")
        cls.bin = _find_speedread_bin()

    def test_sdk_hook_and_guidance_and_tools(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp)
            big = ws / "big.py"
            _write_big_py(big, lines=900)

            services = FakeServices(cwd=str(ws))
            with mock.patch.dict(os.environ, {"SPEEDREAD_HOOK_DISABLE": ""}, clear=False):
                with TestHost(self.pkg.plugin, services=services) as host:
                    # Hook blocks oversized read_file
                    blocked = host.fire_hook(
                        hermes_tool.before_call,
                        ToolProposed(tool_name="read_file", args={"path": str(big)}),
                    )
                    self.assertEqual(len(blocked), 1)
                    self.assertIsInstance(blocked[0], dict)
                    self.assertEqual(blocked[0]["action"], "block")
                    self.assertIn("speedread_read", blocked[0]["message"])

                    # Hook allows bounded read_file
                    allowed = host.fire_hook(
                        hermes_tool.before_call,
                        ToolProposed(tool_name="read_file", args={"path": str(big), "offset": 1, "limit": 100}),
                    )
                    self.assertEqual(allowed, [None])

                    # Hook blocks cat big.py
                    blocked_term = host.fire_hook(
                        hermes_tool.before_call,
                        ToolProposed(tool_name="terminal", args={"command": "cat big.py"}),
                    )
                    self.assertEqual(blocked_term[0]["action"], "block")

                    # System prompt guidance renders and respects disable_guidance
                    self.assertIn("speedread_read", self.pkg._render_guidance(PromptSession(), services))
                    disabled_svc = FakeServices(settings={"disable_guidance": True})
                    self.assertEqual(self.pkg._render_guidance(PromptSession(), disabled_svc), "")

                    # Live tool call via TestHost (when speedread binary is present)
                    if self.bin:
                        with mock.patch.dict(os.environ, {"SPEEDREAD_BIN": self.bin}, clear=False):
                            out = host.call_tool("speedread_read", {"targets": [f"{big}:1-4"]})
                            self.assertIn("def fn_0", out)


if __name__ == "__main__":
    unittest.main()
