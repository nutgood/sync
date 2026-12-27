export interface CheckResult{
  state:"available"|"preparing"|"unavailable";
  title?:string;manifest?:string;reason?:string;
}
export interface Album{
  name:string;id:string;link:string;space:string;member:boolean;
  active:boolean;links:number;caption?:string;reader:CheckResult;
}
export interface Graph{
  published:number;imported:number;note?:string;feed?:Feed;
  library:string;revision:string;id:string;incarnation:number;
  title?:string;bytes?:number;manifest?:string;trashed:boolean;
  albums:Album[];direct?:{id:string;active:boolean;reader:CheckResult};
}

export interface Feed{
  cut:number;part:number;complete:boolean;idle:boolean;verified:boolean;
  paths:number;items:number;bytes:number;pages:number;needsSnapshot:boolean;
  catalog?:{
    collections:number;links:number;direct:number;verified:number;
    objects:{id:string;title?:string;revision:string}[];
  };
}
