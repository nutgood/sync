import { display, type Cell, type Column, type Param } from "./api";

export const kinds=["TEXT","INTEGER","REAL","BLOB","NULL","DEFAULT"] as const;
export type Field={kind:typeof kinds[number]; raw:string; locked:boolean};

// SQLite's own rules. A whole number in such a column is still a REAL.
const real=(type:string)=>/REAL|FLOA|DOUB/i.test(type) && !/INT|CHAR|CLOB|TEXT|BLOB/i.test(type);

export function field(v:Cell|undefined,column:Column):Field {
  if(v===undefined)return {kind:"DEFAULT",raw:"",locked:false};
  if(v===null)return {kind:"NULL",raw:"",locked:false};
  if(typeof v==="string")return {kind:"TEXT",raw:v,locked:v.includes("\0")};
  if(typeof v==="object" && "blob" in v)return {kind:"BLOB",raw:v.blob,locked:v.bytes*2!==v.blob.length};
  return {kind:typeof v==="number"?Number.isInteger(v) && !real(column.datatype)?"INTEGER":"REAL":"integer" in v?"INTEGER":"REAL",
    raw:display(v),locked:typeof v==="object" && "real" in v};
}

export function parameter(f:Field,name:string):Param {
  if(f.kind==="NULL")return null;
  if(f.kind==="BLOB" && /^(?:[a-fA-F0-9]{2})*$/.test(f.raw))return {blob:f.raw};
  if(f.kind==="INTEGER" && /^[+-]?\d+$/.test(f.raw))return {integer:f.raw};
  if(f.kind==="REAL" && f.raw.trim() && Number.isFinite(Number(f.raw)))return {real:f.raw.trim()};
  if(f.kind==="TEXT")return f.raw;
  throw new Error("Enter a valid "+f.kind+" value for "+name+".");
}
