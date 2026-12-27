export interface CheckResult{
  state:"available"|"preparing"|"unavailable";
  title?:string;manifest?:string;reason?:string;
}
export interface Album{
  name:string;id:string;link:string;space:string;member:boolean;
  active:boolean;links:number;caption?:string;reader:CheckResult;
}
export interface Graph{
  library:string;revision:string;id:string;incarnation:number;
  title?:string;bytes?:number;manifest?:string;trashed:boolean;
  albums:Album[];direct?:{id:string;active:boolean;reader:CheckResult};
}
