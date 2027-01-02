export type AnyRecord = Record<string, unknown>;

export function isRecord(value: unknown): value is AnyRecord {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function asRecord(value: unknown): AnyRecord {
  return isRecord(value) ? value : {};
}

export function asArray<T = unknown>(value: unknown): T[] {
  return Array.isArray(value) ? (value as T[]) : [];
}

/**
 * Picks the first defined non-null property across camelCase / snake_case keys.
 */
export function pick<T = unknown>(obj: unknown, ...keys: string[]): T | undefined {
  if (!isRecord(obj)) {
    return undefined;
  }
  for (const key of keys) {
    const val = obj[key];
    if (val !== undefined && val !== null) {
      return val as T;
    }
  }
  return undefined;
}

export function pickStr(obj: unknown, ...keys: string[]): string | undefined {
  const val = pick(obj, ...keys);
  if (val === undefined) return undefined;
  if (typeof val === "string") return val;
  if (typeof val === "number" || typeof val === "boolean" || typeof val === "bigint") {
    return String(val);
  }
  return undefined;
}

export function pickNum(obj: unknown, ...keys: string[]): number | undefined {
  const val = pick(obj, ...keys);
  if (typeof val === "number" && Number.isFinite(val)) return val;
  if (typeof val === "string" && val.trim().length > 0) {
    const parsed = Number(val);
    if (Number.isFinite(parsed)) return parsed;
  }
  return undefined;
}

export function pickBool(obj: unknown, ...keys: string[]): boolean | undefined {
  const val = pick(obj, ...keys);
  if (typeof val === "boolean") return val;
  if (typeof val === "string") {
    if (val.toLowerCase() === "true") return true;
    if (val.toLowerCase() === "false") return false;
  }
  return undefined;
}

export function pickArr<T = unknown>(obj: unknown, ...keys: string[]): T[] {
  const val = pick(obj, ...keys);
  return Array.isArray(val) ? (val as T[]) : [];
}
