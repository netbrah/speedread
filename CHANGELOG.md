# Changelog

Notable changes by release. Before 1.0, minor versions may change tool arguments and output formats.

## Fork (`netbrah/speedread`, on upstream `37abea2`) — 0.2.3-netbrah.1

Release notes: [docs/releases/v0.2.3-netbrah.1.md](docs/releases/v0.2.3-netbrah.1.md). Full GitHub release (not a pre-release).

- `flow`, `search`, `read`, and `render` (#52): adds zero-I/O tree-sitter callable graph extraction across all 19 code languages (`src/flow.rs`), emitting an additive non-displacing `flow:` call-chain line in `search` (`->` / `{a, b} -> c -> d, e`, cycle-safe, permutation-invariant, `(lang)` tags only on multi-family output) and same-file collapsed-body call hints (`⋯ -> helper1, helper2`) in `[skeleton]` and `[outline]` `read` views while keeping `Mode::Full` untouched and preserving `compact <= skeleton <= full` monotonicity.
- `trace`, `resolve_local`, and `imports` (#50, #51): adds compact `trace` tails, zero-extra-I/O zero-caller ref/import diagnostics, on-the-fly single-file local receiver disambiguation (`src/resolve_local.rs`), and zero-index single-file import resolution with external-receiver suppression (`src/imports.rs`, with exact-case macOS APFS probing and nested polyglot JS workspace discovery).
- `search` ranking, packing, scopes, and diagnostics (#42, #44, #49): fixes `Pending` (>256) tier inversion, adds shared production/test/vendor/generated path classifiers, tier-weighted `PackingBudget` with weak-tail cliffing, match-anchored `Output::Symbols` windowing, named `sym:line` elision markers, `else (!cond)` branch annotations in `Output::Scopes`, dual-layout overflow directory grouping, and `SPEEDREAD_SEARCH_DEBUG=1`.
- `read`, `diff`, `outline`, `walk`, and `transport` (#41, #43, #45, #46, #48, #49): adds bounded 1 MiB stdio framing (`src/transport.rs`), per-call caps and fair-share `fit()`, linked-worktree `<gitdir>/commondir` exclusion and nested worktree skipping, `ParseOptions` deadline recovery, AST cosmetic `@etag` detection, intra-file rename pairing, `, generated` badges, `[full]` framing, opt-in `SPEEDREAD_DEDUP=1`, acronym/abbreviation symbol hints, C/C++ `#ifdef __cplusplus` guard recovery, AsciiDoc support, backtick `path::Symbol` links, and worktree-safe `git_worktree_diff_hunks`.
- Plugin, evals, and verification (#47, #52, #53): adds `verify_evals.py --self-test` (9 single-defect mutants) and `P6a` to `P6d` (22 live properties total), deterministic `scripts/scale_fixture.py`, expanded 10-repo / 10-language `evals/flow_hints_eval.py` and `evals/agy_flow_tasks.json`, counts `trace` in `evals/adoption.py`, and documents `flow:` and `⋯ ->` call hints in `plugins/speedread-netbrah/rules/speedread.md`.

## Fork (`netbrah/speedread`, on upstream `37abea2`) — 0.2.2-netbrah.1

Release notes: [docs/releases/v0.2.2-netbrah.1.md](docs/releases/v0.2.2-netbrah.1.md). Full GitHub release (not a pre-release).

- `outline` and `render` (Phases 1 and 5): extracts Tier-1 language metadata (`is_public`, `is_test`, attributes/`cfg`, container types, `module_doc`) and AST span kinds (`Comment`, `DirectiveComment`, `String`, `Import`, `ReExport`) for Rust, TypeScript/JS, Python, and Go. `compact_skeleton` elides non-directive comments AST-exact and trims multi-line `///`, `//!`, `/**`, and `/*!` docblocks to their first summary line without dropping compiler or linter directives.
- `search` (Phase 2): adds definition-first ranking (`[def]`, `[test]`, `[cfg(...)]`, and full container headers), tags comment, string, import, and re-export hits, and adds AST-backed `code_only` filtering at zero extra MCP schema tokens.
- `map` (Phase 3): orders public and exported symbols first under `symbols=true`, surfaces first-line module docs and package/worktree badges (`Cargo.toml`, `package.json`, `go.mod`, `pyproject.toml`, linked git worktree branch), collapses dot-directories and sorts regular source directories ahead of non-source and dot-directories.
- `structured` and `read` (Phase 4): summarizes large TOML, JSON, and YAML files as typed schema shapes under tight budgets and collapses repetitive log/JSON blocks while preserving error lines.
- Markdown progressive disclosure (Phase 6): annotates collapsed `[skeleton]` and `[outline]` sections with inline local links (including backtick paths, directory targets, and workspace-root resolution), resolves slug anchors, and compacts Markdown `trace` (`callees`/`refs`) into `L<n> [<Heading>] -> <target>` rows while keeping `Mode::Full` reads free of redundant link trailers.
- Plugin and evals: adds Antigravity `--budget 2800 --max-budget 3200` defaults in `plugins/speedread-netbrah/mcp_config.json`, refines `rules/speedread.md`, adds the zero-dependency `.agents/skills/verify-evals/` formal verification suite (18 properties), and hardens `evals/agy_eval.py` with full host global-plugin shadowing and paired task-clustered bootstrap CIs.

## Fork (`netbrah/speedread`, on upstream `37abea2`) — 0.2.1-netbrah.2

Release notes: [docs/releases/v0.2.1-netbrah.2.md](docs/releases/v0.2.1-netbrah.2.md). Full GitHub release (not a pre-release).

- `search output="auto"` (opt-in): inlines enclosing symbol bodies when at most 3 symbols match and they fit within 25 percent of the budget, and falls back to `matches` otherwise.
- `read`: deduplicates batch targets resolving to the same canonical file, selection, and `@etag` (including symlinks, hard links, and glob overlaps) without shrinking the remaining budget.
- `mcp`: `ReadArgs` now handles `path` alongside `targets` (scoping `base_dir` for valid directories under `--no-cwd-root` and `--restricted`, or merging file targets) instead of failing with `duplicate field targets`. `tools/list` strips repeated `$schema` fields and drops misleading `(default: workspace root)` wording on rootless servers.
- `walk`: admits partial directory batches on macOS when a batch straddles `--max-walk` instead of rejecting the entire batch all-or-nothing.
- Plugin: adds native Google Antigravity support (`.antigravity-plugin/plugin.json`, `mcp_config.json` with all four tools eager, always-on `rules/speedread.md` isolated from Cursor via `"rules": []`, and a `PreToolUse` guard in `hooks.json` plus `scripts/agy_pre_tool_use.py` for unbounded workspace source `read_file` calls above 800 lines or 46,080 bytes). Adds a scoped `evals/agy_eval.py` harness and filters `__pycache__` and `*.py[co]` from `speedread-netbrah-plugin.zip`.

## Fork (`netbrah/speedread`, on upstream `37abea2`) — 0.2.1-netbrah.1

Release notes: [docs/releases/v0.2.1-netbrah.1.md](docs/releases/v0.2.1-netbrah.1.md). Full GitHub release (not a pre-release).

- Docs and crate metadata identify this repository as netbrah's fork of speedread by Brennen Green (MIT preserved) and point install at this fork's releases and [`plugins/speedread-netbrah/`](plugins/speedread-netbrah/).
- Release config publishes this fork: MCP Registry name `io.github.netbrah/speedread`, Homebrew formula URLs on `netbrah/speedread`. The Pages workflow no longer deploys or IndexNow-pings upstream's docs site. Upstream's registry name and docs site are unchanged.
- No change to read, search, trace, or map behavior from 0.2.0-netbrah.3. `--unrestricted` is unchanged.

## Fork (`netbrah/speedread`, on upstream `37abea2`) — 0.2.0-netbrah.3

Pre-release notes: [docs/releases/v0.2.0-netbrah.3.md](docs/releases/v0.2.0-netbrah.3.md). Spec: [docs/specs/08-unfenced-server.md](docs/specs/08-unfenced-server.md).

- `speedread mcp` reads any path a call names, however it is started. Its roots (`--root`, the launch directory, `CLAUDE_PROJECT_DIR`, client roots) say where relative paths and path-less calls resolve; they no longer limit what may be read. **A server registered with `--root DIR` is no longer confined to `DIR`**: add `--restricted` to keep that. `--unrestricted` is still accepted. Commands (`speedread read|search|trace|map|symbols`) are limited to their roots as before.
- Every `outside the workspace` refusal says how to lift it. `map`, `search`, `trace` and the JSON commands used to give only the path.
- Fixed (introduced in 0.2.0-netbrah.2): a fenced server with no folder told the model to use absolute paths, then refused them. The no-folder sentence is now added only when the server is unfenced.
- The plugin skill runs the command line with `--unrestricted`, so the route used where a host starts no local server (Perplexity Computer) reads by absolute path too.

## Fork (`netbrah/speedread`, on upstream `37abea2`) — 0.2.0-netbrah.2

Pre-release notes: [docs/releases/v0.2.0-netbrah.2.md](docs/releases/v0.2.0-netbrah.2.md). Install and publishing guide: [docs/DISTRIBUTION.md](docs/DISTRIBUTION.md).

- No folder to configure. The Claude Desktop bundle no longer asks for one; it and every plugin start `speedread mcp --unrestricted --no-cwd-root`, which reads by absolute path or `base_dir` anywhere the account can read and refuses a path-less call rather than searching the launch directory. Started that way, the server instructions say how to address it.
- One plugin, `plugins/speedread-netbrah/`, for Claude Code, Claude Cowork, Cursor, Grok Build and Perplexity Computer, with marketplace catalogs at the repository root. The plugin is text; its launcher downloads the release binary for the machine once and checks its SHA-256.
- Binaries for macOS (arm64, x86_64) and Linux (x86_64, arm64; static musl). `scripts/fork-release.sh` builds all of them; `scripts/test-launcher.sh` tests the launcher.

## Fork (`netbrah/speedread`, on upstream `37abea2`) — 0.2.0-netbrah.1

Not part of an upstream release. Pre-release notes: [docs/releases/v0.2.0-netbrah.1.md](docs/releases/v0.2.0-netbrah.1.md). Details and measurements: [docs/FORK.md](docs/FORK.md), [docs/specs/](docs/specs/README.md).

- Paths: `--base-dir`, `--no-cwd-root` (`SPEEDREAD_NO_CWD_ROOT=1`) and MCP `base_dir` on every tool. Relative paths and path-less `search`/`map` resolve against a stated base, never an assumed working directory; a server with no root refuses path-less requests instead of walking from `/`. Definition and usage lookups run in the root that contains the target.
- Limits: `--max-walk`, `--deadline-ms` (`SPEEDREAD_MAX_WALK`, `SPEEDREAD_DEADLINE_MS`; 1,000,000 files, 10 s), and MCP `notifications/cancelled` stops the request. The deadline covers parsing as well as walking. An answer cut short ends with `incomplete: …`; silent caps are reported. Reading a named file never walks the tree.
- Memory: `--cache-mb` (`SPEEDREAD_CACHE_MB`, default 256) bounds cached contents and outlines by bytes; the outline cache was bounded by count. A text search stops reading a file at a line longer than 4 MiB and says so (`not fully searched: …`) instead of buffering it. A server hands memory back when a request ends: tree-sitter now shares the program's allocator (its C library used the system `malloc`, whose freed memory glibc kept, so one parse of a 7 MiB file left a server 330 MiB larger for good).
- `trace` finds the files that mention a name once per level and reuses the list for the definition, its namesakes and its call sites (one walk instead of three). A scan that reaches its line limit keeps the files nearest the definition, deterministically. A statement call no longer counts as a definition-looking line when prefiltering candidates.
- `search output=scopes`: hits plus the header lines of the enclosing loops, conditions and branches.
- `search ast=true` (`--ast`, `--lang`): structural patterns with metavariables (`$X.unwrap()`, `router.$METHOD($$$ARGS)`), through `ast-grep-core`. Opt-in; parses every candidate file.
- `trace`: call sites inside closures are marked `λ`; places a function is passed, assigned or returned as a value are listed with `→`.
- Linux: clippy passes with `-D warnings` (macOS-only code gated).

## Unreleased

- Luau: outlines, `path#Symbol`, function-grouped `search` hits and `trace` for `.luau` files, and for `.lua` files that use Luau syntax (recognized by a `--!strict` directive, type aliases or annotations, or because only Luau parses them). Covers type aliases, attributes such as `@native`, and functions in table constructors.
- Lua and Luau: `function M.f()` is named `f` in scope `M`, and `function C:m()` is a method `m` of `C`. `#m`, `#C.m` and `#C:m` all find it, and `trace` resolves `obj:m()` calls. Calls through the standard libraries and Roblox globals (`table.insert`, `task.spawn`, `Instance.new`) are no longer matched to workspace functions of the same name.
- `read path:LINE` outside any symbol (top-level code, or a language without a grammar) returns the enclosing block, found from indentation and closing lines such as `end` and `}`, instead of a fixed 81-line window.

## 0.1.0 (2026-09-26)

First public release. Release notes: [docs/releases/v0.1.0.md](docs/releases/v0.1.0.md).

- MCP server (stdio) and CLI with four primitives: `map`, `search`, `trace` and `read`.
- `read`: batched targets under one token budget: files, ranges, `path:LINE` (the enclosing symbol), `path#Symbol`, `#Symbol`, Markdown sections, JSON/YAML/TOML keys and globs. Oversized files degrade to skeletons and outlines; `path@etag` returns only what changed, with symbol-labelled diffs.
- `search`: hits grouped under their enclosing function or class; `output=symbols` and `output=files`.
- `trace`: callers (depth 1–3), callees, references and implementations, syntactic and receiver-aware.
- `map`: budgeted, importance-weighted repository tree, with top-level symbols on request.
- Content-aware token estimator, and tokenizer profiles (`SPEEDREAD_TOKENIZER=claude|openai|legacy`).
- macOS: `getattrlistbulk` walker, performance-core thread pools, iCloud dataless files fail fast.
- Evals: tool scenarios, budget contract, tokenizer calibration, and real-agent code questions, relationship questions and bug fixes, with raw data.
- Distribution: a prebuilt macOS arm64 binary, a Claude Desktop bundle (`.mcpb`), and publishing to the MCP Registry as `io.github.brennengreen/speedread`.
