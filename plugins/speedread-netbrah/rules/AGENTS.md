## Reading and searching code

Use `mcp_speedread-netbrah_speedread_read` and `mcp_speedread-netbrah_speedread_search` to read, search, and navigate workspace code. Use built-in tools to edit files (`edit_file` needs no prior `read_file`) and to run builds, tests, git, and programs.

- Batch every file, line range (`path:10-80`), and symbol (`path#Symbol`, `#Symbol`) you need into one `read` call via `targets`. Pass absolute paths, or pass `base_dir` as an absolute directory. Never pass `path` alongside `targets`.
- `search` defaults to `output="matches"` and groups hits under their enclosing symbol and line range. Pass `output="symbols"` only when you expect a few hits, and never on broad queries.
- Expand collapsed `[skeleton]` bodies with `read` using `path#Symbol` or `path:A-B`.
- Do not run `rg`, `grep`, `cat`, `head`, `sed -n`, or `find` in `run_command` to read or search workspace code.
- Reserve `read_file` for images, PDFs, media, files outside the workspace, and Antigravity metadata (`SKILL.md`, `~/.agents/`, `<appDataDir>/mcp/`). Use lazy `trace` only for call graphs or references and lazy `map` only for cold-start repository overviews via `call_mcp_tool`.
