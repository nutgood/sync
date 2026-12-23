import { message } from "../bridge";
import { saveBlob } from "../common";
import { syncOrigin } from "../endpoint";
import { safeName, target } from "../model";
import type { Session } from "../session";
import { ROOT, type Draft, type Item } from "../types";
import { extension, formats } from "./formats";
import type { Editor } from "./handlers";

const noLock="This file is being edited in another tab. You can still read it here.";
export async function reserve(session:Session,file:Item) {
  const {space,node}=target(file);
  const key=["drive-editor",syncOrigin,session.account,space,node].join("/");
  if(!navigator.locks) return ()=>{};
  return new Promise<()=>void>((accept,fail)=>{
    navigator.locks.request(key,{ifAvailable:true},lock=>{
      if(!lock){fail(Error(noLock));return;}
      return new Promise<void>(done=>accept(done));
    }).catch(fail);
  });
}

function copyName(file:Item,conflict:boolean,taken:Set<string>){
  const ext=extension(file)!;
  const stem=Array.from(file.name.replace(/\.[^.]+$/,""));
  const label=conflict?"conflict copy":"copy";
  const encoder=new TextEncoder();
  for(let n=1;;n++){
    const suffix=" ("+label+(n===1?"":" "+n)+")."+ext;
    while(stem.length && encoder.encode(stem.join("")+suffix).length>255) stem.pop();
    const name=safeName(stem.join("")+suffix);
    if(!taken.has(name)) return name;
  }
}

export type Recovery={meta:Draft;blob:Blob};
interface Hooks {
  version:(file:Item,bytes:Blob)=>void;
  copy:(file:Item)=>void;
}

// Only one snapshot or publish may change the draft revision at a time.
// Capture the edit sequence *before* asking the editor for bytes. A later
// keypress needs another capture even when the first save is still running.
export class Editing {
  file=$state.raw<Item>()!;
  draft=$state.raw<Recovery|null>(null);
  error=$state("");
  conflict=$state(false);
  saving=$state(false);
  stopped=$state(false);
  savedAt=$state(0);
  private edits=$state(0);
  private local=$state(0);
  private inputSequence=0;
  enteringCell=$state(false);
  dirty=$derived(this.edits!==this.local || this.enteringCell);
  private queue=Promise.resolve();
  private timer?:ReturnType<typeof setTimeout>;
  private publish?:ReturnType<typeof setTimeout>;
  private closed=false;
  private capturing=false;
  private readonly media:string;
  private base:string;

  constructor(private session:Session,file:Item,private editor:Editor,private release:()=>void,
              private hooks:Hooks,draft:Recovery|null){
    this.file=file;
    this.media=formats[extension(file)!].mime;
    this.draft=draft;
    this.base=draft?.meta.version??file.version!;
    if(this.base!==file.version) this.changedElsewhere();
  }

  private changedElsewhere(){
    this.conflict=true;
    this.error="The original changed while you were editing. Your encrypted draft is safe here. Save it as a separate file in My drive.";
  }
  cellInput(pending:boolean){
    this.inputSequence++;
    this.enteringCell=pending;
    clearTimeout(this.publish);
    if(!pending && this.edits!==this.local) this.schedule();
    if(!pending && !this.conflict && (this.dirty || this.draft)) this.autosave();
  }
  private async commit(){
    if(!this.editor.commit) return;
    const sequence=this.inputSequence;
    await this.editor.commit();
    if(this.inputSequence===sequence) this.enteringCell=false;
  }
  changed(){
    if(this.closed || this.stopped) return;
    this.edits++;
    this.schedule();
    clearTimeout(this.publish);
    if(!this.conflict) this.autosave();
  }
  private autosave(){
    this.publish=setTimeout(()=>{if(!this.enteringCell) void this.save(false);},3500);
  }
  private schedule(){
    if(this.timer || this.capturing) return;
    this.timer=setTimeout(()=>{
      this.timer=undefined;
      void this.run(()=>this.capture());
    },150);
  }
  private run(work:()=>Promise<void>){
    const job=this.queue.then(async()=>{
      if(this.closed) return false;
      try {await work();return true;}
      catch(err){this.error=message(err);return false;}
    });
    this.queue=job.then(()=>{});
    return job;
  }
  private async capture(){
    if(this.local===this.edits || this.enteringCell) return;
    const n=this.edits;
    this.capturing=true;
    try {
      const blob=await this.editor.snapshot();
      if(this.closed) return;
      const meta=await this.session.bridge.call("stageDraft",{
        ...target(this.file), name:this.file.name, media:this.media, version:this.base, previous:this.draft?.meta.revision,
      },blob);
      this.draft={meta,blob};
      this.local=n;
      if(!this.conflict) this.error="";
    } finally {
      this.capturing=false;
      if(!this.closed && this.edits!==n) this.schedule();
    }
  }
  flush(){
    clearTimeout(this.timer);
    this.timer=undefined;
    return this.run(async()=>{
      await this.commit();
      await this.capture();
    });
  }
  save(explicit=true){
    clearTimeout(this.publish);
    return this.run(async()=>{
      this.saving=true;
      try {
        if(explicit) await this.commit();
        await this.capture();
        if(!this.draft || this.closed) return;
        if(this.conflict) throw Error(this.error);
        const {meta,blob}=this.draft;
        const ref=target(this.file);
        let version:string;
        try {
          version=await this.session.bridge.call("saveOffice",{...ref,version:this.base,media:this.media},blob);
        } catch(err){
          const head=await this.session.bridge.call("entry",ref).catch(()=>null);
          if(head && (head.version!==this.base || head.deleted || head.moved)) {
            this.changedElsewhere();
            throw Error(this.error);
          }
          throw err;
        }
        this.base=version;
        this.file={...this.file,version,size:blob.size,modified:Date.now(),media:this.media};
        this.hooks.version(this.file,blob);
        await this.session.bridge.call("discardDraft",{...ref,revision:meta.revision});
        this.draft=null;
        this.error="";
        this.savedAt=Date.now();
      } finally {this.saving=false;}
    });
  }
  async copy(){
    return this.run(async()=>{
      this.saving=true;
      try {
        await this.commit();
        await this.capture();
        const blob=this.draft?.blob??await this.editor.snapshot();
        const {home:space,bridge}=this.session;
        const list=async()=>new Set((await bridge.call("list",{space,parent:ROOT})).map(item=>item.name));
        let taken=await list();
        let node:string;
        for(let attempt=0;;attempt++){
          const name=copyName(this.file,this.conflict,taken);
          try {
            node=await bridge.call("upload",{space,parent:ROOT,name,media:this.media,modified:Date.now()},blob);
            break;
          } catch(error) {
            // A concurrent creator may have taken the name since list().
            if(attempt>=3) throw error;
            taken=await list().catch(()=>taken);
            if(!taken.has(name)) throw error;
          }
        }
        const file={...await bridge.call("entry",{space,node}),space};
        if(this.draft){
          await bridge.call("discardDraft",{...target(this.file),revision:this.draft.meta.revision});
          this.draft=null;
        }
        this.hooks.copy(file);
      } finally {this.saving=false;}
    });
  }
  download(){
    return this.run(async()=>{
      await this.commit();
      const blob=this.dirty || !this.draft ? await this.editor.snapshot() : this.draft.blob;
      saveBlob(blob,this.file.name);
    });
  }
  async pdf(){
    if(!await this.flush()) throw Error(this.error);
    return this.editor.exportPdf?.();
  }
  async finish(keepDraft=false){
    const ok=keepDraft ? await this.flush() : await this.save();
    if(!ok || this.dirty) return false;
    try {await this.editor.close();}
    catch(err){this.error=message(err);return false;}
    this.dispose();
    return true;
  }
  dispose(){
    this.closed=true;
    this.release();
    clearTimeout(this.timer);
    clearTimeout(this.publish);
  }
}
