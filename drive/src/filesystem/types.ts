// Mirrors fsync_proto::filesystem. Keep these node numbers distinct from
// encrypted-space IDs so that no operation implicitly crosses the boundary.
export type Library = {
  id:string; name:string; access:"reader"|"editor"|"owner"; history:"managed"|"full"; keep:number; trashDays?:number;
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
export type MigrationReview={
  files:number; folders:number; bytes:number; readers:number; editors:number;
  versions:number; trash:number; uploads:number; pending:number; ignored:number;
  unsupported:number; changed:boolean;
};
export type Change={node:number;revision:number;from:number|null;to:number|null;purged:boolean};
export type Usage={
  files:number;bytes:number;trashItems:number;trashBytes:number;trashDays:number|null;
  historyBytes:number;maxHistoryBytes:number|null;pendingFiles:number;stagedBytes:number;
  maxStagedBytes:number;availableBytes:number;minFreeBytes:number;deferred:number;
};
export type PendingUpload={
  upload:string;parent:number;name:string;size:number;offset:number;expires:number;
  replace:Target|null;modified:number|null;
};
export type SkipNotice={name:string;reason:"unavailable"|"ignored"|"unsupported"};
export type Action =
  | {op:"usage"|"uploads"|"reviewMigration"}
  | {op:"uploadChecksums";upload:string;offset:number;through:number}
  | {op:"list";parent:number;trash?:boolean;after?:number}
  | {op:"changes";after:number}
  | {op:"versions"|"purge";target:Target}
  | {op:"delete";target:Target}
  | {op:"mkdir";parent:number;name:string}
  | {op:"move";target:Target;parent:number;name:string}
  | {op:"restore";target:Target;version?:number;parent?:number;name?:string}
  | {op:"emptyTrash";revision:number}
  | {op:"begin";parent:number;name:string;size:number;modified?:number;replace?:Target}
  | {op:"finish";upload:string;copyAs?:string}
  | {op:"uploadStatus"|"cancel";upload:string};
// Only this listing advances scope. Older servers have the library-wide revision alone.
export type Page={kind:"page";revision:number;scope?:number;entries:NativeEntry[];next:number|null;skipped:number;notices?:SkipNotice[]};
export type Response =
  | Page
  | {kind:"usage";usage:Usage}
  | {kind:"migration";review:MigrationReview;blocked:boolean;running?:boolean}
  | {kind:"uploads";uploads:PendingUpload[]}
  | {kind:"checksums";checksums:string[]}
  | {kind:"changes";reset:boolean;revision:number;more:boolean;changes:Change[]}
  | {kind:"versions";versions:Version[]}
  | {kind:"entry";entry:NativeEntry}
  | {kind:"upload";upload:string;offset:number}
  | {kind:"done"};
