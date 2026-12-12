# 10 — Search `flow:` and collapsed `read` call hints (prototype)

Formal specification and verification contract for two additive, zero-index,
zero-schema-token navigation aids designed for budget-overflow searches and
collapsed code reads:

1. **Additive `flow:` line in `search`** when matched `[def]` symbols connect
   via code calls across the files `search` already parsed.
2. **Same-file call hints (`-> helper1, helper2`)** on collapsed code bodies in
   `read` (`[skeleton]` and `[outline]`).

## Hard constraints

- **Zero persistent index, zero daemon, zero external runtime dependencies.**
  `Cargo.toml` adds no runtime crates; no files are written to the workspace or
  cache directory. Multi-worktree usage remains instant.
- **`+0` MCP `tools/list` schema tokens.** Shipped tool descriptions, input
  schemas, and `initialize` instructions are byte-identical to `main` (locked at
  `1,578` `o200k_base` tokens in [`definition-tokens.md`](definition-tokens.md)).
- **Zero extra disk reads.** `flow:` inspects only `SearchEntry::Parsed` entries
  already loaded by `search`; `read` reuses the source bytes already loaded for
  the target file.

## Language families

Edges in `flow:` connect symbols only within the same `LangFamily`:

| Family | `LangId` members |
|---|---|
| `Rust` | `Rust` |
| `Python` | `Python` |
| `JsTs` | `JavaScript`, `TypeScript`, `Tsx` |
| `Go` | `Go` |
| `Java` | `Java` |
| `CFamily` | `C`, `Cpp`, `ObjC` |
| `CSharp` | `CSharp` |
| `Ruby` | `Ruby` |
| `Php` | `Php` |
| `Bash` | `Bash` |
| `Swift` | `Swift` |
| `Kotlin` | `Kotlin` |
| `Scala` | `Scala` |
| `Lua` | `Lua`, `Luau` |

Structured data (`Markdown`, `AsciiDoc`, `Json`, `Yaml`, `Toml`) and unknown file types map
to `None` and never participate in code `flow:` or code call hints.

## Output shapes

### 1. `search` `flow:` line

Placed immediately after the preamble line (and AST caveats, if any), before
`Output::Auto` pricing and file blocks:

```text
18 matches in 4 files for /dispatch_request/ in .
flow: {run_cli, handle_mcp} -> search_request -> enforce_budget
==> src/search.rs @...
```

The internal model is a directed call graph $G = (V, E)$ over matched `[def]`
callable definitions (`Function`, `Method`, `Constructor`, `Macro`, `Test`;
types, constants, variables, and properties are never flow nodes), with
self-loops removed. Serialization uses a flat 1-level arrow grammar with zero
nested braces and `min(|S_i|, |S_{i+1}|) == 1` on every arrow:

- Linear chains: `a -> b -> c` (bounded at 6 stages).
- Fan-in / join hubs converging on a shared callee or downstream chain:
  `{run_cli, handle_mcp} -> search_request -> enforce_budget` (capped at 4
  callers per group, avoiding repeating the shared downstream tail).
- Simple 1-level diamonds: `a -> {b, c} -> d` (unambiguous, zero nested braces;
  emitted only when every edge `(a, m)` and `(m, d)` exists in $E$).
- Flat fan-out: terminal `a -> b, c` (or chained tail `a -> b -> c, d`, capped
  at 4 leaves) and asymmetric non-terminal `a -> b -> d; a -> c` (never
  fabricating `c -> d`).
- Clean cycle termination closing on the revisited node (`a -> b -> c -> a`).
- Multi-language family tags (`(ts)`, `(go)`, `(rs)`, `(sh)`, etc.) appended to
  each segment **only** when 2 or more distinct language families emit flows in
  the same result (`0` extra bytes on single-language queries; under tight caps
  where `< 2` tagged families fit, the untagged fallback locks to a single
  family rather than mixing untagged families).
- Independent segments separate with `; `, ranked by priority: production
  before test, non-trivial / multi-file / overflow-touching flows ahead of short
  single-file 1-hop pairs, then longest chain depth, overflow touch, file span,
  edge count, and canonical `(rel_path, sym_start, body)` tiebreaker
  (permutation-invariant with respect to input file order).
- Duplicate bare names within the same language family disambiguate via
  `Owner.name` or minimal `path#name` (with delimiter sanitization and
  deterministic collision breaking), ensuring distinct nodes never collide or
  corrupt flat 1-level parsing.
- When the primary segment exceeds a tight budget cap, wide groups (dropping the
  longest member first) then endpoint stages shrink gracefully to a sound
  backbone subset—or skip to the next fitting segment if still oversized—rather
  than dropping `flow:` entirely, and remaining edges summarize as `; +N` when
  space allows.

### 2. `read` same-file call hints

- **`[skeleton]` / `[compact]`**: appended to collapsed body markers as
  `<indent>⋯ -> helper1, helper2` (capped at 4 names, `, +N` overflow).
- **`[outline]`**: appended to symbol lines as
  `<label> ⋯ -> helper1, helper2` (capped at 3 names, `, +N` overflow). The `⋯`
  separator avoids collision with `-> ReturnType` syntax in Rust, Python, Swift,
  and C++.
- Markdown files retain their existing `→ path#heading` link annotations and
  bottom `links:` trailer unchanged.

## Formal properties

### Group F — `search` `flow:`

- **`F1` (Silence / Zero-Noise):** No `flow:` line is emitted for `Output::Files`,
  CLI `--json`, `--ast`, `< 2` matched `[def]` code symbols, or graphs with
  zero inter-def edges (including self-recursion only, unrelated defs, and
  comment/string/import-only mentions). Output is byte-identical to `main`.
- **`F2` (Same-Language-Family Isolation):** Every edge `(u, v)` satisfies
  `family(u) == family(v) != None`. Cross-family and non-code edges are
  impossible.
- **`F3` (Code-Only AST Soundness):** Every edge `(u, v)` (`u != v`) comes from
  a tree-sitter call node inside `u`'s body (with `u` as innermost enclosing
  callable), outside `SpanKind::{Comment, DirectiveComment, String, Import, ReExport}`,
  and passes qualifier compatibility without guessing ambiguous (`> 2`-way)
  untyped receivers.
- **`F4` (Zero Extra Disk Reads):** Only `SearchEntry::Parsed` entries already
  loaded by `search` are inspected. `SearchEntry::Pending` entries and
  non-matching workspace files are never opened.
- **`F5` (Overflow Survival & Strict Budget Compliance):** `flow:` is capped to
  `<= min(240 bytes, max_bytes / 6)` and `<= min(60 tokens, budget / 5)`
  estimated tokens (whole chains only). Because it sits on line 2 before file
  blocks and `resolve_auto_sources`:
  1. It survives both file-level overflow (`… N more files:`) and token-level
     `enforce_budget` truncation on any valid `budget >= 200`, including edges
     involving `[def]`s whose files overflowed out of the body.
  2. Total output still satisfies `enforce_budget(out, budget)`.
  3. `Output::Auto` accounts for `flow:` in its preamble budget and remains
     byte-identical to its chosen branch.
- **`F6` (Soundness, Permutation Invariance, Cycle Termination & Disambiguation):**
  Every rendered edge expanded from the flat 1-level grammar (`a -> b`,
  `{a, b} -> c`, `a -> b, c`, `a -> {b, c} -> d`) exists in $G = (V, E)$ (zero
  fabricated edges, zero nested braces); output is byte-identical across
  permutations of input files, thread schedules, and hash seeds; cyclic call
  graphs terminate in bounded work without repeating edges; duplicate bare names
  disambiguate deterministically so no edge renders as an ambiguous self-loop.

### Group R — `read` same-file call hints

- **`R1` (`Mode::Full` & Non-Code Byte-Identity):** `Mode::Full`, `Level::Full`,
  `Level::Collapsed`, and all non-code files are byte-identical to `main`.
- **`R2` (Same-File Code-Only Soundness & Silence):** Every hint names a
  distinct same-file target (`target != caller`) invoked via a tree-sitter call
  node outside comments, strings, imports, and re-exports, obeying qualifier
  rules. Bodies with no qualifying same-file calls emit no hint.
- **`R3` (Monotonicity / Non-Bloat):** On every collapsed skeleton/compact range
  `(x, y)`, hints shrink or drop so `marker_bytes + hint_bytes < rendered_lines_bytes`.
  Hence `skeleton.len() <= full.len()` and `compact.len() <= skeleton.len()`.
- **`R4` (Budgeted Inside `fit()` & Non-Displacement):** Call hints are rendered
  before `Doc::cost_bytes` / `fit()`, so `fit()` budgets their exact size during
  degradation. Under tight limits, `fit()` drops code call hints before
  degrading `Skeleton`/`Compact` or forcing fair-share truncation, `outline_fit`
  drops call hints before hiding nested or top-level symbols, and `render_item`
  falls back to unannotated skeleton/compact whenever hints would cause or
  worsen line truncation. Final output always obeys `enforce_budget`.
- **`R5` (Non-Collision, Bubbling & Determinism):** Hints deduplicate in
  first-appearance order. In `[outline]`, shown children own their own calls;
  hidden children's calls bubble up to their nearest shown ancestor (excluding
  self-calls to that ancestor).

### Group S — Schema & Architecture

- **`S1` (`+0` Schema Tokens):** Live MCP `tools/list` and `initialize`
  instructions remain byte-identical to `main` (`tests/fixtures/default_tool_text.json`).
- **`S2` (Stateless & Zero-Dep):** No new crates, no index files, no daemon.

## Verification & evaluation

- **Rust formal property tests:** `src/flow.rs` unit tests (exhaustive round-trip
  edge soundness & completeness over all 64 3-node and 4,096 4-node digraphs,
  320 seeded 5–8 node digraphs with combined fan-in/diamond/fan-out and
  permutation invariance, exhaustive 3-node permutation invariance, 24-way
  `FlowFile` permutation invariance, cycle/figure-8/$K_4$–$K_7$ termination,
  token efficiency vs flat edge lists and JSON adjacency, tight-cap multi-family
  and delimiter-sanitization soundness, Ruby `?`/`!` and PHP `?->` extraction,
  all 19 tree-sitter `LangId`s, Bash command precision) and `tests/flow_hints.rs`
  (end-to-end `F1`–`F6`, `R1`–`R5`, `S1` across all 19 tree-sitter code
  languages and adversarial fixtures).
- **Formal eval verifier:** `.agents/skills/verify-evals/scripts/verify_evals.py`
  properties `P1a`–`P5c` plus group `P6` (`P6a`–`P6d`, including live Python
  round-trip edge soundness, fan-in/diamond/multi-lang/Bash checks).
- **Expanded multi-repo eval corpus & suites:**
  - `evals/corpora.json` expanded with pinned 40-char SHAs for `acorn` (JS),
    `gson` (Java), `jq` (C), and `fmt` (C++) alongside `flask` (Python), `gin`
    (Go), `ripgrep` (Rust + Bash), `zod` (TS), `Alamofire` (Swift), and
    `speedread` (Rust + Bash) — 10 repos across 10 languages.
  - `evals/agy_flow_tasks.json`: 17-task balanced unprompted agent eval suite
    targeting overflow `search` call flows (including Bash fan-in), collapsed
    `read` helper tracing, and silent negative controls.
  - `evals/flow_hints_eval.py`: deterministic stdlib-only offline benchmark
    measuring round-trip flat grammar soundness, precision, recall, silence
    rate, overflow survival, token overhead, monotonicity, budget adherence,
    latency, and MCP schema lock across all 10 repos, 10 languages, and
    multiple budget tiers.
