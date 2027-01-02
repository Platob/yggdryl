import { readFile } from "node:fs/promises";
import path from "node:path";

async function readStreamText(stream: NodeJS.ReadableStream): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const chunk of stream) {
    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : Buffer.from(chunk as Uint8Array));
  }
  return Buffer.concat(chunks).toString("utf8");
}

function parseJsonOrJsonlRows(raw: string): Record<string, unknown>[] {
  const trimmed = raw.trim();
  if (!trimmed) {
    return [];
  }

  try {
    const parsed = JSON.parse(trimmed) as unknown;
    if (Array.isArray(parsed)) {
      return parsed as Record<string, unknown>[];
    }
    if (typeof parsed === "object" && parsed !== null) {
      const obj = parsed as Record<string, unknown>;
      if (Array.isArray(obj["rows"])) {
        return obj["rows"] as Record<string, unknown>[];
      }
      return [obj];
    }
  } catch {
    // Try JSON Lines fallback
  }

  const lines = trimmed
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.length > 0);
  const rows: Record<string, unknown>[] = [];
  for (const line of lines) {
    const item = JSON.parse(line) as unknown;
    if (typeof item !== "object" || item === null || Array.isArray(item)) {
      throw new Error("Expected JSON object rows in input.");
    }
    rows.push(item as Record<string, unknown>);
  }
  return rows;
}

/**
 * Resolves JSON/JSONL row array from `--input <json-or-@file-or-path>` or piped stdin.
 */
export async function resolveInputRows(
  inputOpt: string | undefined,
  cwd: string,
  stdin?: NodeJS.ReadableStream | string,
  isTTY = true,
): Promise<Record<string, unknown>[]> {
  if (inputOpt !== undefined && inputOpt.trim() !== "" && inputOpt.trim() !== "-") {
    const spec = inputOpt.trim();
    if (spec.startsWith("@")) {
      const filePath = path.resolve(cwd, spec.slice(1));
      const content = await readFile(filePath, "utf8");
      return parseJsonOrJsonlRows(content);
    }
    if (spec.startsWith("[") || spec.startsWith("{")) {
      return parseJsonOrJsonlRows(spec);
    }
    // Optimistically read as file path first, falling back to inline JSON parse
    try {
      const filePath = path.resolve(cwd, spec);
      const content = await readFile(filePath, "utf8");
      return parseJsonOrJsonlRows(content);
    } catch (err) {
      const code = (err as NodeJS.ErrnoException)?.code;
      if (code && code !== "ENOENT" && code !== "EINVAL") {
        throw err;
      }
      return parseJsonOrJsonlRows(spec);
    }
  }

  if (typeof stdin === "string") {
    return parseJsonOrJsonlRows(stdin);
  }
  if (stdin && (!isTTY || inputOpt?.trim() === "-")) {
    const raw = await readStreamText(stdin);
    return parseJsonOrJsonlRows(raw);
  }

  throw new Error(
    "No input rows provided. Pass `--input '[{\"id\":1}]'`, `--input @rows.json`, or pipe JSON/JSONL via stdin.",
  );
}
