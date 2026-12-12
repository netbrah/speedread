#!/usr/bin/env python3

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

MARKER_NAME = ".speedread-scale-fixture"
SUPPORTED_LANGUAGES = ("rust", "ts", "py", "go")
ANCHOR_SYMBOL = "dispatch_scale_batch"
ANCHOR_EDIT_LINE = "scale_edit_checkpoint_v1"
ANCHOR_EDITED_LINE = "scale_edit_checkpoint_v2_benchmark_delta"

_ETAG_RE = re.compile(r"@([0-9a-f]{16})\b")

_RUST_DOMAINS = (
    ("core", "net"),
    ("core", "storage"),
    ("engine", "cache"),
    ("engine", "planner"),
    ("runtime", "scheduler"),
)
_TS_DOMAINS = (
    ("web", "components"),
    ("web", "hooks"),
    ("sdk", "client"),
    ("sdk", "transport"),
    ("shared", "schema"),
)
_PY_DOMAINS = (
    ("ingest", "pipelines"),
    ("analytics", "metrics"),
    ("ml", "features"),
    ("worker", "queues"),
)
_GO_DOMAINS = (
    ("billing", "ledger"),
    ("gateway", "router"),
    ("auth", "tokens"),
    ("indexer", "shards"),
)
_VERBS = (
    "compute",
    "resolve",
    "validate",
    "aggregate",
    "normalize",
    "schedule",
    "transform",
    "reconcile",
    "serialize",
    "compact",
)
_NOUNS = (
    "batch",
    "ledger",
    "snapshot",
    "shard",
    "cursor",
    "manifest",
    "window",
    "envelope",
    "checkpoint",
    "index",
)


def parse_languages(raw: str) -> list[str]:
    langs: list[str] = []
    for part in raw.split(","):
        tok = part.strip().lower()
        if not tok:
            continue
        if tok not in SUPPORTED_LANGUAGES:
            raise ValueError(
                f"unsupported language {tok!r}; expected subset of {', '.join(SUPPORTED_LANGUAGES)}"
            )
        if tok not in langs:
            langs.append(tok)
    if not langs:
        raise ValueError("at least one language must be specified")
    return langs


def _is_fixture_dir(out_dir: Path) -> bool:
    if not out_dir.exists() or out_dir.is_symlink() or not out_dir.is_dir():
        return False
    marker = out_dir / MARKER_NAME
    return marker.is_file() and not marker.is_symlink()


def clean_fixture_dir(out_dir: Path) -> bool:
    if not out_dir.exists() and not out_dir.is_symlink():
        return False
    if not _is_fixture_dir(out_dir):
        raise RuntimeError(
            f"refusing to clean {out_dir}: missing safety marker {MARKER_NAME}"
        )
    shutil.rmtree(out_dir)
    return True


def _prepare_output_dir(out_dir: Path) -> None:
    if out_dir.is_symlink():
        raise RuntimeError(f"refusing to write through symlink output directory: {out_dir}")
    if out_dir.exists():
        if not out_dir.is_dir():
            raise RuntimeError(f"output path exists and is not a directory: {out_dir}")
        entries = list(out_dir.iterdir())
        if entries and not _is_fixture_dir(out_dir):
            raise RuntimeError(
                f"refusing to overwrite non-fixture directory {out_dir}: missing {MARKER_NAME}"
            )
        for child in entries:
            if child.is_dir() and not child.is_symlink():
                shutil.rmtree(child)
            else:
                child.unlink()
    else:
        out_dir.mkdir(parents=True, exist_ok=True)


def _render_anchor_file(lang: str) -> tuple[str, str]:
    if lang == "rust":
        rel = "crates/core/src/settlement.rs"
        body = (
            "pub struct SettlementBatch {\n"
            "    pub batch_id: u64,\n"
            "    pub weight: u64,\n"
            "}\n\n"
            "impl SettlementBatch {\n"
            "    pub fn new(batch_id: u64, weight: u64) -> Self {\n"
            "        Self { batch_id, weight }\n"
            "    }\n\n"
            "    pub fn checksum(&self) -> u64 {\n"
            "        self.batch_id.wrapping_mul(31).wrapping_add(self.weight)\n"
            "    }\n"
            "}\n\n"
            f"pub fn {ANCHOR_SYMBOL}(batch_id: u64, items: &[u64]) -> u64 {{\n"
            f"    let marker = \"{ANCHOR_EDIT_LINE}\";\n"
            "    let total: u64 = items.iter().copied().sum();\n"
            "    let batch = SettlementBatch::new(batch_id, total + marker.len() as u64);\n"
            "    batch.checksum()\n"
            "}\n"
        )
        return rel, body
    if lang == "ts":
        rel = "packages/core/src/settlement.ts"
        body = (
            "export interface SettlementBatch {\n"
            "  batchId: number;\n"
            "  weight: number;\n"
            "}\n\n"
            "export class SettlementCoordinator {\n"
            "  checksum(batch: SettlementBatch): number {\n"
            "    return batch.batchId * 31 + batch.weight;\n"
            "  }\n"
            "}\n\n"
            f"export function {ANCHOR_SYMBOL}(batchId: number, items: number[]): number {{\n"
            f"  const marker = \"{ANCHOR_EDIT_LINE}\";\n"
            "  const total = items.reduce((acc, v) => acc + v, 0);\n"
            "  const coord = new SettlementCoordinator();\n"
            "  return coord.checksum({ batchId, weight: total + marker.length });\n"
            "}\n"
        )
        return rel, body
    if lang == "py":
        rel = "services/core/settlement.py"
        body = (
            "class SettlementBatch:\n"
            "    def __init__(self, batch_id: int, weight: int) -> None:\n"
            "        self.batch_id = batch_id\n"
            "        self.weight = weight\n\n"
            "    def checksum(self) -> int:\n"
            "        return self.batch_id * 31 + self.weight\n\n\n"
            f"def {ANCHOR_SYMBOL}(batch_id: int, items: list[int]) -> int:\n"
            f"    marker = \"{ANCHOR_EDIT_LINE}\"\n"
            "    batch = SettlementBatch(batch_id, sum(items) + len(marker))\n"
            "    return batch.checksum()\n"
        )
        return rel, body
    rel = "services/core/settlement.go"
    body = (
        "package core\n\n"
        "type SettlementBatch struct {\n"
        "\tBatchID uint64\n"
        "\tWeight  uint64\n"
        "}\n\n"
        "func (b SettlementBatch) Checksum() uint64 {\n"
        "\treturn b.BatchID*31 + b.Weight\n"
        "}\n\n"
        f"func {ANCHOR_SYMBOL}(batchID uint64, items []uint64) uint64 {{\n"
        f"\tmarker := \"{ANCHOR_EDIT_LINE}\"\n"
        "\tvar total uint64\n"
        "\tfor _, v := range items {\n"
        "\t\ttotal += v\n"
        "\t}\n"
        "\tbatch := SettlementBatch{BatchID: batchID, Weight: total + uint64(len(marker))}\n"
        "\treturn batch.Checksum()\n"
        "}\n"
    )
    return rel, body


def _render_long_line_file(rng: random.Random) -> tuple[str, str]:
    rel = "vendor/minified_bundle.js"
    alphabet = "abcdefghijklmnopqrstuvwxyz0123456789_"
    chunks = []
    for i in range(512):
        tok = "".join(rng.choice(alphabet) for _ in range(24))
        chunks.append(f"k{i:03d}:'{tok}'")
    minified = "var SCALE_BUNDLE={" + ",".join(chunks) + "};"
    content = (
        "export const BUNDLE_VERSION = 1;\n"
        + minified
        + "\n"
        + f"export function bundleAnchor() {{ return \"{ANCHOR_SYMBOL}\"; }}\n"
    )
    return rel, content


def _render_rust_file(idx: int, rng: random.Random, include_anchor: bool) -> str:
    verb = rng.choice(_VERBS)
    noun = rng.choice(_NOUNS)
    struct_name = f"{verb.capitalize()}{noun.capitalize()}{idx:03d}"
    fn_a = f"{verb}_{noun}_{idx:03d}"
    fn_b = f"verify_{noun}_{idx:03d}"
    scale = rng.randint(3, 97)
    anchor_call = (
        f"    let _anchor = \"{ANCHOR_SYMBOL}\";\n" if include_anchor else ""
    )
    return (
        f"pub struct {struct_name} {{\n"
        "    pub id: u64,\n"
        "    pub factor: u64,\n"
        "}\n\n"
        f"impl {struct_name} {{\n"
        "    pub fn new(id: u64) -> Self {\n"
        f"        Self {{ id, factor: {scale} }}\n"
        "    }\n\n"
        "    pub fn evaluate(&self, input: u64) -> u64 {\n"
        f"        {fn_b}(self.id, input.wrapping_mul(self.factor))\n"
        "    }\n"
        "}\n\n"
        f"pub fn {fn_a}(seed: u64, values: &[u64]) -> u64 {{\n"
        f"{anchor_call}"
        f"    let state = {struct_name}::new(seed);\n"
        "    values.iter().fold(0u64, |acc, &v| acc.wrapping_add(state.evaluate(v)))\n"
        "}\n\n"
        f"pub fn {fn_b}(id: u64, score: u64) -> u64 {{\n"
        f"    score.wrapping_add(id.wrapping_mul({scale}))\n"
        "}\n"
    )


def _render_ts_file(idx: int, rng: random.Random, include_anchor: bool) -> str:
    verb = rng.choice(_VERBS)
    noun = rng.choice(_NOUNS)
    cls_name = f"{verb.capitalize()}{noun.capitalize()}{idx:03d}"
    fn_a = f"{verb}{noun.capitalize()}{idx:03d}"
    fn_b = f"verify{noun.capitalize()}{idx:03d}"
    scale = rng.randint(3, 97)
    anchor_stmt = f"  const anchor = \"{ANCHOR_SYMBOL}\";\n" if include_anchor else ""
    anchor_extra = " + anchor.length" if include_anchor else ""
    return (
        f"export interface {cls_name}Config {{\n"
        "  id: number;\n"
        "  factor: number;\n"
        "}\n\n"
        f"export class {cls_name} {{\n"
        f"  constructor(private readonly cfg: {cls_name}Config) {{}}\n\n"
        "  evaluate(input: number): number {\n"
        f"    return {fn_b}(this.cfg.id, input * this.cfg.factor);\n"
        "  }\n"
        "}\n\n"
        f"export function {fn_a}(seed: number, values: number[]): number {{\n"
        f"{anchor_stmt}"
        f"  const worker = new {cls_name}({{ id: seed, factor: {scale} }});\n"
        f"  return values.reduce((acc, v) => acc + worker.evaluate(v), 0){anchor_extra};\n"
        "}\n\n"
        f"export function {fn_b}(id: number, score: number): number {{\n"
        f"  return score + id * {scale};\n"
        "}\n"
    )


def _render_py_file(idx: int, rng: random.Random, include_anchor: bool) -> str:
    verb = rng.choice(_VERBS)
    noun = rng.choice(_NOUNS)
    cls_name = f"{verb.capitalize()}{noun.capitalize()}{idx:03d}"
    fn_a = f"{verb}_{noun}_{idx:03d}"
    fn_b = f"verify_{noun}_{idx:03d}"
    scale = rng.randint(3, 97)
    anchor_stmt = f"    anchor = \"{ANCHOR_SYMBOL}\"\n" if include_anchor else ""
    anchor_extra = " + len(anchor)" if include_anchor else ""
    return (
        f"class {cls_name}:\n"
        f"    def __init__(self, item_id: int, factor: int = {scale}) -> None:\n"
        "        self.item_id = item_id\n"
        "        self.factor = factor\n\n"
        "    def evaluate(self, value: int) -> int:\n"
        f"        return {fn_b}(self.item_id, value * self.factor)\n\n\n"
        f"def {fn_a}(seed: int, values: list[int]) -> int:\n"
        f"{anchor_stmt}"
        f"    worker = {cls_name}(seed)\n"
        f"    return sum(worker.evaluate(v) for v in values){anchor_extra}\n\n\n"
        f"def {fn_b}(item_id: int, score: int) -> int:\n"
        f"    return score + item_id * {scale}\n"
    )


def _render_go_file(idx: int, rng: random.Random, pkg: str, include_anchor: bool) -> str:
    verb = rng.choice(_VERBS)
    noun = rng.choice(_NOUNS)
    type_name = f"{verb.capitalize()}{noun.capitalize()}{idx:03d}"
    fn_a = f"{verb.capitalize()}{noun.capitalize()}{idx:03d}Run"
    fn_b = f"Verify{noun.capitalize()}{idx:03d}"
    scale = rng.randint(3, 97)
    anchor_stmt = f"\tanchor := \"{ANCHOR_SYMBOL}\"\n" if include_anchor else ""
    anchor_extra = " + uint64(len(anchor))" if include_anchor else ""
    return (
        f"package {pkg}\n\n"
        f"type {type_name} struct {{\n"
        "\tID     uint64\n"
        "\tFactor uint64\n"
        "}\n\n"
        f"func (s {type_name}) Evaluate(input uint64) uint64 {{\n"
        f"\treturn {fn_b}(s.ID, input*s.Factor)\n"
        "}\n\n"
        f"func {fn_a}(seed uint64, values []uint64) uint64 {{\n"
        f"{anchor_stmt}"
        f"\tstate := {type_name}{{ID: seed, Factor: {scale}}}\n"
        "\tvar total uint64\n"
        "\tfor _, v := range values {\n"
        "\t\ttotal += state.Evaluate(v)\n"
        "\t}\n"
        f"\treturn total{anchor_extra}\n"
        "}\n\n"
        f"func {fn_b}(id uint64, score uint64) uint64 {{\n"
        f"\treturn score + id*{scale}\n"
        "}\n"
    )


def _render_doc_file(idx: int, anchor_rel: str, prev_doc: str | None) -> str:
    link_back = f"\nSee also [previous note]({prev_doc}).\n" if prev_doc else ""
    return (
        f"# Scale Architecture Note {idx:03d}\n\n"
        f"Primary settlement entry point: [{Path(anchor_rel).name}](../{anchor_rel}) "
        f"(`{ANCHOR_SYMBOL}`).\n"
        f"{link_back}"
    )


def _ext_for(lang: str) -> str:
    return {"rust": "rs", "ts": "ts", "py": "py", "go": "go"}[lang]


def _render_code_file(lang: str, idx: int, rng: random.Random, pkg: str, include_anchor: bool) -> str:
    if lang == "rust":
        return _render_rust_file(idx, rng, include_anchor)
    if lang == "ts":
        return _render_ts_file(idx, rng, include_anchor)
    if lang == "py":
        return _render_py_file(idx, rng, include_anchor)
    return _render_go_file(idx, rng, pkg, include_anchor)


def _choose_bucket_path(
    bucket: str,
    lang: str,
    idx: int,
    rng: random.Random,
) -> tuple[str, str]:
    ext = _ext_for(lang)
    if bucket == "crates":
        crate_name, mod_name = rng.choice(_RUST_DOMAINS)
        return f"crates/{crate_name}/src/{mod_name}/mod_{idx:04d}.{ext}", mod_name
    if bucket == "packages":
        pkg_name, layer = rng.choice(_TS_DOMAINS)
        return f"packages/{pkg_name}/src/{layer}/mod_{idx:04d}.{ext}", layer
    if bucket == "services":
        if lang == "go":
            svc, sub = rng.choice(_GO_DOMAINS)
            return f"services/{svc}/internal/{sub}/mod_{idx:04d}.{ext}", sub
        svc, sub = rng.choice(_PY_DOMAINS)
        return f"services/{svc}/pipelines/{sub}/mod_{idx:04d}.{ext}", sub
    if bucket == "tests":
        suite = ("unit", "integration", "regression")[idx % 3]
        return f"tests/{suite}/case_{idx:04d}.{ext}", suite
    pkg = ("codec", "transport", "proto")[idx % 3]
    return f"vendor/third_party/{pkg}/dep_{idx:04d}.{ext}", pkg


def compute_manifest_sha256(out_dir: Path) -> str:
    hasher = hashlib.sha256()
    rel_files = sorted(
        p.relative_to(out_dir).as_posix()
        for p in out_dir.rglob("*")
        if p.is_file() and not p.is_symlink()
    )
    for rel in rel_files:
        data = (out_dir / rel).read_bytes()
        hasher.update(rel.encode("utf-8"))
        hasher.update(b"\0")
        hasher.update(str(len(data)).encode("ascii"))
        hasher.update(b"\0")
        hasher.update(data)
        hasher.update(b"\n")
    return hasher.hexdigest()


def generate_fixture(
    out_dir: Path,
    files_count: int,
    seed: int,
    languages: list[str],
) -> dict[str, Any]:
    if files_count < 1:
        raise ValueError("--files must be >= 1")

    _prepare_output_dir(out_dir)

    for top in ("crates", "packages", "services", "tests", "vendor", "docs"):
        (out_dir / top).mkdir(parents=True, exist_ok=True)

    rng = random.Random(seed)
    generated: dict[str, str] = {}

    anchor_rel, anchor_body = _render_anchor_file(languages[0])
    generated[anchor_rel] = anchor_body

    if files_count >= 2:
        long_rel, long_body = _render_long_line_file(rng)
        generated[long_rel] = long_body

    if files_count >= 3:
        doc_target = max(1, min(files_count - len(generated), max(1, files_count // 20)))
        if files_count >= 6:
            doc_target = min(doc_target, max(1, files_count - 5))
        prev_doc: str | None = None
        for d_idx in range(doc_target):
            rel = "docs/architecture.md" if d_idx == 0 else f"docs/guides/note_{d_idx:03d}.md"
            generated[rel] = _render_doc_file(d_idx, anchor_rel, prev_doc)
            prev_doc = Path(rel).name

    remaining = files_count - len(generated)
    buckets = ("crates", "packages", "services", "tests", "vendor")
    preferred_lang = {
        "crates": "rust",
        "packages": "ts",
        "services": "go" if "go" in languages else ("py" if "py" in languages else languages[0]),
        "tests": languages[0],
        "vendor": languages[-1],
    }

    for seq in range(remaining):
        if seq < len(buckets):
            bucket = buckets[seq]
        else:
            bucket = rng.choices(buckets, weights=(26, 24, 24, 16, 10), k=1)[0]

        if bucket == "services":
            svc_langs = [l for l in ("py", "go") if l in languages]
            lang = svc_langs[seq % len(svc_langs)] if svc_langs else languages[seq % len(languages)]
        elif bucket in ("crates", "packages"):
            pref = preferred_lang[bucket]
            lang = pref if pref in languages else languages[seq % len(languages)]
        else:
            lang = languages[seq % len(languages)]

        rel, pkg = _choose_bucket_path(bucket, lang, seq + 1, rng)
        while rel in generated:
            seq_alt = seq + 10_000 + rng.randint(1, 999)
            rel, pkg = _choose_bucket_path(bucket, lang, seq_alt, rng)
        include_anchor = (seq % 17 == 0)
        generated[rel] = _render_code_file(lang, seq + 1, rng, pkg, include_anchor)

    for rel in sorted(generated):
        dst = out_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_text(generated[rel], encoding="utf-8")

    marker_payload = {
        "format": 1,
        "seed": seed,
        "files": len(generated),
        "languages": languages,
        "edit_target": anchor_rel,
        "anchor_symbol": ANCHOR_SYMBOL,
    }
    (out_dir / MARKER_NAME).write_text(
        json.dumps(marker_payload, sort_keys=True, indent=2) + "\n",
        encoding="utf-8",
    )

    manifest_sha256 = compute_manifest_sha256(out_dir)
    return {
        "out": str(out_dir),
        "files": len(generated),
        "seed": seed,
        "languages": languages,
        "edit_target": anchor_rel,
        "anchor_symbol": ANCHOR_SYMBOL,
        "manifest_sha256": manifest_sha256,
    }


def _est_tokens(text: str) -> int:
    raw = len(text.encode("utf-8"))
    return max(1, (raw + 3) // 4) if raw else 0


def _run_cli_op(binary: Path, root: Path, args: list[str]) -> tuple[float, int, str]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        [str(binary), "--root", str(root), *args],
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(
            f"speedread {args!r} exited {proc.returncode}: {proc.stderr.strip()}"
        )
    return elapsed_ms, proc.returncode, proc.stdout


class _McpSession:
    def __init__(self, binary: Path, root: Path, close_timeout: float = 15.0) -> None:
        self._proc = subprocess.Popen(
            [str(binary), "--root", str(root), "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._next_id = 0
        self._stderr_cache: str | None = None
        self._closed = False
        self._close_timeout = close_timeout
        try:
            self._rpc(
                "initialize",
                {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "scale-fixture", "version": "1.0"},
                },
            )
            assert self._proc.stdin is not None
            self._proc.stdin.write(
                json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n"
            )
            self._proc.stdin.flush()
        except BaseException:
            self.close(check=False)
            raise

    def _read_stderr(self) -> str:
        if self._stderr_cache is None:
            if self._proc.stderr is not None and not self._proc.stderr.closed:
                try:
                    self._stderr_cache = self._proc.stderr.read()
                except OSError:
                    self._stderr_cache = ""
            else:
                self._stderr_cache = ""
        return self._stderr_cache

    def _rpc(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        assert self._proc.stdin is not None and self._proc.stdout is not None
        self._next_id += 1
        req_id = self._next_id
        self._proc.stdin.write(
            json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
            + "\n"
        )
        self._proc.stdin.flush()
        while True:
            line = self._proc.stdout.readline()
            if not line:
                stderr = self._read_stderr()
                raise RuntimeError(f"MCP server closed stdout unexpectedly: {stderr.strip()}")
            msg = json.loads(line)
            if msg.get("method") == "roots/list":
                self._proc.stdin.write(
                    json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"roots": []}})
                    + "\n"
                )
                self._proc.stdin.flush()
                continue
            if msg.get("id") == req_id and "method" not in msg:
                if "error" in msg:
                    raise RuntimeError(f"MCP error on {method}: {msg['error']}")
                return msg

    def call_tool(self, name: str, arguments: dict[str, Any]) -> tuple[float, str]:
        t0 = time.perf_counter()
        resp = self._rpc("tools/call", {"name": name, "arguments": arguments})
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        result = resp["result"]
        content = result.get("content") or []
        text = "".join(item.get("text", "") for item in content if isinstance(item, dict))
        if result.get("isError"):
            raise RuntimeError(f"MCP tool {name!r} returned isError: {text.strip()}")
        return elapsed_ms, text

    def close(self, *, check: bool = True) -> int:
        if self._closed:
            rc = self._proc.returncode if self._proc.returncode is not None else -1
            if check and rc != 0:
                raise RuntimeError(f"MCP server exited with code {rc}: {self._read_stderr().strip()}")
            return rc
        self._closed = True
        timed_out = False
        try:
            if self._proc.stdin is not None and not self._proc.stdin.closed:
                try:
                    self._proc.stdin.close()
                except OSError:
                    pass
            try:
                rc = self._proc.wait(timeout=self._close_timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                self._proc.kill()
                rc = self._proc.wait()
            stderr_text = self._read_stderr().strip()
        finally:
            for pipe in (self._proc.stdin, self._proc.stdout, self._proc.stderr):
                if pipe is not None and not pipe.closed:
                    try:
                        pipe.close()
                    except OSError:
                        pass
        if check and (timed_out or rc != 0):
            if timed_out:
                detail = f" ({stderr_text})" if stderr_text else ""
                raise RuntimeError(
                    f"MCP server timed out during shutdown and was killed (rc={rc}){detail}"
                )
            raise RuntimeError(f"MCP server exited with code {rc}: {stderr_text}")
        return rc


def _check_bounds(label: str, text: str, max_bytes: int, max_tokens: int) -> dict[str, int]:
    raw_bytes = len(text.encode("utf-8"))
    est = _est_tokens(text)
    if raw_bytes <= 0:
        raise RuntimeError(f"{label}: empty output")
    if raw_bytes > max_bytes:
        raise RuntimeError(f"{label}: output {raw_bytes} B exceeds bound {max_bytes} B")
    if est > max_tokens:
        raise RuntimeError(f"{label}: estimated {est} tokens exceeds bound {max_tokens}")
    return {"bytes": raw_bytes, "est_tokens": est}


def run_benchmark(binary: Path, info: dict[str, Any]) -> dict[str, Any]:
    root = Path(info["out"])
    anchor_symbol = info["anchor_symbol"]
    edit_target = info["edit_target"]
    edit_path = root / edit_target

    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise RuntimeError(f"speedread binary is missing or not executable: {binary}")

    cold_map_ms, cold_map_rc, cold_map_out = _run_cli_op(binary, root, ["map"])
    cold_search_ms, cold_search_rc, cold_search_out = _run_cli_op(
        binary, root, ["search", anchor_symbol]
    )
    cold_read_ms, cold_read_rc, cold_read_out = _run_cli_op(
        binary, root, ["read", edit_target]
    )

    if anchor_symbol not in cold_search_out:
        raise RuntimeError(f"cold search did not find {anchor_symbol!r}")
    if ANCHOR_EDIT_LINE not in cold_read_out:
        raise RuntimeError(f"cold read did not include expected body of {edit_target}")

    ops: dict[str, Any] = {
        "cold_map": {"exit_code": cold_map_rc, **_check_bounds("cold_map", cold_map_out, 28_000, 7_000)},
        "cold_search": {"exit_code": cold_search_rc, **_check_bounds("cold_search", cold_search_out, 48_000, 12_000)},
        "cold_read": {"exit_code": cold_read_rc, **_check_bounds("cold_read", cold_read_out, 48_000, 12_000)},
    }

    original_text = edit_path.read_text(encoding="utf-8")
    if ANCHOR_EDIT_LINE not in original_text:
        raise RuntimeError(f"edit target {edit_target} missing marker {ANCHOR_EDIT_LINE!r}")
    edited_text = original_text.replace(ANCHOR_EDIT_LINE, ANCHOR_EDITED_LINE, 1)

    session = _McpSession(binary, root)
    try:
        warm_map_ms, warm_map_out = session.call_tool("map", {})
        warm_search_ms, warm_search_out = session.call_tool("search", {"pattern": anchor_symbol})
        if anchor_symbol not in warm_search_out:
            raise RuntimeError(f"warm search did not find {anchor_symbol!r}")
        warm_read_ms, warm_read_out = session.call_tool("read", {"targets": [edit_target]})

        m_old = _ETAG_RE.search(warm_read_out)
        if not m_old:
            raise RuntimeError(f"warm read output missing @etag header for {edit_target}")
        old_etag = m_old.group(1)

        try:
            edit_path.write_text(edited_text, encoding="utf-8")
            etag_ms, etag_out = session.call_tool(
                "read", {"targets": [f"{edit_target}@{old_etag}"]}
            )
        finally:
            edit_path.write_text(original_text, encoding="utf-8")

        if f"(was @{old_etag})" not in etag_out or "no snapshot of" in etag_out:
            raise RuntimeError(f"expected real @etag diff for {edit_target}, got: {etag_out[:240]!r}")
        if ANCHOR_EDITED_LINE not in etag_out:
            raise RuntimeError(f"@etag diff did not include edited line {ANCHOR_EDITED_LINE!r}")
        m_new = _ETAG_RE.search(etag_out)
        if not m_new:
            raise RuntimeError(f"@etag diff output missing new @etag header")
        new_etag = m_new.group(1)
        if new_etag == old_etag:
            raise RuntimeError(f"@etag did not change after editing {edit_target}")
    except BaseException:
        session.close(check=False)
        raise
    mcp_rc = session.close(check=True)

    ops["warm_map"] = _check_bounds("warm_map", warm_map_out, 28_000, 7_000)
    ops["warm_search"] = _check_bounds("warm_search", warm_search_out, 48_000, 12_000)
    ops["warm_read"] = _check_bounds("warm_read", warm_read_out, 48_000, 12_000)
    ops["etag_diff"] = {
        **_check_bounds("etag_diff", etag_out, 48_000, 12_000),
        "old_etag": old_etag,
        "new_etag": new_etag,
    }

    cold_total = cold_map_ms + cold_search_ms + cold_read_ms
    warm_total = warm_map_ms + warm_search_ms + warm_read_ms

    return {
        "manifest_sha256": info["manifest_sha256"],
        "files": info["files"],
        "seed": info["seed"],
        "languages": info["languages"],
        "edit_target": edit_target,
        "anchor_symbol": anchor_symbol,
        "cold_ms": {
            "map": round(cold_map_ms, 2),
            "search": round(cold_search_ms, 2),
            "read": round(cold_read_ms, 2),
            "total": round(cold_total, 2),
        },
        "warm_ms": {
            "map": round(warm_map_ms, 2),
            "search": round(warm_search_ms, 2),
            "read": round(warm_read_ms, 2),
            "total": round(warm_total, 2),
        },
        "etag_ms": round(etag_ms, 2),
        "ops": ops,
        "mcp_exit_code": mcp_rc,
        "bounds_ok": True,
    }


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Deterministic synthetic multi-language scale fixture generator and benchmark."
    )
    ap.add_argument("--out", required=True, help="Target fixture directory.")
    ap.add_argument("--files", type=int, default=400, help="Number of fixture files to generate.")
    ap.add_argument("--seed", type=int, default=42, help="Deterministic PRNG seed.")
    ap.add_argument(
        "--languages",
        default="rust,ts,py,go",
        help="Comma-separated languages from rust,ts,py,go.",
    )
    ap.add_argument(
        "--clean",
        action="store_true",
        help="Remove an existing fixture directory after verifying its safety marker.",
    )
    ap.add_argument(
        "--benchmark",
        action="store_true",
        help="Run map, search, read, and 1-file edit + @etag diff against the generated fixture.",
    )
    ap.add_argument(
        "--speedread",
        default=None,
        help="Path to speedread binary (used with --benchmark).",
    )
    return ap


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    out_dir = Path(args.out).expanduser()

    if args.clean:
        try:
            removed = clean_fixture_dir(out_dir)
        except RuntimeError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
        if removed:
            print(f"cleaned: {out_dir}")
        else:
            print(f"clean: nothing to remove at {out_dir}")
        return 0

    try:
        languages = parse_languages(args.languages)
        info = generate_fixture(out_dir, args.files, args.seed, languages)
    except (ValueError, RuntimeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    if not args.benchmark:
        print(
            f"fixture: {out_dir} files={info['files']} seed={info['seed']} "
            f"languages={','.join(info['languages'])} manifest_sha256={info['manifest_sha256']}"
        )
        return 0

    bin_arg = args.speedread or shutil.which("speedread")
    if not bin_arg:
        print("error: --benchmark requires --speedread <binary> (or speedread on PATH)", file=sys.stderr)
        return 2
    binary = Path(bin_arg).resolve()

    try:
        report = run_benchmark(binary, info)
    except RuntimeError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    print(json.dumps(report, sort_keys=True))
    print(
        f"summary: files={report['files']} seed={report['seed']} "
        f"manifest_sha256={report['manifest_sha256']} "
        f"cold_ms={report['cold_ms']['total']:.2f} "
        f"(map={report['cold_ms']['map']:.2f}, search={report['cold_ms']['search']:.2f}, read={report['cold_ms']['read']:.2f}) "
        f"warm_ms={report['warm_ms']['total']:.2f} "
        f"(map={report['warm_ms']['map']:.2f}, search={report['warm_ms']['search']:.2f}, read={report['warm_ms']['read']:.2f}) "
        f"etag_ms={report['etag_ms']:.2f} bounds=ok"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
