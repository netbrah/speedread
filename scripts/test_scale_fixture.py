#!/usr/bin/env python3

import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "scale_fixture.py"


def load_scale_fixture_module():
    prev = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    try:
        spec = importlib.util.spec_from_file_location("scale_fixture", SCRIPT_PATH)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod
    finally:
        sys.dont_write_bytecode = prev


def find_speedread_binary() -> Path | None:
    if "SPEEDREAD_BIN" in os.environ:
        cand = Path(os.environ["SPEEDREAD_BIN"])
        return cand if cand.is_file() and os.access(cand, os.X_OK) else None
    candidates = [
        REPO_ROOT / "target" / "fast" / "speedread",
        REPO_ROOT / "target" / "debug" / "speedread",
        REPO_ROOT / "target" / "release" / "speedread",
    ]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    return None


class TestScaleFixture(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_scale_fixture_module()

    def _run_cli(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPT_PATH), *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def _extract_manifest_sha(self, stdout: str) -> str:
        match = re.search(r"manifest_sha256=([0-9a-f]{64})\b", stdout)
        self.assertIsNotNone(match, f"manifest_sha256 missing in stdout: {stdout!r}")
        assert match is not None
        return match.group(1)

    def test_identical_manifest_sha256_across_same_seed_runs(self):
        with tempfile.TemporaryDirectory(prefix="sr-scale-det-") as td:
            out_a = Path(td) / "run-a"
            out_b = Path(td) / "run-b"
            out_c = Path(td) / "run-c"

            res_a = self._run_cli("--out", str(out_a), "--files", "60", "--seed", "42", "--languages", "rust,ts,py,go")
            res_b = self._run_cli("--out", str(out_b), "--files", "60", "--seed", "42", "--languages", "rust,ts,py,go")
            res_c = self._run_cli("--out", str(out_c), "--files", "60", "--seed", "99", "--languages", "rust,ts,py,go")

            self.assertEqual(res_a.returncode, 0, res_a.stderr)
            self.assertEqual(res_b.returncode, 0, res_b.stderr)
            self.assertEqual(res_c.returncode, 0, res_c.stderr)

            sha_a = self._extract_manifest_sha(res_a.stdout)
            sha_b = self._extract_manifest_sha(res_b.stdout)
            sha_c = self._extract_manifest_sha(res_c.stdout)

            self.assertEqual(sha_a, sha_b)
            self.assertNotEqual(sha_a, sha_c)

            files_a = sorted(p.relative_to(out_a).as_posix() for p in out_a.rglob("*") if p.is_file())
            files_b = sorted(p.relative_to(out_b).as_posix() for p in out_b.rglob("*") if p.is_file())
            self.assertEqual(files_a, files_b)
            self.assertEqual(len(files_a), 61)

    def test_tree_layout_languages_and_long_line_file(self):
        with tempfile.TemporaryDirectory(prefix="sr-scale-layout-") as td:
            out = Path(td) / "fx"
            res = self._run_cli("--out", str(out), "--files", "50", "--seed", "17", "--languages", "rust,ts,py,go")
            self.assertEqual(res.returncode, 0, res.stderr)

            self.assertTrue((out / self.mod.MARKER_NAME).is_file())
            for top in ("crates", "packages", "services", "tests", "vendor", "docs"):
                top_dir = out / top
                self.assertTrue(top_dir.is_dir(), f"missing directory {top}")
                self.assertTrue(any(p.is_file() for p in top_dir.rglob("*")), f"empty directory {top}")

            exts = {p.suffix for p in out.rglob("*") if p.is_file()}
            for ext in (".rs", ".ts", ".py", ".go", ".md", ".js"):
                self.assertIn(ext, exts, f"missing expected extension {ext}")

            long_file = out / "vendor" / "minified_bundle.js"
            self.assertTrue(long_file.is_file())
            max_line_len = max(len(line) for line in long_file.read_text(encoding="utf-8").splitlines())
            self.assertGreaterEqual(max_line_len, 8192)

    def test_language_subset_and_regeneration(self):
        with tempfile.TemporaryDirectory(prefix="sr-scale-sub-") as td:
            out = Path(td) / "fx"
            res1 = self._run_cli("--out", str(out), "--files", "24", "--seed", "5", "--languages", "rust,py")
            self.assertEqual(res1.returncode, 0, res1.stderr)
            sha1 = self._extract_manifest_sha(res1.stdout)

            exts = {p.suffix for p in out.rglob("*") if p.is_file()}
            self.assertIn(".rs", exts)
            self.assertIn(".py", exts)
            self.assertNotIn(".ts", exts)
            self.assertNotIn(".go", exts)

            res2 = self._run_cli("--out", str(out), "--files", "24", "--seed", "5", "--languages", "rust,py")
            self.assertEqual(res2.returncode, 0, res2.stderr)
            self.assertEqual(sha1, self._extract_manifest_sha(res2.stdout))

    def test_safety_marker_enforced_on_clean_and_overwrite(self):
        with tempfile.TemporaryDirectory(prefix="sr-scale-safe-") as td:
            base = Path(td)
            non_fixture = base / "important-dir"
            non_fixture.mkdir()
            sentinel = non_fixture / "keep.txt"
            sentinel.write_text("do not delete\n", encoding="utf-8")

            clean_bad = self._run_cli("--out", str(non_fixture), "--clean")
            self.assertNotEqual(clean_bad.returncode, 0)
            self.assertTrue(sentinel.is_file())
            self.assertEqual(sentinel.read_text(encoding="utf-8"), "do not delete\n")

            overwrite_bad = self._run_cli("--out", str(non_fixture), "--files", "12", "--seed", "1")
            self.assertNotEqual(overwrite_bad.returncode, 0)
            self.assertTrue(sentinel.is_file())

            fx_dir = base / "real-fixture"
            gen = self._run_cli("--out", str(fx_dir), "--files", "16", "--seed", "3")
            self.assertEqual(gen.returncode, 0, gen.stderr)
            self.assertTrue((fx_dir / self.mod.MARKER_NAME).is_file())

            sym_dir = base / "sym-fixture"
            os.symlink(fx_dir, sym_dir)
            clean_sym = self._run_cli("--out", str(sym_dir), "--clean")
            self.assertNotEqual(clean_sym.returncode, 0)
            self.assertTrue(fx_dir.is_dir())
            sym_dir.unlink()

            clean_ok = self._run_cli("--out", str(fx_dir), "--clean")
            self.assertEqual(clean_ok.returncode, 0, clean_ok.stderr)
            self.assertFalse(fx_dir.exists())

    def test_benchmark_against_built_binary(self):
        binary = find_speedread_binary()
        if binary is None:
            self.skipTest("no built speedread binary found; set SPEEDREAD_BIN or build target/fast/speedread")

        with tempfile.TemporaryDirectory(prefix="sr-scale-bench-") as td:
            out = Path(td) / "fx"
            res = self._run_cli(
                "--out",
                str(out),
                "--files",
                "48",
                "--seed",
                "42",
                "--languages",
                "rust,ts,py,go",
                "--benchmark",
                "--speedread",
                str(binary),
            )
            self.assertEqual(res.returncode, 0, f"stdout={res.stdout}\nstderr={res.stderr}")
            lines = [line for line in res.stdout.splitlines() if line.strip()]
            self.assertGreaterEqual(len(lines), 2, res.stdout)

            report = json.loads(lines[0])
            self.assertTrue(report["bounds_ok"])
            self.assertEqual(report["mcp_exit_code"], 0)
            self.assertEqual(report["files"], 48)
            self.assertGreater(report["cold_ms"]["total"], 0.0)
            self.assertGreater(report["warm_ms"]["total"], 0.0)
            self.assertGreater(report["etag_ms"], 0.0)
            self.assertNotEqual(
                report["ops"]["etag_diff"]["old_etag"],
                report["ops"]["etag_diff"]["new_etag"],
            )
            self.assertTrue(lines[1].startswith("summary: "), lines[1])
            self.assertIn(report["manifest_sha256"], lines[1])

            after_sha = self.mod.compute_manifest_sha256(out)
            self.assertEqual(after_sha, report["manifest_sha256"])

    def _write_stub_binary(self, directory: Path, name: str, body: str) -> Path:
        stub = directory / name
        stub.write_text(f"#!{sys.executable}\n{body}", encoding="utf-8")
        stub.chmod(0o755)
        return stub

    def test_mcp_session_cleans_up_on_handshake_failure_and_is_error_and_timeout(self):
        with tempfile.TemporaryDirectory(prefix="sr-scale-mcp-") as td:
            base = Path(td)
            pid_file = base / "handshake.pid"
            bad_init = self._write_stub_binary(
                base,
                "bad-init",
                "import os, sys\n"
                f"open({str(pid_file)!r}, 'w').write(str(os.getpid()))\n"
                "sys.stderr.write('handshake boom\\n')\n"
                "sys.stderr.flush()\n"
                "sys.exit(2)\n",
            )
            with self.assertRaises(RuntimeError) as ctx:
                self.mod._McpSession(bad_init, base, close_timeout=1.0)
            self.assertIn("handshake boom", str(ctx.exception))
            pid = int(pid_file.read_text(encoding="utf-8").strip())
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)

            err_tool = self._write_stub_binary(
                base,
                "err-tool",
                "import json, sys\n"
                "for line in sys.stdin:\n"
                "    msg = json.loads(line)\n"
                "    if msg.get('method') == 'initialize':\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': {}}), flush=True)\n"
                "    elif msg.get('method') == 'tools/call':\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': {'isError': True, 'content': [{'type': 'text', 'text': 'bad target'}]}}), flush=True)\n",
            )
            session = self.mod._McpSession(err_tool, base, close_timeout=1.0)
            try:
                with self.assertRaises(RuntimeError) as err_ctx:
                    session.call_tool("read", {"targets": ["missing.rs"]})
                self.assertIn("isError", str(err_ctx.exception))
                self.assertIn("bad target", str(err_ctx.exception))
            finally:
                rc = session.close(check=False)
            self.assertEqual(rc, 0)

            hang_close = self._write_stub_binary(
                base,
                "hang-close",
                "import json, sys, time\n"
                "line = sys.stdin.readline()\n"
                "msg = json.loads(line)\n"
                "print(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': {}}), flush=True)\n"
                "sys.stdin.readline()\n"
                "time.sleep(30)\n",
            )
            hung = self.mod._McpSession(hang_close, base, close_timeout=0.15)
            with self.assertRaises(RuntimeError) as timeout_ctx:
                hung.close(check=True)
            self.assertIn("timed out", str(timeout_ctx.exception))
            self.assertIsNotNone(hung._proc.poll())


if __name__ == "__main__":
    unittest.main()
