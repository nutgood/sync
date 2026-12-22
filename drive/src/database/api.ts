import type { Bridge } from "../bridge";
import type { DatabasePin } from "../types";

export type Merge = "register" | "counter" | "set" | "text";
export type Rule = {table: string; column: string; merge: Merge};
export type Schema = {version: number; ddl: string; rules: Rule[]};
export type Descriptor = {name: string; schema: Schema; fingerprint?:string};
export type Column = {name: string; datatype: string; required: boolean; merge: Merge; key: number};
export type Table = {name: string; columns: Column[]; implicit: boolean; integer_key:boolean; autoincrement:boolean};
export type Cell = string | number | null | {integer: string} | {blob: string; bytes: number} | {real: string};
export type Param = string | number | null | {integer: string} | {real:string} | {blob: string};
export type Draft = {id:string; created:number; intent:string};
export type Changes = [string,Param][];
export type Query = {columns: string[]; rows: Cell[][]; writable: boolean; total: number};
export type Alternative = {id: string; device: string; initial:boolean; values: Cell[]};
export type Rejected = {seq:number; device:string; id:string; reason:string; pending:boolean; bytes:number};
export type Conflict = {table: string; key: Cell[]; guard:string} & (
  {kind: "cell"; column: string; options: Alternative[]} |
  {kind: "insert"; options: Alternative[]} |
  {kind: "key"; options: Alternative[]} |
  {kind: "constraint"; values: Cell[]; reason: string}
);
export type RowChanges = {initial:boolean; publication:boolean; inserted:number; updated:number; deleted:number; selected:number; combined:number};
export type Change = {seq:number; device:string; generation:number; bytes:number; authored:boolean; changes:RowChanges|null; rejected:string|null};
export type Historical = {query:Query; rows:number; conflicts:number; rejected:number};
export type Snapshot = {
  handle: number; transactions: number; rows: number; pending: number; through: number;
  historyCount:number; listed?:boolean; needsPublication:boolean; newerCopies:number; mayAwaitPublication:boolean; generation:number; floor:number;
  conflicts: Conflict[]; conflictCount: number; rejected:Rejected[]; rejectedCount:number;
  blocked: Draft[]; blockedCount:number;
  pin: DatabasePin | null;
};
export type Opened = Snapshot & {tables: Table[]; recovered:boolean};
export type Loaded = {schema: Schema; tables: Table[]};
export type Execution = {query: Query; state: Snapshot};

export type MigrationPreview = {token:string;conflicts:number;rejected:number; rows:number; bytes:number; tables:{name:string;rows:number}[]; example?:{table:string;query:Query}|null};
export type Active = {descriptor:Descriptor;db:Opened};

type Requests = {
  catalogue: [{}, Descriptor[]];
  inspect: [{schema?: Schema}, Loaded];
  open: [Descriptor & {create:boolean; seed?:string; import?:boolean}, Opened];
  close: [{handle:number}, void];
  pin: [{handle:number; offline:boolean}, Snapshot];
  unpin: [{name:string; version:number}, null];
  refresh: [{handle:number}, Snapshot];
  run: [{handle:number; sql:string; read?:boolean; params?:Param[]}, Execution];
  resolve: [{handle:number; index:number; guard:string; revision?:string}, Snapshot];
  adjust: [{handle:number; index:number; guard:string; values:Changes}, Snapshot];
  prepareMigration: [{handle:number;schema:Schema;sql:string},MigrationPreview];
  commitMigration: [{handle:number;token:string},Active];
  cancelMigration: [{handle:number},void];
  publish: [{handle:number; rows:boolean; generation:number}, Snapshot];
  history: [{handle:number; before?:number}, Change[]];
  historical: [{handle:number; through:number; written:boolean; sql:string; draft?:string}, Historical];
  export: [{handle:number; through?:number; written?:boolean; draft?:string}, Blob];
  recover: [{handle:number; index:number; id:string; private?:boolean}, Blob];
};
export type Action = {[K in keyof Requests]: {kind:K} & Requests[K][0]}[keyof Requests];

export class Client {
  constructor(readonly bridge: Bridge, readonly space:string) {}
  send<K extends keyof Requests>(kind:K, data: Requests[K][0], file?:Blob):Promise<Requests[K][1]> {
    const action = {kind, ...data} as Action;
    return this.bridge.call("sql", {space:this.space, action}, file) as Promise<Requests[K][1]>;
  }
  async read(handle: number, sql:string, params?:Param[]) {
    return (await this.send("run", {handle, sql, params, read:true})).query;
  }
}

export const quote = (s:string) => '"' + s.replaceAll('"','""') + '"';
export const preview = (t:Table) => 'SELECT ' + (t.implicit ? quote(t.columns[0].name)+', ' : '') + '* FROM ' + quote(t.name) + ' LIMIT 100;';
export function display(v:Cell) {
  if (v === null) return "NULL";
  if (typeof v !== "object") return String(v);
  if ("integer" in v) return v.integer;
  if ("real" in v) return v.real;
  return `BLOB · ${v.bytes.toLocaleString()} B`;
}

export const mergeInfo:Record<Merge,{label:string;help:string}> = {
  register:{label:"Register",help:"Keep concurrent values until someone picks one."},
  counter:{label:"Counter",help:"Add each device’s change to the integer total."},
  set:{label:"Set",help:"Merge additions and removals in a JSON array of strings."},
  text:{label:"Text",help:"Combine edits inside a text value using Loro."},
};
export const policy = (s:Schema,t:string,c:string): Merge =>
  s.rules.find(r => r.table === t && r.column === c)?.merge ?? "register";
