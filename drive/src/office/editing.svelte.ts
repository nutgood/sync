import { untrack } from "svelte";
import { message } from "../bridge";
import { saveBlob } from "../common";
import type { FileDraft } from "../draft";
import { DocumentConflict, DocumentUnreachable, type ServerDocuments } from "../filesystem/office";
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
type Checkpoint=Recovery|{meta:Draft;parts:Record<string,string>};
interface Hooks {
  server?:ServerDocuments;
  version:(file:Item,bytes:Blob)=>void;
  copy:(file:Item)=>void;
}

// Only one snapshot or publish may change the draft revision at a time.
// Capture the edit sequence *before* asking the editor for bytes. A later
// keypress needs another capture even when the first save is still running.
export class Editing {
  file=$state.raw<Item>()!;
  draft=$state.raw<Checkpoint|null>(null);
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
  untouched=$derived(this.edits===0 && !this.draft && !this.savedAt);
  private queue=Promise.resolve();
  private timer?:ReturnType<typeof setTimeout>;
  private publish?:ReturnType<typeof setTimeout>;
  private closed=false;
  private discarding=false;
  private capturing=false;
  private delay=300;
  private failures=0;
  private attempts=0;
  private upload?:AbortController;
  // Nothing reaches the server while the user decides whether to discard.
  private held=false;
  landed=$state(false);
  // The server may have a save whose reply was lost.
  unconfirmed=$state(false);
  private unwatch=()=>{};
  private readonly media:string;
  private base:string;

  constructor(private session:Session,file:Item,private editor:Editor,private release:()=>void,
              private hooks:Hooks,draft:Recovery|null){
    this.file=file;
    this.media=formats[extension(file)!].mime;
    this.draft=draft;
    if(!editor.checkpoint) this.delay=this.interval(file.size??0,0);
    this.base=draft?.meta.version??file.version!;
    if(this.base!==file.version) this.changedElsewhere();
    const {server}=hooks;
    if(!server) return;
    window.addEventListener("online",this.reconnected);
    // Signing in again doesn't change the network.
    this.unwatch=$effect.root(()=>{
      $effect(()=>{if(!server.paused) untrack(this.reconnected);});
    });
  }
  private reconnected=()=>{
    if(!this.attempts) return;
    this.attempts=1;
    if(!this.held) void this.save(false);
  };

  private changedElsewhere(){
    this.conflict=true;
    this.error="The original changed while you were editing. Your encrypted draft is safe here. Save it as a separate file in My drive.";
  }
  cellInput(pending:boolean){
    this.inputSequence++;
    this.enteringCell=pending;
    clearTimeout(this.publish);
    if(!pending && this.edits!==this.local) this.schedule();
    if(!this.conflict && (this.edits!==this.local || this.draft)) this.autosave();
  }
  // The engine has gone, along with any edits it never handed over. The
  // last captured draft can still be downloaded, and nothing else can.
  engineClosed(){
    if(this.closed || this.stopped) return;
    this.stopped=true;
    clearTimeout(this.timer);
    this.timer=undefined;
    this.settled();
  }
  // A capture or save that was already under way can still finish after
  // the engine has gone. Say where the changes are now.
  private settled(){
    if(!this.stopped){this.error="";return;}
    this.error="The full editor closed. "+(this.draft
      ? (this.hooks.server?"Download your latest changes before closing.":"Reopen the document to recover your latest encrypted draft.")+
        (this.dirty?" Edits made after it was captured may be missing.":"")
      : this.dirty?"Your latest edits couldn’t be recovered. The file has your last save.":"Your changes are saved.");
  }
  private async commit(){
    if(!this.editor.commit || this.stopped) return;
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
  private interval(size:number,cost:number){
    return Math.min(5000,Math.max(300,Math.ceil(size/1048576)*80,cost*3));
  }
  private autosave(){
    clearTimeout(this.publish);
    if(this.held) return;
    const size=Math.min(20_000,5000+Math.floor((this.file.size??0)/1048576)*300);
    const pause=this.attempts?Math.max(size,Math.min(60_000,2500*2**this.attempts)):size;
    this.publish=setTimeout(()=>void this.save(false),pause);
  }
  private schedule(){
    if(this.timer || this.capturing || this.stopped) return;
    this.timer=setTimeout(()=>{
      // Keep a single timer queued, even when an upload is still pending.
      void this.run(async()=>{
        this.timer=undefined;
        const retrying=this.failures>0;
        await this.capture();
        // The autosave that would have published this draft gave up with
        // the failed capture. Don't wait for another edit to restart it.
        if(retrying && !this.failures && !this.conflict){
          clearTimeout(this.publish);
          this.autosave();
        }
      });
    },this.failures ? Math.max(this.delay,Math.min(60_000,1000*2**Math.min(this.failures,6))) : this.delay);
  }
  private run(work:()=>Promise<void>){
    const job=this.queue.then(async()=>{
      if(this.closed || this.discarding) return false;
      try {await work();return true;}
      // Whatever a stopped engine left pending fails too. Keep the message
      // that says what happened to the changes.
      catch(err){if(!this.stopped && !this.discarding) this.error=message(err);return false;}
    });
    this.queue=job.then(()=>{});
    return job;
  }
  private async capture(){
    // Passive Calc snapshots include all committed values and leave
    // the active input alone. The next cell must not starve earlier ones.
    if(this.local===this.edits || this.stopped) return;
    const n=this.edits;
    this.capturing=true;
    this.failures++;
    try {
      const start=performance.now();
      const patch=this.editor.checkpoint?.();
      const seed=patch && !(this.draft && "parts" in this.draft);
      const blob=patch ? new Blob([JSON.stringify(patch.parts)]) : await this.editor.snapshot();
      if(this.closed) return;
      // Native documents are online files. Keep their checkpoint in
      // memory while editing, never in an encrypted space's draft store.
      const meta:Draft=this.hooks.server ? {...target(this.file),name:this.file.name,media:this.media,
        version:this.base,revision:String(n),time:Date.now()} : await this.session.bridge.call("stageDraft",{
        ...target(this.file), name:this.file.name, media:this.media, version:this.base, previous:this.draft?.meta.revision,
        partial:!!patch,base:seed ? patch.base : undefined,
      },blob);
      this.delay=this.interval(blob.size,performance.now()-start);
      this.draft=patch ? {meta,parts:patch.parts} : {meta,blob};
      this.local=n;
      this.failures=0;
      if(!this.conflict || this.stopped) this.settled();
    } finally {
      this.capturing=false;
      // Also retry a failed capture while its edits exist only in memory.
      if(!this.closed && this.edits!==this.local) this.schedule();
    }
  }
  rescue():FileDraft|null{
    if(this.closed || (!this.dirty && !this.draft)) return null;
    const file={name:this.file.name,media:this.media};
    // Lock immediately on sign-out. Retain no account handle, worker or
    // live editor, only the unsaved package needed for a local download.
    const patch=this.editor.checkpoint?.();
    if(patch) return {...file,blob:patch.base,changes:new Blob([JSON.stringify(patch.parts)]),incomplete:false};
    if(this.draft && "blob" in this.draft) return {...file,blob:this.draft.blob,incomplete:this.dirty};
    return null;
  }
  private savedBytes(draft:Checkpoint){
    return "blob" in draft?draft.blob:this.editor.snapshot(draft.parts);
  }
  // Keep the same edit lock, base version, draft revision and autosave
  // queue across the handoff. Until open succeeds the Quick edit model
  // remains the source of truth, even if the engine rejects the file.
  useFullEditor(open:(bytes:Blob)=>Promise<Editor>){
    return this.run(async()=>{
      if(!this.editor.checkpoint || this.stopped) return;
      await this.capture();
      if(this.closed) return;
      const draft=this.draft;
      const bytes=await (draft ? this.savedBytes(draft) : this.editor.snapshot());
      if(this.closed) return;
      const full=await open(bytes);
      if(this.closed){await full.close();return;}
      // A partial draft references Quick edit's archive. Retain its
      // complete bytes for download, sign-out and the next publish.
      if(draft) this.draft={meta:draft.meta,blob:bytes};
      this.editor=full;
      this.delay=this.interval(bytes.size,0);
      if(!this.conflict) this.error="";
    });
  }
  flush(){
    clearTimeout(this.timer);
    this.timer=undefined;
    return this.run(async()=>{
      await this.commit();
      await this.capture();
    });
  }
  private async publishNative(blob:Blob,copy:boolean){
    const server=this.hooks.server!;
    let file:Item;
    const upload=this.upload=new AbortController();
    try{
      file=await (copy?server.copy(this.file,blob,upload.signal):server.save(this.file,blob,upload.signal));
    }catch(e){
      if(e instanceof DocumentConflict)this.conflict=true;
      if(copy) throw e;
      if(!(e instanceof DocumentUnreachable)){this.attempts=0;throw e;}
      // Unlike an encrypted draft, these changes only exist in this tab.
      if(e.unconfirmed) this.unconfirmed=true;
      this.attempts++;
      this.autosave();
      throw Error(e.message+(e.signedOut?" Drive saves your changes once you’re connected again."
        :" Drive keeps trying while this file is open."));
    }finally{this.upload=undefined;}
    if(copy){
      const release=await reserve(this.session,file);
      this.release();
      this.release=release;
    }
    this.file=file;
    this.base=file.version!;
    this.hooks.version(file,blob);
    this.conflict=this.unconfirmed=false;
    this.attempts=0;
    this.landed=this.held && !copy;
    this.draft=null;
    this.savedAt=Date.now();
    this.settled();
  }
  // Stop publishing while the user is asked about discarding. A save that
  // is already on its way can still land, and the question then says so.
  hold(){
    this.held=true;
    this.landed=false;
    clearTimeout(this.publish);
  }
  resume(){
    this.held=false;
    if(!this.closed && !this.conflict && (this.draft || this.edits!==this.local)) this.autosave();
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
        // Never replace the file with a draft that misses later edits
        // without asking. It stays available to download or recover.
        if(this.stopped && this.local!==this.edits) return;
        const {meta}=this.draft;
        const blob=await this.savedBytes(this.draft);
        if(this.held) return;
        if(this.hooks.server)return await this.publishNative(blob,false);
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
        this.settled();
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
        const blob=await (this.draft?this.savedBytes(this.draft):this.editor.snapshot());
        if(this.hooks.server)return await this.publishNative(blob,true);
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
      if(this.stopped && !this.draft) throw Error(this.error);
      const blob=await (!this.stopped && this.dirty || !this.draft?this.editor.snapshot():this.savedBytes(this.draft));
      saveBlob(blob,this.file.name);
    });
  }
  async pdf(){
    if(!await this.flush()) throw Error(this.error);
    return this.editor.exportPdf?.();
  }
  async finish(keepDraft=false){
    if(keepDraft && this.hooks.server){
      // Native edits have no persistent draft. A confirmed discard must
      // never flush the editor or let an autosave timer publish it.
      this.held=this.discarding=true;
      clearTimeout(this.timer);
      clearTimeout(this.publish);
      this.timer=undefined;
      // Give up an upload that the server hasn't published yet. Otherwise
      // wait for its receipt, so that Drive can say what became of it.
      this.upload?.abort();
      await this.queue;
    }else {
      const ok=keepDraft ? await this.flush() : await this.save();
      if(!ok || this.dirty || this.held) return false;
    }
    try {await this.editor.close();}
    catch(err){this.discarding=false;this.error=message(err);this.resume();return false;}
    this.dispose();
    // Don't keep the window open for this. The upload expires by itself.
    if(keepDraft) void this.hooks.server?.forget();
    return true;
  }
  dispose(){
    this.closed=true;
    window.removeEventListener("online",this.reconnected);
    this.unwatch();
    this.release();
    clearTimeout(this.timer);
    clearTimeout(this.publish);
  }
}
