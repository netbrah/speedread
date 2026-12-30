"""Persistent stdio JSON-RPC 2.0 client for the bundled speedread MCP server.

Keeps a single ``speedread mcp --unrestricted --no-cwd-root`` subprocess alive
so in-memory snapshots (``path@etag`` diffs), dedup, and warm outlines persist
across calls. Starts lazily on the first tool call and shuts down on cleanup.
"""

from __future__ import annotations

import json
import os
import select
import shutil
import subprocess
import threading
import time
from collections import deque
from pathlib import Path
from typing import Any

_PROTOCOL_VERSION = "2024-11-05"
_DEFAULT_TIMEOUT_SECS = 30.0
_MAX_STDERR_LINES = 24


class SpeedreadBridgeError(RuntimeError):
    """Raised when the speedread MCP subprocess fails or returns an error."""


class SpeedreadMcpBridge:
    """Thread-safe persistent stdio bridge to ``speedread.sh mcp``."""

    def __init__(self, launcher: Path) -> None:
        self._launcher = Path(launcher)
        self._lock = threading.Lock()
        self._proc: subprocess.Popen[bytes] | None = None
        self._stderr_tail: deque[str] = deque(maxlen=_MAX_STDERR_LINES)
        self._stderr_thread: threading.Thread | None = None
        self._next_id = 1
        self._data_dir: Path | None = None
        self._client_version = "0.2.3-netbrah.1"

    def configure(self, *, data_dir: Path | None = None, client_version: str | None = None) -> None:
        with self._lock:
            if data_dir is not None:
                self._data_dir = Path(data_dir)
            if client_version:
                self._client_version = client_version

    def close(self) -> None:
        with self._lock:
            self._close_locked()

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any],
        *,
        timeout_seconds: float = _DEFAULT_TIMEOUT_SECS,
    ) -> str:
        deadline = time.monotonic() + max(1.0, float(timeout_seconds))
        with self._lock:
            try:
                self._ensure_started_locked(deadline)
                req_id = self._next_id
                self._next_id += 1
                self._send_locked(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "method": "tools/call",
                        "params": {"name": name, "arguments": arguments},
                    }
                )
                msg = self._recv_response_locked(req_id, deadline)
            except SpeedreadBridgeError:
                self._close_locked()
                raise
            except Exception as exc:
                self._close_locked()
                raise SpeedreadBridgeError(self._format_error(f"speedread MCP call failed: {exc}")) from exc

        if "error" in msg:
            err = msg["error"]
            detail = err.get("message") if isinstance(err, dict) else str(err)
            raise SpeedreadBridgeError(str(detail or "speedread MCP error"))

        result = msg.get("result")
        if not isinstance(result, dict):
            raise SpeedreadBridgeError("speedread MCP returned malformed result")

        content = result.get("content") or []
        parts: list[str] = []
        if isinstance(content, list):
            for block in content:
                if isinstance(block, dict) and block.get("type") == "text":
                    text = block.get("text")
                    if isinstance(text, str):
                        parts.append(text)
        output = "\n".join(parts)
        if result.get("isError"):
            raise SpeedreadBridgeError(output.strip() or "speedread returned an error")
        return output

    def _ensure_started_locked(self, deadline: float) -> None:
        if self._proc is not None and self._proc.poll() is None:
            return
        self._close_locked()
        if not self._launcher.is_file():
            raise SpeedreadBridgeError(f"speedread launcher not found: {self._launcher}")

        sh_exe = shutil.which("sh") or "/bin/sh"
        env = os.environ.copy()
        if self._data_dir is not None and not env.get("SPEEDREAD_PLUGIN_DATA"):
            env["SPEEDREAD_PLUGIN_DATA"] = str(self._data_dir)

        self._stderr_tail.clear()
        self._proc = subprocess.Popen(
            [sh_exe, str(self._launcher), "mcp", "--unrestricted", "--no-cwd-root"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
        )
        self._stderr_thread = threading.Thread(
            target=self._drain_stderr,
            args=(self._proc.stderr, self._stderr_tail),
            name="speedread-mcp-stderr",
            daemon=True,
        )
        self._stderr_thread.start()

        init_id = self._next_id
        self._next_id += 1
        self._send_locked(
            {
                "jsonrpc": "2.0",
                "id": init_id,
                "method": "initialize",
                "params": {
                    "protocolVersion": _PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "hermes-agent", "version": self._client_version},
                },
            }
        )
        init_resp = self._recv_response_locked(init_id, deadline)
        if "error" in init_resp:
            raise SpeedreadBridgeError(self._format_error(f"speedread MCP initialize failed: {init_resp['error']}"))
        self._send_locked({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _send_locked(self, payload: dict[str, Any]) -> None:
        proc = self._proc
        if proc is None or proc.stdin is None:
            raise SpeedreadBridgeError("speedread MCP process is not running")
        line = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
        try:
            proc.stdin.write(line)
            proc.stdin.flush()
        except OSError as exc:
            raise SpeedreadBridgeError(self._format_error(f"failed writing to speedread MCP: {exc}")) from exc

    def _recv_response_locked(self, expected_id: int, deadline: float) -> dict[str, Any]:
        proc = self._proc
        if proc is None or proc.stdout is None:
            raise SpeedreadBridgeError("speedread MCP process is not running")
        fd = proc.stdout.fileno()
        buf = bytearray()
        while True:
            nl = buf.find(b"\n")
            if nl != -1:
                raw_line = bytes(buf[:nl]).strip()
                del buf[: nl + 1]
                if not raw_line:
                    continue
                try:
                    msg = json.loads(raw_line.decode("utf-8", errors="replace"))
                except json.JSONDecodeError:
                    continue
                if isinstance(msg, dict) and msg.get("id") == expected_id:
                    return msg
                continue

            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise SpeedreadBridgeError(self._format_error("speedread MCP call timed out"))
            ready, _, _ = select.select([fd], [], [], min(remaining, 0.5))
            if not ready:
                if proc.poll() is not None:
                    raise SpeedreadBridgeError(
                        self._format_error(f"speedread MCP exited unexpectedly (code {proc.returncode})")
                    )
                continue
            chunk = os.read(fd, 65536)
            if not chunk:
                code = proc.poll()
                raise SpeedreadBridgeError(
                    self._format_error(f"speedread MCP closed stdout (exit {code})")
                )
            buf.extend(chunk)

    def _close_locked(self) -> None:
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        try:
            if proc.stdin is not None:
                proc.stdin.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=1.5)
        except subprocess.TimeoutExpired:
            proc.terminate()
            try:
                proc.wait(timeout=1.5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=1.0)
        for pipe in (proc.stdout, proc.stderr):
            if pipe is not None:
                try:
                    pipe.close()
                except OSError:
                    pass

    def _format_error(self, message: str) -> str:
        stderr = "\n".join(self._stderr_tail).strip()
        return f"{message}: {stderr}" if stderr else message

    @staticmethod
    def _drain_stderr(pipe: Any, tail: deque[str]) -> None:
        if pipe is None:
            return
        try:
            for raw in pipe:
                text = raw.decode("utf-8", errors="replace").rstrip()
                if text:
                    tail.append(text)
        except OSError:
            pass
