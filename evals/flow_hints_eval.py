#!/usr/bin/env python3
"""Deterministic multi-repo benchmark for search `flow:` and collapsed `read` call hints.

Evaluates a compiled `speedread` binary across 10 repositories spanning 10
programming languages (Bash, C, C++, Go, Java, JavaScript, Python, Rust, Swift,
TypeScript) under both overflow and standard token budgets.

Stdlib-only (zero external dependencies). Usage:

    python3 evals/flow_hints_eval.py --bench /path/to/bench \\
        --speedread target/release/speedread [--json out.json]
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, NamedTuple

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent


class SearchPositiveCase(NamedTuple):
    id: str
    repo: str
    lang: str
    pattern: str
    extra_args: list[str]
    must_match_flow_regexes: list[str]
    forbidden_flow_regexes: list[str]


class ReadHintCase(NamedTuple):
    id: str
    repo: str
    lang: str
    rel_path: str
    outline_must_match: list[str]
    skeleton_must_match: list[str]
    forbidden_in_outline: list[str]


SEARCH_POSITIVE: list[SearchPositiveCase] = [
    SearchPositiveCase(
        "flask-dispatch",
        "flask",
        "Python",
        "dispatch_request",
        [],
        [r"full_dispatch_request -> Flask\.dispatch_request"],
        [],
    ),
    SearchPositiveCase(
        "flask-url-for",
        "flask",
        "Python",
        "url_for",
        [],
        [r"helpers\.py#url_for -> Flask\.url_for"],
        [],
    ),
    SearchPositiveCase(
        "gin-abort",
        "gin",
        "Go",
        "Abort",
        [],
        [
            r"AbortWithError -> AbortWithStatus -> Abort",
            r"\{AbortWithStatusPureJSON, AbortWithStatusJSON\} -> Abort",
        ],
        [],
    ),
    SearchPositiveCase(
        "gin-query-dag",
        "gin",
        "Go",
        "Query",
        [],
        [r"\{Query, DefaultQuery\} -> GetQuery -> GetQueryArray -> initQueryCache"],
        [r"initQueryCache -> Query"],
    ),
    SearchPositiveCase(
        "gin-bind-dag",
        "gin",
        "Go",
        "Bind",
        ["context.go"],
        [r"\{Bind, BindJSON, BindXML, BindQuery\} -> MustBindWith -> ShouldBindWith"],
        [r"ShouldBindWith -> (?:Context\.)?Bind"],
    ),
    SearchPositiveCase(
        "ripgrep-build",
        "ripgrep",
        "Rust",
        "build",
        [],
        [r"WalkBuilder\.build.*-> build_ignore -> build_with_cwd -> build_global -> GitignoreBuilder\.build"],
        [],
    ),
    SearchPositiveCase(
        "ripgrep-bash-utils",
        "ripgrep",
        "Bash",
        "builder|is_musl|is_x86|is_arm|gcc_prefix|architecture",
        ["ci/utils.sh"],
        [
            r"builder -> is_x86_64 -> architecture",
            r"\{gcc_prefix, is_x86, is_arm\} -> architecture",
            r"builder -> is_musl",
        ],
        [],
    ),
    SearchPositiveCase(
        "alamofire-perform",
        "Alamofire",
        "Swift",
        "perform",
        ["Source/"],
        [r"\{performEagerlyIfNecessary, Session\.readyToPerform\} -> perform -> .*performUploadRequest.* -> performSetupOperations"],
        [],
    ),
    SearchPositiveCase(
        "alamofire-download-no-prop-dup",
        "Alamofire",
        "Swift",
        "serializingDownload|downloadTask|didCreateInitialURLRequest|func request",
        ["Source/Core/Request.swift", "Source/Features/EventMonitor.swift", "Source/Features/Concurrency.swift"],
        [
            r"didCreateInitialURLRequest -> EventMonitor\.request",
            r"serializingDownloadedFileURL -> serializingDownload -> downloadTask",
        ],
        [r"-> Request\.request\b", r"serializingDownload -> downloadTask; serializingDownload -> downloadTask"],
    ),
    SearchPositiveCase(
        "acorn-parse",
        "acorn",
        "JavaScript",
        "parse",
        ["acorn/src/"],
        [
            r"index\.js#parse -> Parser\.parse",
            r"index\.js#parseExpressionAt -> Parser\.parseExpressionAt",
        ],
        [],
    ),
    SearchPositiveCase(
        "gson-tojson",
        "gson",
        "Java",
        "toJson",
        [],
        [r"\{Gson\.toJsonTree, Main\.toJson\} -> Gson\.toJson"],
        [],
    ),
    SearchPositiveCase(
        "jq-compile",
        "jq",
        "C",
        "compile",
        ["src/"],
        [r"jq_compile -> jq_compile_args -> block_compile -> compile"],
        [],
    ),
    SearchPositiveCase(
        "jq-block-bind",
        "jq",
        "C",
        "block_bind",
        [],
        [r"block_bind -> block_bind_each -> block_bind_subblock -> block_bind_subblock_inner"],
        [],
    ),
    SearchPositiveCase(
        "speedread-skeleton",
        "speedread",
        "Rust",
        "skeleton",
        ["src/"],
        [r"skeleton -> skeleton_with_links -> skeleton_with_annotations"],
        [],
    ),
    SearchPositiveCase(
        "speedread-search",
        "speedread",
        "Rust",
        "search_request|pub fn search",
        ["src/search.rs"],
        [r"search -> search_request"],
        [],
    ),
    SearchPositiveCase(
        "speedread-bash-launcher",
        "speedread",
        "Bash",
        "say|die|sha256_of|fetch",
        ["plugins/speedread-netbrah/skills/speedread/scripts/speedread.sh"],
        [r"die -> say", r"fetch -> sha256_of"],
        [],
    ),
    SearchPositiveCase(
        "fmt-vprint",
        "fmt",
        "C++",
        "vprint|print",
        ["include/fmt/format-inl.h"],
        [r"vprint -> vprint_buffered -> print", r"vprintln -> print"],
        [],
    ),
]

SEARCH_SILENT = [
    ("gin-abortwithstatus-silent", "gin", "Go", "AbortWithStatus", []),
    ("gin-cookie-stdlib-silent", "gin", "Go", "Cookie", []),
    ("acorn-isidentifier-silent", "acorn", "JavaScript", "isIdentifier", []),
    ("jq-block-compile-single-def", "jq", "C", "block_compile", []),
    ("speedread-choose-auto-single-def", "speedread", "Rust", "choose_auto", ["src/search.rs"]),
    ("flask-dispatch-files-mode", "flask", "Python", "dispatch_request", ["--output", "files"]),
    ("jq-compile-files-mode", "jq", "C", "compile", ["src/", "--output", "files"]),
]

READ_HINTS: list[ReadHintCase] = [
    ReadHintCase(
        "flask-app",
        "flask",
        "Python",
        "src/flask/app.py",
        [
            r"def dispatch_request\([^)]*\).*⋯ -> raise_routing_exception, make_default_options_response, ensure_sync",
            r"def full_dispatch_request\([^)]*\).*⋯ -> preprocess_request, dispatch_request, handle_user_exception",
            r"def wsgi_app\([^)]*\).*⋯ -> request_context, full_dispatch_request, handle_exception",
        ],
        [
            r"⋯ -> raise_routing_exception, make_default_options_response, ensure_sync",
            r"⋯ -> preprocess_request, dispatch_request, handle_user_exception, finalize_request",
        ],
        [],
    ),
    ReadHintCase(
        "gin-context",
        "gin",
        "Go",
        "context.go",
        [
            r"func \(c \*Context\) AbortWithStatus\(.*⋯ -> Status, Abort",
            r"func \(c \*Context\) AbortWithError\(.*⋯ -> AbortWithStatus, Error",
        ],
        [r"⋯ -> Status, Abort"],
        [
            r"initQueryCache\(\).*⋯ -> .*Query",
            r"SetCookieData\(.*⋯ -> .*SetCookie",
            r"ShouldBindWith\(.*⋯ -> .*Bind",
            r"SaveUploadedFile\(.*⋯ -> .*Copy",
            r"requestHeader\(.*⋯ -> .*Get",
            r"func \(c \*Context\) Header\(.*⋯ -> .*Set",
            r"FileAttachment\(.*⋯ -> .*(?:Set|Header)",
        ],
    ),
    ReadHintCase(
        "ripgrep-dir",
        "ripgrep",
        "Rust",
        "crates/ignore/src/dir.rs",
        [r"pub\(crate\) fn build\(&self\) -> Ignore ⋯ -> build_with_cwd"],
        [],
        [],
    ),
    ReadHintCase(
        "zod-v3-types",
        "zod",
        "TypeScript",
        "packages/zod/src/v3/types.ts",
        [
            r"parse\(data: unknown.*⋯ -> safeParse",
            r"safeParse\(data: unknown.*⋯ -> _parseSync, handleResult",
            r'"~validate"\(data: unknown.*⋯ -> _parseSync, _parseAsync',
        ],
        [r"⋯ -> _parseSync, handleResult"],
        [
            r'"~validate".*toLowerCase',
            r'"~validate".*includes',
            r"function isValidJWT\(.*⋯ -> .*parse",
            r"_getCached\(\).*⋯ -> .*shape",
            r"ZodType\.catch",
        ],
    ),
    ReadHintCase(
        "alamofire-session",
        "Alamofire",
        "Swift",
        "Source/Core/Session.swift",
        [
            r"func cancelAllRequests\(.*⋯ -> withAllRequests",
            r"func performUploadRequest\(.*⋯ -> performSetupOperations",
        ],
        [r"⋯ -> withAllRequests"],
        [r"open func download\(_ convertible: any URLRequestConvertible.*⋯ -> .*request\b"],
    ),
    ReadHintCase(
        "acorn-regexp",
        "acorn",
        "JavaScript",
        "acorn/src/regexp.js",
        [
            r"eat\(ch, forceU = false\) ⋯ -> current, advance",
            r"function isUnicodePropertyValueCharacter\(ch\) ⋯ -> isUnicodePropertyNameCharacter, isDecimalDigit",
        ],
        [r"⋯ -> current, advance"],
        [],
    ),
    ReadHintCase(
        "gson-gson",
        "gson",
        "Java",
        "gson/src/main/java/com/google/gson/Gson.java",
        [
            r"public void toJson\(Object src, Type typeOfSrc, Appendable writer\).*⋯ -> newJsonWriter",
            r"public void toJson\(Object src, Type typeOfSrc, JsonWriter writer\).*⋯ -> getAdapter",
            r"public <T> TypeAdapter<T> getDelegateAdapter\(.*⋯ -> getAdapter",
        ],
        [r"⋯ -> newJsonWriter"],
        [r"toJson\(Object src, Type typeOfSrc\).*⋯ -> toString"],
    ),
    ReadHintCase(
        "jq-compile",
        "jq",
        "C",
        "src/compile.c",
        [
            r"static int block_bind_subblock\(.*⋯ -> block_bind_subblock_inner",
            r"static int block_bind_each\(.*⋯ -> block_has_only_binders, block_bind_subblock, inst_block",
            r"int block_compile\(.*⋯ -> count_cfunctions, compile",
        ],
        [r"⋯ -> block_has_only_binders, block_bind_subblock, inst_block"],
        [],
    ),
    ReadHintCase(
        "fmt-format-inl",
        "fmt",
        "C++",
        "include/fmt/format-inl.h",
        [
            r"auto to_decimal\(T x\).*⋯ -> divide_exact",
            r"FMT_FUNC auto format_zmij\(.*⋯ -> to_decimal",
        ],
        [r"⋯ -> divide_exact"],
        [],
    ),
    ReadHintCase(
        "speedread-read",
        "speedread",
        "Rust",
        "src/read.rs",
        [
            r"pub fn read\(e: &Engine, req: &ReadRequest\) -> String ⋯ -> read_request",
            r"fn fit\(e: &Engine, items: &mut \[Item\], budget: usize, numbers: bool\) ⋯ ->",
        ],
        [r"⋯ -> read_request"],
        [],
    ),
    ReadHintCase(
        "ripgrep-bash-utils-read",
        "ripgrep",
        "Bash",
        "ci/utils.sh",
        [
            r"gcc_prefix\(\) ⋯ -> architecture",
            r"is_x86_64\(\) ⋯ -> architecture",
            r"builder\(\) ⋯ -> is_musl, is_x86_64",
        ],
        [r"⋯ -> is_musl, is_x86_64"],
        [],
    ),
    ReadHintCase(
        "speedread-bash-launcher-read",
        "speedread",
        "Bash",
        "plugins/speedread-netbrah/skills/speedread/scripts/speedread.sh",
        [
            r"die\(\) ⋯ -> say",
            r"fetch\(\) ⋯ -> sha256_of",
        ],
        [r"⋯ -> sha256_of"],
        [],
    ),
]

VALID_FLOW_TAGS = frozenset({
    "rs", "py", "ts", "js", "go", "java", "c", "cpp", "objc", "cs",
    "rb", "php", "sh", "swift", "kt", "scala", "lua", "luau",
})


def parse_flow_line_edges(flow_line: str) -> list[tuple[str, str]]:
    if not flow_line.startswith("flow: "):
        raise ValueError(f"missing 'flow: ' prefix: {flow_line!r}")
    body = flow_line[len("flow: "):].rstrip("\n")
    parts = body.split("; ")
    edges: list[tuple[str, str]] = []
    for pidx, part in enumerate(parts):
        if pidx + 1 == len(parts) and part.startswith("+") and " -> " not in part:
            if not part[1:].isdigit() or int(part[1:]) <= 0:
                raise ValueError(f"invalid overflow suffix {part!r}")
            continue
        seg = part.strip()
        if seg.endswith(")") and " (" in seg:
            base, tag_part = seg.rsplit(" (", 1)
            tag = tag_part[:-1]
            if tag not in VALID_FLOW_TAGS:
                raise ValueError(f"invalid language family tag {tag!r} in {part!r}")
            seg = base
        stage_strs = seg.split(" -> ")
        if len(stage_strs) < 2:
            raise ValueError(f"segment lacks arrow: {part!r}")
        stages: list[list[str]] = []
        for sidx, st in enumerate(stage_strs):
            is_last = sidx + 1 == len(stage_strs)
            if st.startswith("{") or st.endswith("}"):
                if not (st.startswith("{") and st.endswith("}")):
                    raise ValueError(f"unbalanced braces in {st!r}")
                inner = st[1:-1]
                if "{" in inner or "}" in inner or "->" in inner:
                    raise ValueError(f"nested syntax inside braces {st!r}")
                items = [x.strip() for x in inner.split(", ")]
                if len(items) < 2 or any(not x for x in items):
                    raise ValueError(f"brace group needs >= 2 labels: {st!r}")
                stages.append(items)
            elif ", " in st:
                if not is_last:
                    raise ValueError(f"unbraced comma list in non-final stage {st!r}")
                if "{" in st or "}" in st:
                    raise ValueError(f"stray brace in terminal fan-out {st!r}")
                items = [x.strip() for x in st.split(", ")]
                if len(items) < 2 or any(not x for x in items):
                    raise ValueError(f"terminal fan-out needs >= 2 labels: {st!r}")
                stages.append(items)
            else:
                if not st or "{" in st or "}" in st or "," in st:
                    raise ValueError(f"invalid singleton label {st!r}")
                stages.append([st])
        for a, b in zip(stages, stages[1:]):
            if len(a) > 1 and len(b) > 1:
                raise ValueError(f"ambiguous Group -> Group transition in {part!r}")
            for u in a:
                for v in b:
                    edges.append((u, v))
    return edges


def resolve_repo(repo_name: str, bench_dir: Path) -> Path:
    if repo_name == "speedread":
        return REPO_ROOT
    return bench_dir / repo_name


def run_cli(speedread_bin: Path, root: Path, args: list[str]) -> tuple[str, float]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        [str(speedread_bin), "--root", str(root), *args],
        capture_output=True,
        text=True,
        check=True,
        timeout=30,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return proc.stdout, elapsed_ms


def flow_line_of(out: str) -> str | None:
    for line in out.splitlines():
        if line.startswith("flow: "):
            return line
    return None


def verify_mcp_schema_lock(speedread_bin: Path) -> dict[str, Any]:
    fixture = json.loads((REPO_ROOT / "tests" / "fixtures" / "default_tool_text.json").read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="sr-schema-") as td:
        proc = subprocess.Popen(
            [str(speedread_bin), "--root", td, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        assert proc.stdin is not None and proc.stdout is not None
        try:
            proc.stdin.write(
                json.dumps({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": {"name": "flow-eval", "version": "0"},
                    },
                })
                + "\n"
            )
            proc.stdin.flush()
            init_resp = json.loads(proc.stdout.readline())
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}) + "\n")
            proc.stdin.flush()
            list_line = proc.stdout.readline()
            list_resp = json.loads(list_line)
        finally:
            proc.kill()
            proc.wait()

    expected_props = {
        "map": ["base_dir", "budget", "depth", "globs", "path", "symbols"],
        "read": ["base_dir", "budget", "line_numbers", "mode", "targets"],
        "search": [
            "ast", "base_dir", "budget", "case", "code_only", "context",
            "globs", "lang", "literal", "output", "paths", "pattern", "word",
        ],
        "trace": ["base_dir", "budget", "depth", "direction", "target"],
    }
    tools = list_resp["result"]["tools"]
    by_name = {t["name"]: t for t in tools}
    tool_names = [t["name"] for t in tools]
    desc_matches = all(by_name[k]["description"] == fixture["tools"][k] for k in ("map", "read", "search"))
    instr_locked = fixture["instructions"]
    got_instr = init_resp["result"]["instructions"]
    instr_matches = got_instr in (
        instr_locked,
        instr_locked.replace("`trace` follows callers, callees, references and implementations; ", "", 1),
    )
    props_match = (
        set(by_name.keys()).issubset(set(expected_props.keys()))
        and all(
            sorted(by_name[name]["inputSchema"]["properties"].keys()) == expected_props[name]
            for name in by_name
        )
    )
    ok = desc_matches and instr_matches and props_match
    return {
        "passed": ok,
        "tool_names": tool_names,
        "desc_matches": desc_matches,
        "instr_matches": instr_matches,
        "props_match": props_match,
        "tools_list_bytes": len(list_line.encode("utf-8")),
    }


def run_eval(speedread_bin: Path, bench_dir: Path, budgets: list[int]) -> dict[str, Any]:
    search_pos_rows = []
    for cid, repo, lang, pat, extra, patterns, forbidden in SEARCH_POSITIVE:
        root = resolve_repo(repo, bench_dir)
        if not root.is_dir():
            search_pos_rows.append({"id": cid, "repo": repo, "lang": lang, "skipped": True})
            continue
        per_budget = {}
        all_ok = True
        for b in budgets:
            out, ms = run_cli(speedread_bin, root, ["search", pat, *extra, "--budget", str(b)])
            fl = flow_line_of(out)
            matched = [bool(fl and re.search(rx, fl)) for rx in patterns]
            forbid_hit = [bool(fl and re.search(rx, fl)) for rx in forbidden]
            grammar_err = None
            parsed_edge_count = 0
            if fl is not None:
                try:
                    parsed_edge_count = len(parse_flow_line_edges(fl))
                except ValueError as exc:
                    grammar_err = str(exc)
            overflowed = ("… " in out and "more files:" in out) or ("⋯ truncated" in out)
            flow_bytes = len(fl.encode("utf-8")) + 1 if fl else 0
            line_idx = 1 if (fl and len(out.splitlines()) >= 2 and out.splitlines()[1] == fl) else None
            ok = (
                fl is not None
                and grammar_err is None
                and parsed_edge_count > 0
                and all(matched)
                and not any(forbid_hit)
                and flow_bytes <= 240
                and line_idx == 1
            )
            all_ok &= ok
            per_budget[str(b)] = {
                "passed": ok,
                "flow_line": fl,
                "flow_bytes": flow_bytes,
                "parsed_edges": parsed_edge_count,
                "grammar_err": grammar_err,
                "overflowed": overflowed,
                "line_index": line_idx,
                "elapsed_ms": round(ms, 2),
                "pattern_hits": matched,
                "forbidden_hits": forbid_hit,
            }
        search_pos_rows.append({
            "id": cid,
            "repo": repo,
            "lang": lang,
            "passed": all_ok,
            "budgets": per_budget,
        })

    search_silent_rows = []
    for cid, repo, lang, pat, extra in SEARCH_SILENT:
        root = resolve_repo(repo, bench_dir)
        if not root.is_dir():
            search_silent_rows.append({"id": cid, "repo": repo, "lang": lang, "skipped": True})
            continue
        out, ms = run_cli(speedread_bin, root, ["search", pat, *extra, "--budget", "800"])
        fl = flow_line_of(out)
        search_silent_rows.append({
            "id": cid,
            "repo": repo,
            "lang": lang,
            "passed": fl is None,
            "flow_line": fl,
            "elapsed_ms": round(ms, 2),
        })

    read_rows = []
    for cid, repo, lang, rel, ol_pats, sk_pats, forbid_pats in READ_HINTS:
        root = resolve_repo(repo, bench_dir)
        if not root.is_dir():
            read_rows.append({"id": cid, "repo": repo, "lang": lang, "skipped": True})
            continue
        ol_out, ol_ms = run_cli(speedread_bin, root, ["read", rel, "--mode", "outline", "--budget", "24000"])
        sk_out, sk_ms = run_cli(speedread_bin, root, ["read", rel, "--mode", "skeleton", "--budget", "40000"])
        full_out, full_ms = run_cli(speedread_bin, root, ["read", rel, "--mode", "full", "--budget", "120000"])
        tight_out, _ = run_cli(speedread_bin, root, ["read", rel, "--mode", "auto", "--budget", "400"])

        ol_hits = [bool(re.search(rx, ol_out)) for rx in ol_pats]
        sk_hits = [bool(re.search(rx, sk_out)) for rx in sk_pats]
        forbid_hits = [bool(re.search(rx, ol_out)) for rx in forbid_pats]
        full_clean = ("⋯ ->" not in full_out) and ("⋯\n" not in full_out)
        full_bytes = len(full_out.encode("utf-8"))
        sk_bytes = len(sk_out.encode("utf-8"))
        ol_bytes = len(ol_out.encode("utf-8"))
        monotonic = sk_bytes <= full_bytes
        tight_bytes = len(tight_out.encode("utf-8"))
        ol_hint_lines = sum(1 for ln in ol_out.splitlines() if "⋯ -> " in ln)
        sk_hint_lines = sum(1 for ln in sk_out.splitlines() if "⋯ -> " in ln)

        ok = all(ol_hits) and all(sk_hits) and not any(forbid_hits) and full_clean and monotonic
        read_rows.append({
            "id": cid,
            "repo": repo,
            "lang": lang,
            "path": rel,
            "passed": ok,
            "outline_hits": ol_hits,
            "skeleton_hits": sk_hits,
            "forbidden_triggered": forbid_hits,
            "full_clean": full_clean,
            "monotonic_sk_le_full": monotonic,
            "full_bytes": full_bytes,
            "skeleton_bytes": sk_bytes,
            "outline_bytes": ol_bytes,
            "tight_400_bytes": tight_bytes,
            "outline_hint_lines": ol_hint_lines,
            "skeleton_hint_lines": sk_hint_lines,
            "outline_ms": round(ol_ms, 2),
            "skeleton_ms": round(sk_ms, 2),
            "full_ms": round(full_ms, 2),
        })

    schema = verify_mcp_schema_lock(speedread_bin)

    active_pos = [r for r in search_pos_rows if not r.get("skipped")]
    active_sil = [r for r in search_silent_rows if not r.get("skipped")]
    active_read = [r for r in read_rows if not r.get("skipped")]

    summary = {
        "repos_tested": len({r["repo"] for r in active_pos + active_sil + active_read}),
        "languages_tested": sorted({r["lang"] for r in active_pos + active_sil + active_read}),
        "search_positive_passed": sum(1 for r in active_pos if r["passed"]),
        "search_positive_total": len(active_pos),
        "search_silent_passed": sum(1 for r in active_sil if r["passed"]),
        "search_silent_total": len(active_sil),
        "read_hints_passed": sum(1 for r in active_read if r["passed"]),
        "read_hints_total": len(active_read),
        "mcp_schema_locked": schema["passed"],
    }
    return {
        "summary": summary,
        "schema": schema,
        "search_positive": search_pos_rows,
        "search_silent": search_silent_rows,
        "read_hints": read_rows,
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--bench", type=Path, required=True, help="Directory with pinned bench repositories.")
    ap.add_argument("--speedread", type=Path, required=True, help="Path to compiled speedread binary.")
    ap.add_argument("--budgets", default="300,2000", help="Comma-separated search budgets to test.")
    ap.add_argument("--json", type=Path, default=None, help="Optional path to write full JSON report.")
    args = ap.parse_args(argv)

    budgets = [int(x) for x in args.budgets.split(",") if x.strip()]
    report = run_eval(args.speedread.resolve(), args.bench.resolve(), budgets)
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    s = report["summary"]
    print(
        f"flow-hints-eval: repos={s['repos_tested']} langs={len(s['languages_tested'])} "
        f"({', '.join(s['languages_tested'])})"
    )
    print(
        f"  search positive : {s['search_positive_passed']}/{s['search_positive_total']} passed "
        f"(budgets={budgets})"
    )
    print(f"  search silent   : {s['search_silent_passed']}/{s['search_silent_total']} passed")
    print(f"  read call hints : {s['read_hints_passed']}/{s['read_hints_total']} passed")
    print(f"  MCP schema lock : {'PASS' if s['mcp_schema_locked'] else 'FAIL'} ({report['schema']['tools_list_bytes']} bytes)")

    all_ok = (
        s["search_positive_passed"] == s["search_positive_total"]
        and s["search_silent_passed"] == s["search_silent_total"]
        and s["read_hints_passed"] == s["read_hints_total"]
        and s["mcp_schema_locked"]
    )
    if not all_ok:
        for group_name in ("search_positive", "search_silent", "read_hints"):
            for row in report[group_name]:
                if not row.get("skipped") and not row.get("passed"):
                    print(f"  FAIL [{group_name}] {row['id']}: {json.dumps(row)}")
    return 0 if all_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
