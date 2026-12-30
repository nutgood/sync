import type { Invoke } from "./connection.js";
import type { Opened, Param, Query, Requests, Schema, Snapshot } from "./sqlite-types.js";

/** Large integers come back as bigint. BLOBs are complete, unshared
 * byte arrays, ready for file streams and Web Crypto without a copy. */
export type SqlValue = number | bigint | string | null | Uint8Array<ArrayBuffer>;
export type SqlParameter = SqlValue | boolean | Uint8Array | SqlReal;
/** Bind a REAL explicitly. Whole numbers otherwise bind as an INTEGER, and
 * those outside the safe integer range need a bigint or this form. */
export type SqlReal = {real: number};
/** Values for a conflict can also repeat the tagged forms in state.conflicts. */
export type SqlChanges = readonly (readonly [column: string, value: SqlParameter | Param])[];
export type SqlQuery = Omit<Query, "rows"> & {rows: SqlValue[][]};
type Commands = Omit<Requests, "run" | "adjust" | "historical"> & {
  adjust: [Omit<Requests["adjust"][0], "values"> & {values: SqlChanges}, Snapshot];
  run: [{handle: number; sql: string; params?: readonly SqlParameter[]; read: boolean},
    {query: SqlQuery; state: Snapshot}];
  historical: [Requests["historical"][0], Omit<Requests["historical"][1], "query"> & {query: SqlQuery}];
};
type Source = {seed?: string; from?: never} | {seed?: never; from?: Blob};
type Revision = {through?: number; written?: boolean; draft?: string};
export type Database = Awaited<ReturnType<ReturnType<typeof sqlite>["open"]>>;

// Shared memory can never reach a shared worker. The browser drops the
// whole message there, without an error on this side. Send a copy.
function unshared<T>(value: T) {
  return value instanceof Uint8Array && Object.prototype.toString.call(value.buffer) === "[object SharedArrayBuffer]" ?
    new Uint8Array(value) : value;
}

export function sqlite(invoke: Invoke, space: string) {
  const send = async <K extends keyof Commands>(kind: K, data: Commands[K][0], file?: Blob) =>
    (await invoke<Commands[K][1]>({op: "sql", space, action: {...data, kind}}, undefined, file)).value;

  function database(opened: Opened) {
    const {handle, tables, recovered} = opened;
    let state: Snapshot = opened;
    let closed = false;
    function current() {
      if (closed) throw new Error("This database is closed.");
      return handle;
    }
    const snapshot = async (pending: Promise<Snapshot>) => state = await pending;
    async function run(read: boolean, sql: string, params?: readonly SqlParameter[]) {
      const result = await send("run", {handle: current(), sql, params: params?.map(unshared), read});
      state = result.state;
      return result.query;
    }
    return {
      tables, recovered,
      get state() { return state; },
      /** Read the current local snapshot. No implicit network requests. */
      query: (sql: string, params: readonly SqlParameter[] = []) => run(true, sql, params),
      /** Execute one statement and commit its changes to the local outbox. */
      execute: (sql: string, params: readonly SqlParameter[] = []) => run(false, sql, params),
      /** Execute a SQL script as one atomic change. */
      batch: (sql: string) => run(false, sql),
      /** Reconcile new entries with this snapshot. Check state.conflicts afterwards. */
      refresh: () => snapshot(send("refresh", {handle: current()})),
      pin: (offline = true) => snapshot(send("pin", {handle: current(), offline})),
      resolve: (index: number, guard: string, revision?: string) =>
        snapshot(send("resolve", {handle: current(), index, guard, revision})),
      /** Repair a constraint or key conflict. Values follow the same rules as query parameters. */
      adjust: (index: number, guard: string, values: SqlChanges) =>
        snapshot(send("adjust", {
          handle: current(), index, guard, values: values.map(([column, value]) => [column, unshared(value)] as const),
        })),
      publish: () => snapshot(send("publish", {
        handle: current(), rows: state.needsPublication, generation: state.generation,
      })),
      history: (before?: number) => send("history", {handle: current(), before}),
      historical: (sql: string, through: number, written = false, draft?: string) =>
        send("historical", {handle: current(), sql, through, written, draft}),
      export: ({through, written, draft}: Revision = {}) =>
        send("export", {handle: current(), through, written, draft}),
      recover: (index: number, id: string, privateDraft = false) =>
        send("recover", {handle: current(), index, id, private: privateDraft}),
      prepareMigration: (schema: Schema, sql: string) =>
        send("prepareMigration", {handle: current(), schema, sql}),
      cancelMigration: () => send("cancelMigration", {handle: current()}),
      async commitMigration(token: string) {
        const {descriptor, db} = await send("commitMigration", {handle: current(), token});
        return {descriptor, db: database(db)};
      },
      async close() {
        if (closed) return;
        closed = true;
        await send("close", {handle});
      },
    };
  }

  return {
    catalogue: () => send("catalogue", {}),
    /** Extract a file's DDL for review, or validate a trusted schema locally.
     * A trigger that cannot run is an error for a new database. For an
     * existing one, it is returned as a warning and open still works. */
    inspect: (input: Schema | Blob, {existing = false}: {existing?: boolean} = {}) =>
      input instanceof Blob ? send("inspect", {}, input) : send("inspect", {schema: input, existing}),
    unpin: (name: string, version: number) => send("unpin", {name, version}),
    /** Open the application's schema without executing any discovered DDL. */
    open: async (name: string, schema: Schema) =>
      database(await send("open", {name, schema, create: false})),
    /** Initialize and publish a new schema for discovery by other devices. */
    async create(name: string, schema: Schema, {seed, from}: Source = {}) {
      if (seed !== undefined && from !== undefined) throw new TypeError("Choose a seed or a file.");
      return database(await send("open", {name, schema, create: true, seed, import: !!from}, from));
    },
  };
}
