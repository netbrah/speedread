---
name: verify-evals
description: "Formally verify speedread's evals/ harness, adoption classifier, bootstrap statistics, workspace isolation, and task graders/line-anchors. Use when modifying evals/agy_eval.py, evals/adoption.py, evals/agy_roadmap_tasks.json, evals/agy_scoped_tasks.json, plugins/speedread-netbrah/, or anchored symbols in src/search.rs, src/read.rs, src/json.rs, and src/structural.rs."
---

# Verify `evals/`

Formal verifier for the Antigravity (`agy -p`) evaluation harness, adoption classifier, workspace isolation, statistical estimator, and task suite under `evals/`.

## Run the verifier

One command, zero external dependencies (Python 3 stdlib only, runs in < 1 second):

```sh
python3 .agents/skills/verify-evals/scripts/verify_evals.py
```

Common flags:

```sh
# Include external benchmark corpora (gin, flask, ripgrep, zod, Alamofire) for P5c
python3 .agents/skills/verify-evals/scripts/verify_evals.py --bench <bench-dir>

# Run one group or specific sub-properties
python3 .agents/skills/verify-evals/scripts/verify_evals.py --property P1
python3 .agents/skills/verify-evals/scripts/verify_evals.py --property P3a,P5a

# Strict live preflight: require all bench repos and audit host ~/.gemini/config/plugins/
python3 .agents/skills/verify-evals/scripts/verify_evals.py --bench <bench-dir> --strict-live

# Machine-readable JSON report
python3 .agents/skills/verify-evals/scripts/verify_evals.py --bench <bench-dir> --json
```

Exit code is `0` if every selected property passes, `1` if any property fails. Each failure prints the property ID, plain-English harm, exact file/symbol location, and a minimal counterexample witness.

## Why this tool

Python has no turnkey whole-program deductive verifier, and this repo's host environment ships Python 3 stdlib only (no `hypothesis`, `z3`, `numpy`, or `tlc`; verified with Python 3.14.4). Rather than maintaining a hand-translated model that can drift from the implementation, `.agents/skills/verify-evals/scripts/verify_evals.py` imports and executes the real functions from `evals/agy_eval.py` and `evals/adoption.py` directly using three techniques:

1. **Exhaustive bounded state-space enumeration** over Antigravity NDJSON `step_update` / `text_delta` / `result` event sequences (`P1a`, `P1b`, `P1c`).
2. **Deterministic seeded generators** over repository directory trees, tool-call streams, and statistical trial tables (`P2c`, `P3a`, `P4a`, `P4b`).
3. **Adversarial negative-witness and live source-anchor checks** against `evals/agy_roadmap_tasks.json`, `evals/agy_scoped_tasks.json`, `src/`, and optional `--bench` corpora (`P2a`, `P2b`, `P2d`, `P3b`, `P3c`, `P4c`, `P4d`, `P5a`, `P5b`, `P5c`).

## Coverage record & sync commit

**Sync commit:** `1be33d566454c0ed3a6f297393aa6067a6604e45` (`1be33d5`, plus `evals/` hardening in PR #37)

Check `git diff 1be33d5..HEAD -- evals/ src/search.rs src/read.rs src/json.rs src/structural.rs plugins/speedread-netbrah/` to see whether a change touches verified code:

| File | Covered symbols | Properties |
|---|---|---|
| `evals/agy_eval.py` | `parse_agy_stream` (134–166) | `P1a`, `P1b`, `P1c`, `P1d` |
| `evals/agy_eval.py` | `copy_repo_snapshot` (169–180), `_inject_speedread_bin` (205–222), `_resolve_contained` (304–323), `_remove_path` (326–330), `stage_task_fixtures` (333–374), `_write_plugin_shadow` (377–392), `_discover_global_plugins` (395–407), `_rebrand_eval_plugin` (410–428), `stage_workspace_plugin` (431–504), `prepare_workspace` (507–535), `run_trial` (567–657) | `P2a`, `P2b`, `P2c`, `P2d` |
| `evals/agy_eval.py` | `bootstrap_compare` (698–806), `_rec_total_input` (809–816), `_metric_value` (819–822), `summarize` (867–950) | `P4a`, `P4b`, `P4c`, `P4d` |
| `evals/agy_eval.py` | `grade` (555–564), `_render_log_fixture` (242–266) | `P5a`, `P5b`, `P5c` |
| `evals/adoption.py` | `_parse_args_dict` (130–139), `check_transcript` (366–387), `parse_agy_stream_events` (426–584), `calls_from_agy` (587–592) | `P1a`, `P1b`, `P1c`, `P1d`, `P3a` |
| `evals/adoption.py` | `NATIVE_READ` (68–72), `_RUNNER` (90–94), `speedread_leaf` (109–123), `_unwrap_tool_wrapper` (142–164), `split_segments` (180–226), `_command_words` (232–270), `_segment_is_reader` (280–289), `classify_shell` (292–298), `classify_call` (301–310), `summarize_calls` (313–350) | `P3a`, `P3b`, `P3c` |
| `evals/agy_roadmap_tasks.json` | All 26 tasks (`graders`, `forbidden`, `reference`, `fixtures`) | `P5a`, `P5b`, `P5c` |
| `evals/agy_scoped_tasks.json` | All 3 tasks (`graders`, `reference`) | `P5a`, `P5c` |
| `evals/agy_flow_tasks.json` | All 17 flow/call-hint tasks across 10 repos (`graders`, `forbidden`, `reference`) | `P6a`, `P6b`, `P6c` |
| `evals/corpora.json` | All 12 pinned repos (full 40-char SHAs + live sentinels across 9 external bench repos) | `P6a` |
| `src/flow.rs`, `src/render.rs`, `src/read.rs`, `src/search.rs`, `src/server.rs` | Live binary `F1`–`F6`, `R1`–`R5`, `S1` MCP schema lock | `P6d` |
| `src/search.rs`, `src/read.rs`, `src/json.rs`, `src/structural.rs` | Anchored line numbers for `choose_auto`, `AUTO_MAX_SYMBOLS`, `AUTO_BUDGET_PERCENT`, `MAX_GROUP_BYTES`, `MAX_HITS_PER_FILE`, `MIN_ITEM`, `search`, `load_and_analyze` | `P5c`, `P6c` |
| `plugins/speedread-netbrah/` | `mcp_config.json`, `mcp.json`, `.mcp.json`, `rules/`, `scripts/`, `skills/` | `P2a`, `P2b`, `P2c` |

## Properties & harm

### P1 — Stream parser protocol & differential equivalence

- **P1a (Differential equivalence):** `parse_agy_stream` and `adoption.calls_from_agy` must extract the exact same tool-call list on every Antigravity NDJSON event sequence. **Harm:** Divergence causes `adoption.py check` to disagree with `trials.jsonl` or fall through to the Grok parser.
- **P1b (In-flight safety & `step_id=0`):** Unfinished in-flight tool states (`ACTIVE`, `RUNNING`, `PENDING`, `IN_PROGRESS`, `WAITING`) must never count as completed calls, and `step_id=0` / `id=0` must be treated as a real ID rather than falsy. **Harm:** In-flight updates inflate tool-call counts and double-count the first tool or `agent_response` step.
- **P1c (No silent overwrite or parameter loss):** Distinct completed tool calls across turns or with distinct `tool_call_id`s must never overwrite each other on a reused `step_index`, and terminal `ERROR`/`CANCELLED`/`DONE` events omitting `parameters` must preserve previously captured arguments. **Harm:** Tool steps vanish silently and denied shell reads lose `CommandLine`, misclassifying them as `other`.
- **P1d (Streaming `text_delta` fallback):** When `result` is absent or whitespace-only, streamed `text_delta` chunks (or `agent_response` text) must assemble into `answer`. **Harm:** Timed-out or streaming-only trials grade as empty even when the model emitted the complete answer.

### P2 — Workspace isolation & containment

- **P2a (Global hook & plugin isolation):** Staging a `baseline` workspace and invoking `run_trial` must isolate or shadow non-tested user-global plugins (such as `rtk` in `~/.gemini/config/plugins/`). **Harm:** Global hooks and rules rewrite commands and inject system prompts into benchmarked baseline trials.
- **P2b (Offline & binary pinning):** Staged `candidate` and `--plugin-bin` plugins must set both `SPEEDREAD_BIN` and `SPEEDREAD_NO_DOWNLOAD=1` in `mcp_config.json` and leave no unpatched secondary MCP configs (`mcp.json`, `.mcp.json`). **Harm:** A host loader can spawn an unpinned binary or trigger network downloads mid-benchmark.
- **P2c (Complete rebranding & nested instruction stripping):** Staged workspaces must strip nested `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.agents/`, `.claude/`, `.cursorrules`, and `.mcp.json` files and rewrite every `mcp_speedread-netbrah_speedread_` prefix across all staged plugin files (including overlay scripts and `SKILL.md`). **Harm:** Nested repo instructions bias unprompted trials and unrebranded prefixes point the model at the shadowed global server.
- **P2d (Fixture `from` and `dst` containment):** `stage_task_fixtures` must reject path-traversal and symlink escapes in both fixture `from` (outside `repo_root`) and fixture `dst` (outside `ws_root`). **Harm:** Malicious or misconfigured task specs can exfiltrate host files into workspaces or overwrite files outside the throwaway snapshot.

### P3 — Adoption lexer, classifiers & conservation laws

- **P3a (Accounting conservation):** `code_read_steps == speedread_steps + native_steps + shell_steps`, `tool_calls == code_read_steps + other_steps`, shares equal exact fractions (or `None` when `code_read_steps == 0`), and `check_transcript` agrees on round-tripped NDJSON. **Harm:** Broken accounting corrupts headline adoption percentages and breaks audit reproducibility.
- **P3b (Native & rebranded MCP wrapper soundness):** All Antigravity native read tools (`read_file`, `view_file`, `grep_search`, `find_by_name`, `list_dir`) must classify as `native`, and `call_mcp_tool` targeting `speedread-eval` or `speedread-netbrah_speedread` must classify as `speedread`. **Harm:** Missing native tools artificially inflate `speedread_share`, while missing `speedread-eval` drops adoption to 0%.
- **P3c (Shell lexer & reader/runner soundness):** `split_segments` must handle even-backslash quotes (`echo "\\\\" && rg foo`), `sed --in-place=.bak` must classify as `other`, `env rg foo src` must classify as `shell`, and `cat foo | python3 -c ...` must not be vetoed to `other`. **Harm:** Shell file reads are miscounted as `other` or file edits are miscounted as shell reads.

### P4 — Statistical estimator & token conservation laws

- **P4a (Clustered scaling invariance):** Repeating identical trials per task (`R=1` vs `R=5` on `G=12` heterogeneous tasks) must keep bootstrap CI width invariant (ratio within `[0.85, 1.15]`). **Harm:** Flat trial-level resampling pseudo-replicates tasks, shrinking CIs by `~1/sqrt(R)` and fabricating statistical significance.
- **P4b (Task-pairing invariance):** On `G=16` tasks with heterogeneous scale where `candidate = 0.90 * baseline` on every task, the 95% CI upper bound must stay strictly `< 0.95`. **Harm:** Unpaired resampling lets task-size variance blow the CI past `1.0` (and median CIs to `90.9x`), hiding real speedups.
- **P4c (Zero-denominator & `None` timeout honesty):** Zero-denominator resamples and `None` timed-out trials must not be silently dropped without reporting missing/dropped counts, nor emit a finite CI for a `None` median ratio. **Harm:** Timeouts and zeros silently bias CIs in favor of whichever condition timed out on hard tasks.
- **P4d (Antigravity disjoint token conservation & cache invariance):** Antigravity reports `total_tokens == input_tokens + output_tokens` (excluding `cache_read_tokens`) while `input_tokens` and `cache_read_tokens` are strictly disjoint. `_rec_total_input` must always sum `input_tokens + (cache_read_tokens or 0)` for both cache-hit (`cache_read_tokens > input_tokens`) and cache-miss records, return `None` when `input_tokens is None`, and preserve explicit saved `total_input_tokens`. **Harm:** Dropping `cache_read_tokens` whenever `total_tokens == input_tokens + output_tokens` silently erases cached prompt cost on real `agy` trials and flips benchmark deltas based on cache hit luck.

### P5 — Grader witness soundness & repo line-anchor integrity

- **P5a (Oracle completeness):** Every task's `reference` answer across all 29 tasks (`agy_roadmap_tasks.json` + `agy_scoped_tasks.json`) must score `(1.0, True)`. **Harm:** Broken graders reject even the ground-truth oracle answer.
- **P5b (Adversarial negative-witness rejection):** Concrete wrong answers (omitting `Scaffold`, swapping `7`/`48`, lowercase `f`/`d`/`u`, saying `"no error"`, echoing `"IP-address"`, answering `.gitignore`, or including excluded `context.go`/`*_test.go` files) must fail `grade()`. **Harm:** Loose positive-only case-insensitive regexes award 100% pass rates to wrong or hallucinated answers.
- **P5c (Pinned repo line-anchor integrity):** Every numeric line anchor in `agy_roadmap_tasks.json` and `agy_scoped_tasks.json` must match the real 1-based line number in `src/` (and `--bench` repos when provided). **Harm:** Drifted line numbers penalize agents that read the actual code and reward stale memorized numbers.

### P6 — Expanded flow/call-hints suite, corpus sentinels & live binary invariants

- **P6a (Flow suite & expanded corpora integrity):** All 17 tasks in `evals/agy_flow_tasks.json` must have unique non-colliding IDs, valid phases, clean unprompted prompts, valid regexes, and `score == 1.0` on oracle `reference`; every repo in `evals/corpora.json` must pin a 40-char SHA and satisfy its live sentinel lines under `--bench`.
- **P6b (Flow suite adversarial negative-witness rejection):** 10 concrete wrong answers (reversed call order, header prototype leakage, `.d.ts` stub leakage, hallucinated stdlib hints, reversed cross-file direction, false upward cycles, wrong yes/no answers) must fail `grade()`.
- **P6c (Flow suite live source-anchor integrity):** Every line anchor cited in `evals/agy_flow_tasks.json` must match the live source in `src/` and `--bench` across all 10 repos.
- **P6d (Live binary invariants `F1`–`F6`, `R1`–`R5`, `S1`):** Directly executes the compiled `speedread` binary on adversarial fixtures to verify `search` `flow:` silence (`F1`), language-family isolation (`F2`), overflow survival at `budget=200` (`F5`), cycle termination (`F6`), `read` `Mode::Full` cleanliness (`R1`), skeleton/outline call hints (`R2`, `R5`), body monotonicity (`R3`), and `+0` MCP `tools/list` schema lock (`S1`).

## Status

**22/22 properties pass** (`P1a`–`P6d`, 0 failed) under `--bench <bench-dir> --strict-live`. Findings stay findings: do not weaken properties to make them pass.

## Bounds & assumptions

- **P1a:** Exhaustive over all length-1 and length-2 sequences of 49 event shapes (2,450 streams), all length-3 sequences of 14 representative event shapes (2,744 streams), plus 6 parameter-encoding variants (5,200 total streams). Sequences of length >= 4 or nested JSON malformations outside these shapes are not enumerated.
- **P1b / P1c:** Exhaustive over the 5 in-flight states x `{None, 0, 1}` index/id grid, `0` IDs in `step_id` and `id`, turn-boundary `step_index=0` reuse, distinct `tool_call_id` collision, and 9 in-flight-to-terminal parameter-loss transitions.
- **P2c:** 20 deterministic seeded (`seed=20260411`) synthetic repository trees up to depth 3.
- **P3a:** 500 deterministic seeded (`seed=20260412`) random tool-call streams of length 0–14, each round-tripped through `adoption.check_transcript`.
- **P4a / P4b / P4c:** Deterministic `seed=0` with `n=2000` (`P4a`, `P4b`) or `n=1000` (`P4c`) bootstrap resamples; `P4a` allows `[0.85, 1.15]` Monte Carlo tolerance for `R=5` vs `R=1` CI width ratio.
- **P5c:** Without `--bench`, checks all 4 `speedread` anchored tasks plus the `p4-log-buried-panic` fixture and skips the 12 external bench tasks. Pass `--bench <dir>` (and `--strict-live` to forbid skips) to verify all 17 anchor groups.

## What is NOT covered

- **Live `agy -p` runtime & host plugin loader behavior:** `P2a`–`P2c` verify staged files, environment variables, and CLI argv against a stub binary, not Antigravity's actual plugin discovery or MCP stdio spawn. Run a 1-trial live preflight (`evals/agy_eval.py --max-tasks 1 --keep-workspaces`) before full benchmark sweeps.
- **Other harnesses under `evals/`:** `agent_eval.py`, `coding_eval.py`, `grok_eval.py`, `definition_agent.py`, `search_output_eval.py`, and `budget_eval.py` are out of scope.
- **Full POSIX shell grammar:** `P3c` checks quote/escape splitting, wrapper stripping, and reader/runner edge cases, not command substitution `$(...)`, heredocs, shell functions, or aliases.
- **Non-line-number task facts:** `P5c` verifies numeric line anchors and `p4-log-buried-panic` fixture lines; semantic accuracy of prose facts in external repos is checked only via `P5a` and `P5b`.

## Real bug vs. modeling error

When a property fails after a change:

1. **Read the `witness` line first.** Because `verify_evals.py` executes the real `evals/` functions, a failure is a real behavioral mismatch on that concrete input.
2. **Check whether the contract intentionally changed.**
   - **Real bug** if the witness violates the plain-English promise (e.g., `step_id=0` double-counted, `from` reading `../secret.txt`, `speedread-eval` misclassified as `other`, or `src/search.rs` line numbers drifted from `agy_scoped_tasks.json`). Fix the product code or task JSON, not the verifier.
   - **Verifier/modeling drift** only if an intentional schema change broke a witness harness assumption (for example, `agy_eval.py` intentionally renamed a JSON key in `bootstrap_compare` or a task in `agy_roadmap_tasks.json` was renamed/removed, or a new source file occurrence matches a `P5c` anchor regex). Inspect the exact `check_p*` function in `.agents/skills/verify-evals/scripts/verify_evals.py` and tighten the check without weakening the invariant.

## Updating the verification & advancing the sync commit

Use `/maintain-formal-verification-skill` when `evals/` or anchored `src/` files have drifted without rechecking this skill.

After an intentional change to covered code:

1. Re-run `python3 .agents/skills/verify-evals/scripts/verify_evals.py --bench <bench-dir>`.
2. Update any affected anchor specs or schema expectations in `.agents/skills/verify-evals/scripts/verify_evals.py` without weakening any invariant.
3. Update the **Coverage record & sync commit** table above (symbol line ranges and the sync commit hash) **only after** confirming that every check accurately describes the code at the new commit.
