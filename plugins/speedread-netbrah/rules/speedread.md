---
trigger: always_on
description: Read, search, map, and trace workspace code with speedread in Google Antigravity
---

## Reading and searching code

Use `mcp_speedread-netbrah_speedread_read`, `mcp_speedread-netbrah_speedread_search`, `mcp_speedread-netbrah_speedread_map`, and `mcp_speedread-netbrah_speedread_trace` to read, search, and navigate workspace code. Use built-in tools to edit files (`edit_file` needs no prior `read_file`) and to run builds, tests, git, and programs.

- Pass `base_dir` as an absolute directory, or pass absolute paths, on every speedread call (`read`, `search`, `map`, and `trace`).
- Batch every file, line range (`path:10-80`), and symbol (`path#Symbol`, `#Symbol`) you need into one `read` call via `targets`. Over-budget `.log` files and large JSON arrays auto-collapse while keeping error/anomaly lines; collapsed Markdown `[skeleton]`/`[outline]` sections annotate resolved linked targets inline (`→`), and collapsed code bodies annotate same-file callees (`⋯ ->`).
- `search` defaults to `output="matches"` with `[def]` declarations ranked first (with a compact `flow:` call-chain line when matched definitions call one another); pass `code_only=true` to exclude comments and strings, and `output="auto"` to inline small hit sets while keeping broad queries compact (avoid `output="symbols"` on broad queries).
- Use `map` to explore directories (shows package markers; `symbols=true` adds module docs and public-first definitions) and `trace` for code call graphs or Markdown link graphs (`callees`/`refs`, `depth=2` for multi-hop doc chains).
- Expand collapsed `[skeleton]` bodies with `read` using `path#Symbol` or `path:A-B`.
- Do not run `rg`, `grep`, `cat`, `head`, `sed -n`, `find`, `ls`, or `tree` in `run_command` to inspect workspace code.
- Reserve `read_file` for images, PDFs, media, files outside the workspace, and external Antigravity metadata (`~/.agents/`, `<appDataDir>/mcp/`, and single small external `SKILL.md` files); use speedread for workspace skills, playbooks, and multi-file skill directories.
