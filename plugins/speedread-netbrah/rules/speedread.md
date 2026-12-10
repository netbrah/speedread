---
trigger: always_on
description: Read, search, map, and trace workspace code with speedread in Google Antigravity
---

## Reading and searching code

Use `mcp_speedread-netbrah_speedread_read`, `mcp_speedread-netbrah_speedread_search`, `mcp_speedread-netbrah_speedread_map`, and `mcp_speedread-netbrah_speedread_trace` to read, search, and navigate workspace code. Use built-in tools to edit files (`edit_file` needs no prior `read_file`) and to run builds, tests, git, and programs.

- Pass `base_dir` as an absolute directory, or pass absolute paths, on every speedread call (`read`, `search`, `map`, and `trace`).
- Batch every file, line range (`path:10-80`), and symbol (`path#Symbol`, `#Symbol`) you need into one `read` call via `targets`.
- `search` defaults to `output="matches"` and groups hits under their enclosing symbol and line range; pass `output="auto"` to inline small hit sets and fall back to compact matches on broad queries (avoid `output="symbols"` on broad queries).
- Use `map` to explore directories (`symbols=true` for top-level definitions) and `trace` for callers, callees, references, and implementations.
- Expand collapsed `[skeleton]` bodies with `read` using `path#Symbol` or `path:A-B`.
- Do not run `rg`, `grep`, `cat`, `head`, `sed -n`, `find`, `ls`, or `tree` in `run_command` to inspect workspace code.
- Reserve `read_file` for images, PDFs, media, files outside the workspace, and Antigravity metadata (`SKILL.md`, `~/.agents/`, `<appDataDir>/mcp/`).
