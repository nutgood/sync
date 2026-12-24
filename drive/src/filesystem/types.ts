// Mirrors fsync_proto::filesystem. Keep these node numbers distinct from
// encrypted-space IDs so that no operation implicitly crosses the boundary.
export type Library = {
  id:string; name:string; access:"reader"|"editor"|"owner"; history:"managed"|"full"; keep:number;
};
export type Target = { node:number; revision:number };
export type NativeEntry = Target & {
  parent:number; name:string; kind:"file"|"folder"; version:number;
  size:number; modified:number; deleted:number|null; recoverable:boolean;
};
export type Version = { version:number; size:number; modified:number };
export type Crumb = Pick<NativeEntry,"node"|"name">;
export type Location = { id:string; path:Crumb[]; trash:boolean };
export type Range = {target:Target; offset:number; length:number; version?:number};
export type Action =
  | {op:"list";parent:number;trash?:boolean;after?:number}
  | {op:"changes";after:number}
  | {op:"versions"|"delete"|"purge";target:Target}
  | {op:"mkdir";parent:number;name:string}
  | {op:"move";target:Target;parent:number;name:string}
  | {op:"restore";target:Target;version?:number;parent?:number;name?:string}
  | {op:"emptyTrash";revision:number}
  | {op:"begin";parent:number;name:string;size:number;modified?:number;replace?:Target}
  | {op:"finish";upload:string;copyAs?:string}
  | {op:"uploadStatus"|"cancel";upload:string};
export type Page={kind:"page";revision:number;entries:NativeEntry[];next:number|null;skipped:number};
export type Response =
  | Page
  | {kind:"changes";reset:boolean;revision:number;more:boolean;changes:{node:number;revision:number;from:number|null;to:number|null;purged:boolean}[]}
  | {kind:"versions";versions:Version[]}
  | {kind:"entry";entry:NativeEntry}
  | {kind:"upload";upload:string;offset:number}
  | {kind:"done"};
