import type { NativeEntry } from "./types";

export type Dialog=
  | {kind:"info"|"folder"|"note"}
  | {kind:"empty";count:number;revision:number}
  | {kind:"preview"|"delete"|"restore"|"purge"|"rename"|"move"|"versions";file:NativeEntry};
