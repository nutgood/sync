import type { Bridge } from "../bridge";
import type { Action, Cell, Merge, Param, Requests, Schema, Table } from "../../../crates/fsync-web/browser/sqlite-types";
export type * from "../../../crates/fsync-web/browser/sqlite-types";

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
