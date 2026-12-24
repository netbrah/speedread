import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const CODE_EXTS: Record<string, true> = {
  ".rs": true, ".go": true, ".py": true, ".pyi": true, ".ts": true, ".tsx": true,
  ".js": true, ".jsx": true, ".mjs": true, ".cjs": true, ".java": true, ".kt": true,
  ".swift": true, ".c": true, ".h": true, ".cc": true, ".cpp": true, ".hpp": true,
  ".cs": true, ".rb": true, ".php": true, ".scala": true, ".zig": true, ".lua": true,
  ".ex": true, ".exs": true, ".dart": true, ".vue": true, ".svelte": true,
  ".sh": true, ".bash": true, ".zsh": true,
};

const EXEMPT_BASENAMES: Record<string, true> = {
  "SKILL.md": true,
  "transcript.jsonl": true,
  "transcript_full.jsonl": true,
};

const MAX_LINES = 800;
const MAX_BYTES = 46_080;
const MAX_RANGE_LINES = 300;
const MAX_SCAN_BYTES = 2_097_152;

function isDisabled(env: NodeJS.ProcessEnv): boolean {
  const value = (env.SPEEDREAD_HOOK_DISABLE ?? "").trim().toLowerCase();
  return value === "1" || value === "true" || value === "yes";
}

function isUnder(target: string, root: string): boolean {
  const rel = path.relative(root, target);
  return rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel));
}

function parseReadTarget(raw: string): { filePath: string; boundedSmall: boolean } {
  const stripped = raw.replace(/:raw\b/g, "");
  const match = stripped.match(/^(.*?):(\d+(?:-\d+|\+\d+)?|-\d+)$/);
  if (!match) {
    return { filePath: stripped, boundedSmall: false };
  }
  const [, filePath, sel] = match;
  if (sel.startsWith("-")) {
    const count = Number.parseInt(sel.slice(1), 10);
    return { filePath, boundedSmall: count > 0 && count <= MAX_RANGE_LINES };
  }
  if (sel.includes("+")) {
    const [, countStr] = sel.split("+");
    const count = Number.parseInt(countStr, 10);
    return { filePath, boundedSmall: count > 0 && count <= MAX_RANGE_LINES };
  }
  if (sel.includes("-")) {
    const [startStr, endStr] = sel.split("-");
    const start = Number.parseInt(startStr, 10);
    const end = Number.parseInt(endStr, 10);
    if (Number.isFinite(start) && Number.isFinite(end) && end >= start) {
      return { filePath, boundedSmall: end - start + 1 <= MAX_RANGE_LINES };
    }
    return { filePath, boundedSmall: false };
  }
  return { filePath, boundedSmall: true };
}

function oversizedCodeFileSize(filePath: string): number | null {
  if (!Object.hasOwn(CODE_EXTS, path.extname(filePath).toLowerCase())) {
    return null;
  }
  let stat: fs.Stats;
  try {
    stat = fs.statSync(filePath);
  } catch {
    return null;
  }
  if (!stat.isFile()) {
    return null;
  }
  if (stat.size > MAX_BYTES) {
    return stat.size;
  }
  if (stat.size <= MAX_SCAN_BYTES) {
    try {
      const buf = fs.readFileSync(filePath);
      let lines = 1;
      for (let i = 0; i < buf.length; i += 1) {
        if (buf[i] === 0x0a) {
          lines += 1;
          if (lines > MAX_LINES) {
            return stat.size;
          }
        }
      }
    } catch {
      return null;
    }
  }
  return null;
}

interface ToolCallEvent {
  toolName?: unknown;
  input?: Record<string, unknown>;
}

interface ExtensionContext {
  cwd?: unknown;
}

export default function speedreadPreToolUse(pi: {
  on: (
    event: string,
    handler: (event: ToolCallEvent, ctx?: ExtensionContext) => unknown,
  ) => void;
}): void {
  pi.on("tool_call", (event, ctx) => {
    if (isDisabled(process.env)) {
      return;
    }
    if (!event || event.toolName !== "read") {
      return;
    }
    const rawPath = event.input?.path;
    if (typeof rawPath !== "string" || !rawPath || rawPath.includes("://")) {
      return;
    }

    const { filePath, boundedSmall } = parseReadTarget(rawPath);
    if (boundedSmall) {
      return;
    }

    const cwd =
      typeof ctx?.cwd === "string" && ctx.cwd ? ctx.cwd : process.cwd();
    let realCwd: string;
    let realPath: string;
    try {
      realCwd = fs.realpathSync(cwd);
      const expanded = filePath.startsWith("~/")
        ? path.join(os.homedir(), filePath.slice(2))
        : filePath;
      realPath = fs.realpathSync(path.resolve(realCwd, expanded));
    } catch {
      return;
    }

    if (Object.hasOwn(EXEMPT_BASENAMES, path.basename(realPath))) {
      return;
    }

    for (const metaDir of [".agents", ".claude", ".omp"]) {
      const metaRoot = path.join(os.homedir(), metaDir);
      try {
        if (isUnder(realPath, fs.realpathSync(metaRoot))) {
          return;
        }
      } catch {
        // metaRoot may not exist
      }
    }

    if (!isUnder(realPath, realCwd)) {
      return;
    }

    const fileSize = oversizedCodeFileSize(realPath);
    if (fileSize === null) {
      return;
    }

    const sizeKb = Math.max(1, Math.floor(fileSize / 1024));
    return {
      block: true,
      reason:
        `Source file exceeds speedread guard threshold (${MAX_LINES} lines or 46 KB, ` +
        `file is ${sizeKb} KB). Call mcp__speedread_netbrah_speedread_read with ` +
        `targets=["${realPath}"] and base_dir="${realCwd}" (batching any other files or ` +
        `symbols you need), or pass read with a bounded line range (<= ${MAX_RANGE_LINES} lines, e.g. path:1-100).`,
    };
  });
}
