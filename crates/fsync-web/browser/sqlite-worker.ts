import type { Download } from "./host";
import type { SqlParameter, SqlValue } from "./sqlite";
import type { Result } from "./wire";

type SqlAction = {kind: string; params?: unknown[]; read?: boolean; create?: boolean};
type Encoded = number | string | null | {buffer: number} | {integer: string} | {real: string};

// This boundary lives inside the replica worker. Send binary bindings to
// Wasm in typed arrays and preserve signed 64-bit integers across JSON.
function encode(value: SqlParameter, buffers: Uint8Array[]) {
  if (typeof value === "bigint") return {integer: String(value)};
  if (value instanceof Uint8Array) return {buffer: buffers.push(value) - 1};
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new TypeError("Expected a finite SQLite number.");
    if (Number.isInteger(value) && !Number.isSafeInteger(value))
      throw new TypeError("Pass 64-bit integer parameters as bigint.");
  }
  if (value !== null && !["number", "string", "boolean"].includes(typeof value))
    throw new TypeError("Invalid SQLite parameter.");
  return value;
}

function decode(value: Encoded, buffers: Uint8Array[]): SqlValue {
  if (value === null || typeof value !== "object") return value;
  // The Rust result encoder appends fresh Uint8Array copies after the input
  // bindings. It never returns a reference to a caller's shared buffer.
  if ("buffer" in value) return buffers[value.buffer] as Uint8Array<ArrayBuffer>;
  if ("integer" in value) return BigInt(value.integer);
  return value.real === "inf" ? Infinity : value.real === "-inf" ? -Infinity : Number(value.real);
}

export function changesDatabase(request: unknown) {
  const action = request as SqlAction;
  switch (action.kind) {
    case "run": return !action.read;
    case "open": return !!action.create;
    case "commitMigration": case "resolve": case "adjust": case "publish": return true;
    default: return false;
  }
}

export async function executeSql(
  request: unknown, run: (payload?: unknown) => Promise<Result<unknown>>, file?: Blob | Blob[],
): Promise<Result<unknown>> {
  const action = request as SqlAction;
  if (action.kind === "export" || action.kind === "recover") {
    const target: Download = {chunks: []};
    await run(target);
    const type = action.kind === "export" ? "application/vnd.sqlite3" : "application/cbor";
    return {value: new Blob(target.chunks, {type})};
  }
  if (action.kind === "run" || action.kind === "historical") {
    const buffers: Uint8Array[] = [];
    action.params = action.params?.map(p => encode(p as SqlParameter, buffers));
    const result = await run(buffers);
    const {query} = result.value as {query: {rows: (Encoded | SqlValue)[][]}};
    for (const row of query.rows) {
      for (let i = 0; i < row.length; i++) row[i] = decode(row[i] as Encoded, buffers);
    }
    return result;
  }
  if (file && (Array.isArray(file) || file.size > 32 * 1024 * 1024))
    throw new RangeError("Choose a SQLite file no larger than 32 MiB.");
  return run(file);
}
