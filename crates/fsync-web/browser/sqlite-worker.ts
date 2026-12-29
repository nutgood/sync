import type { Download } from "./host";
import type { SqlChanges, SqlParameter, SqlValue } from "./sqlite";
import type { Result } from "./wire";

type SqlAction = {kind: string; params?: unknown[]; values?: unknown[]};
type Encoded = number | string | null | {buffer: number} | {integer: string} | {real: string};

// The shortest decimal form identifies every finite double exactly.
function real(value: number) {
  if (typeof value !== "number" || !Number.isFinite(value)) throw new TypeError("Expected a finite SQLite number.");
  return {real: Object.is(value, -0) ? "-0" : String(value)};
}

// This boundary lives inside the replica worker. Send binary bindings to
// Wasm in typed arrays and preserve signed 64-bit integers across JSON.
function encode(value: SqlParameter, buffers: Uint8Array[]) {
  if (typeof value === "bigint") return {integer: String(value)};
  if (value instanceof Uint8Array) return {buffer: buffers.push(value) - 1};
  if (typeof value === "number") {
    if (Number.isSafeInteger(value)) return value;
    // A number past the signed 64-bit range can only be a REAL. Below that
    // it may be an integer ID that has already lost precision.
    if (Number.isInteger(value) && value < 2 ** 63 && value >= -(2 ** 63))
      throw new TypeError("Pass 64-bit integer parameters as bigint, or a REAL as {real: value}.");
    return real(value);
  }
  if (value !== null && typeof value === "object") return real(value.real);
  if (value !== null && !["string", "boolean"].includes(typeof value))
    throw new TypeError("Invalid SQLite parameter.");
  return value;
}

// A conflict lists its values in the engine's own tagged text forms. Those
// are lossless already. The engine rejects an incomplete BLOB preview.
function change([column, value]: SqlChanges[number], buffers: Uint8Array[]) {
  const tagged = value !== null && typeof value === "object" && !(value instanceof Uint8Array) &&
    ["integer", "real", "blob"].some(form => typeof (value as Record<string, unknown>)[form] === "string");
  return [column, tagged ? value : encode(value as SqlParameter, buffers)];
}

function decode(value: Encoded, buffers: Uint8Array[]): SqlValue {
  if (value === null || typeof value !== "object") return value;
  // The Rust result encoder appends fresh Uint8Array copies after the input
  // bindings. It never returns a reference to a caller's shared buffer.
  if ("buffer" in value) return buffers[value.buffer] as Uint8Array<ArrayBuffer>;
  if ("integer" in value) return BigInt(value.integer);
  return value.real === "inf" ? Infinity : value.real === "-inf" ? -Infinity : Number(value.real);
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
  if (action.kind === "adjust") {
    const buffers: Uint8Array[] = [];
    action.values = (action.values as SqlChanges[number][]).map(item => change(item, buffers));
    return run(buffers);
  }
  if (file && (Array.isArray(file) || file.size > 32 * 1024 * 1024))
    throw new RangeError("Choose a SQLite file no larger than 32 MiB.");
  return run(file);
}
