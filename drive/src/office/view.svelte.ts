import { tick } from "svelte";
import { message } from "../bridge";
import { download } from "../content";
import { saveBlob } from "../common";
import { target } from "../model";
import { load } from "../release";
import type { Session } from "../session";
import type { ServerDocuments } from "../filesystem/office";
import type { Item } from "../types";
import type { Basic } from "./basic";
import { type Cover, readCover, cache, key, saveCover, coverOfPdf } from "./covers";
import { Editing, reserve, type Recovery } from "./editing.svelte";
import { extension, formats, importFormat } from "./formats";
import { convert, inspectSource } from "./imports";
import { handlerFor, office, pdf } from "./handlers";
import type { Pages } from "./pdf";
import { readDraft } from "./recovery";
import type { Runtime } from "./runtime.svelte";

export type OpenOptions={server?:ServerDocuments;edit:boolean;engine:()=>Runtime;change:(save?:{before:Item;file:Item})=>void;copied:(file:Item)=>void};

export class View {
  file=$state.raw<Item>()!;
  basic=$state.raw<Basic>();
  pdf=$state.raw<Pages>();
  previewBytes=$state.raw<Blob>();
  page=$state(1);
  cover=$state.raw<Cover>();
  reading=$state(true);
  preparing=$state(false);
  working=$state("");
  warning=$state("");
  failure=$state("");
  draft=$state.raw<Recovery|null>(null);
  editor=$state.raw<Editing>();
  full=$state(false);
  private source?:Promise<Blob>;
  private sourceView?:Promise<Basic>;
  private rendered?:Promise<void>;
  private signal:AbortSignal;
  private life=new AbortController();
  private publishOnClose=false;
  private handler;
  private ready?:Promise<void>;
  private generation=0;
  private pushed=false;
  ext=$derived(extension(this.file));
  original=$derived(importFormat(this.file));
  private inspected=false;
  converted=$state.raw<Blob>();
  kind=$derived(this.ext ? formats[this.ext].kind : this.original ? formats[this.original.destination].kind : "pdf");
  basicVisible=$derived(!!this.basic?.pages.length && (!this.pdf || !!this.editor && !this.full));
  coverOnly=$derived(!!this.failure && !!this.cover && !this.basicVisible && !this.pdf);
  count=$derived.by(()=>{
    if(this.basicVisible) return this.basic?.pages.length??1;
    return this.pdf?.count??this.cover?.pages??1;
  });
  current=$derived(this.basicVisible?this.basic?.pages[this.page-1]:undefined);

  runtime=$state.raw<Runtime>()!;
  app=$derived(this.kind==="spreadsheet"?"Calc":this.kind==="presentation"?"Impress":"Writer");
  get server(){return this.options.server;}
  constructor(private session:Session,file:Item,private options:OpenOptions) {
    this.runtime=options.engine();
    this.file=file;
    this.handler=handlerFor(file);
    this.signal=this.life.signal;
    if(!this.server)this.cover=cache(session.bridge).get(key(file));
  }
  // An engine that outlasts its time limit is removed for good, and a
  // preview in the background can do that. Start again with a new one.
  private renew(){
    if(this.runtime.disposed && !this.signal.aborted) this.runtime=this.options.engine();
    return this.runtime;
  }
  // Offer the full editor again, but don't start it unasked.
  private recover(){
    if(this.runtime.disposed && !this.signal.aborted) void this.renew().inspect().catch(()=>{});
  }
  private async preload(){
    await this.runtime.preload();
    this.recover();
  }
  // Work can also be waiting behind that preview when the engine goes. It
  // never started, so it can move to the new engine.
  private async withEngine<T>(work:(runtime:Runtime)=>Promise<T>){
    const runtime=this.renew();
    try {return await work(runtime);}
    catch(err){
      if(!runtime.disposed || this.signal.aborted || !(err instanceof DOMException && err.name==="AbortError")) throw err;
      return work(this.renew());
    }
  }
  private bytes(){
    const file=this.file;
    return this.source??=(this.server ? this.server.read(file,this.signal)
      : this.session.bridge.preview({...target(file),version:this.session.viewer?undefined:file.version??undefined},false,this.signal))
      .catch(err=>{this.source=undefined;throw err;});
  }
  private parse(){
    if(this.basic) return Promise.resolve(this.basic);
    return this.sourceView??=this.bytes().then(async blob=>{
      const basic=await office.preview(this.file,blob);
      if(this.signal.aborted) basic.dispose();
      this.signal.throwIfAborted();
      return this.basic=basic;
    }).catch(err=>{this.sourceView=undefined;throw err;});
  }

  start(openEditor=false){
    this.ready??=this.load(openEditor).catch(err=>{if(!this.signal.aborted) this.failure=message(err);})
      .finally(()=>this.reading=false);
    return this.ready;
  }
  private async load(openEditor:boolean){
    const {bridge,viewer}=this.session;
    const file=this.file;
    if(this.original){
      const format=this.original;
      const source=await this.bytes();
      const {basic,converted}=await inspectSource(format,source);
      if(this.signal.aborted){basic?.dispose();return;}
      this.basic=basic;
      if(converted) await this.convertOriginal(converted);
      if(this.basic?.readonly) return;
      this.inspected=true;
      if(viewer) {
        // Leave launching the suite on a public link to the viewer.
        await this.runtime.inspect().catch(()=>{});
        return;
      }
      await this.preload();
      this.signal.throwIfAborted();
      await this.fullPreview(false).catch(e=>{this.warning=message(e);});
      return;
    }
    if(this.handler===pdf){
      await this.showPdf(undefined,false);
      return;
    }
    if(openEditor && !viewer && this.options.edit){
      // A new file or imported copy goes straight into editing. Opening
      // the same document invisibly for PDF export first can stall Writer
      // as the frame becomes interactive. Publish its preview on close.
      this.publishOnClose=true;
      void this.preload();
      await this.parse();
      return;
    }
    if(!viewer)void this.warm();
    if(!viewer && !this.server) {
      void readDraft(bridge,target(file)).then(d=>{this.draft=d;}).catch(err=>{this.warning=message(err);});
      if(file.version){
        this.cover=await readCover(bridge,file,this.signal,true).catch(()=>this.cover);
        this.signal.throwIfAborted();
        if(this.cover?.exact) {
          const data=await bridge.readPreview({...target(file),version:file.version,part:"pdf"},this.signal).catch(()=>null);
          this.signal.throwIfAborted();
          if(data) {
            try {await this.showPdf(data,false);return;}
            catch { /* A missing or broken derivative never hides the original. */ }
          }
        }
      }
    }
    const basic=await this.parse();
    this.signal.throwIfAborted();
    if(!this.server && !this.cover && basic.pages.length) await this.thumbnail(basic,false);
    if(!viewer && !basic.readonly) void this.fullPreview(false).catch(()=>{});
  }
  private async warm(){
    await this.preload();
    if(this.runtime.ready && this.basic && !this.basic.readonly && !this.signal.aborted && !this.working) {
      await this.fullPreview(false).catch(()=>{});
    }
  }
  private async thumbnail(view:Basic,publish:boolean){
    try {
      const cover=await office.thumbnail(view);
      this.signal.throwIfAborted();
      this.cover=cover;
      await saveCover(this.session.bridge,this.file,cover,publish);
    } catch { /* An optional thumbnail must not interrupt editing. */ }
  }
  private async originalPdf(hold:boolean){
    const {version,size}=this.file;
    if(!version || !size || size<=2*1024*1024) return pdf.preview(this.file,await this.bytes());
    const {openPdf}=await load(()=>import("./pdf"));
    this.signal.throwIfAborted();
    const file={...target(this.file),version};
    return openPdf({size,hold,signal:this.signal,read:(start,end,signal)=>
      this.server?this.server.read(this.file,signal,start,end):
        this.session.bridge.preview({...file,range:[start,end]},false,signal)});
  }
  private async showPdf(bytes:Blob|undefined,publish:boolean){
    const doc=bytes?await pdf.preview(this.file,bytes):await this.originalPdf(true);
    if(this.signal.aborted || this.full || this.editor){doc.dispose();return;}
    this.pdf?.dispose();
    this.previewBytes=bytes;
    this.pdf=doc;
    this.page=Math.min(this.page,doc.count);
    if(!this.server && (!this.cover?.exact || publish)) {
      const file=this.file;
      const {bridge}=this.session;
      try {
        const cover=await coverOfPdf(doc,this.basic);
        if(this.signal.aborted || this.file!==file) return;
        this.cover=cover;
        let shared=false;
        if(publish && file.version && bytes && bytes.size<=32*1024*1024){
          shared=await bridge.call("publishPreview",{...target(file),version:file.version,part:"pdf"},bytes);
        }
        await saveCover(bridge,file,cover,shared);
        this.pushed=shared;
      } catch { /* The PDF is still usable in this tab. */ }
    }
  }
  private async convertOriginal(flat?:Blob){
    const format=this.original;
    if(!format || this.basic?.readonly || this.converted) return;
    const result=await convert(format,await this.bytes(),this.runtime,this.signal,flat);
    this.basic?.dispose();
    this.basic=result.basic;
    this.converted=result.blob;
  }
  async fullPreview(explicit:boolean) {
    if(this.original && !this.inspected) return;
    if(this.pdf || this.session.viewer && !this.original || this.editor || this.full || this.basic?.readonly) return;
    if(this.rendered) return this.rendered;
    const generation=this.generation;
    this.rendered=(async()=>{
      await this.runtime.inspect();
      if(!explicit && (!this.runtime.available || (!this.runtime.cached && !this.runtime.ready))) return;
      this.preparing=true;
      await this.runtime.prepare(explicit?"install":"cache");
      this.signal.throwIfAborted();
      if(this.original){
        await this.convertOriginal();
        if(!this.converted) return;
        const result=await this.runtime.render(this.converted,this.original.destination);
        if(!this.signal.aborted) await this.showPdf(result,false);
        return;
      }
      const basic=await this.parse();
      if(this.editor || this.full || this.signal.aborted || basic.readonly || generation!==this.generation) return;
      const result=await office.export!(this.file,await this.bytes(),basic,this.runtime);
      if(!this.signal.aborted && generation===this.generation) await this.showPdf(result,this.options.edit);
    })().finally(()=>{this.rendered=undefined;this.preparing=false;this.recover();});
    return this.rendered;
  }
  async publish(){
    const {bridge}=this.session;
    if(this.original || this.server) return;
    if(!this.file.version || this.session.viewer || !this.options.edit || this.pushed) return;
    if(this.handler===pdf){
      const pages=await this.originalPdf(false);
      try {
        const cover=await pdf.thumbnail(pages);
        this.signal.throwIfAborted();
        await saveCover(bridge,this.file,cover,true);
        this.options.change();
      } finally {pages.dispose();}
      return;
    }
    const basic=await this.parse();
    if(basic.pages.length) await this.thumbnail(basic,true);
    this.signal.throwIfAborted();
    await this.runtime.inspect();
    if(!basic.readonly && (this.runtime.cached || this.runtime.ready)) {
      await this.fullPreview(false);
    }
    if(!this.signal.aborted) this.options.change();
  }
  async editPreferred(recover=false){
    const runtime=this.renew();
    // A small document can finish parsing before the cache and capability
    // checks. Wait for those checks only, never for a new download.
    await runtime.inspect().catch(()=>{});
    if(this.signal.aborted || this.working) return;
    const full=!!runtime.available && (runtime.ready || runtime.cached);
    await this.edit(full,recover);
    if(full || recover || !runtime.automatic || !runtime.available) return;
    await this.preload();
    // An untouched new document can go directly to the suite. Never
    // replace a field under the user's cursor or switch a deliberate
    // Quick edit session when a download finishes in another tab.
    if(this.signal.aborted || !this.runtime.ready || !this.editor?.untouched || document.hidden ||
      document.activeElement?.matches("input, textarea, [contenteditable]") ||
      document.querySelectorAll("dialog[open]").length!==1) return;
    await this.useFullEditor();
  }
  // Where the full editor should open. PDF pages of a spreadsheet don't
  // correspond to sheets, so Calc then keeps the sheet the file was saved on.
  private position(basic:Basic){
    if(this.kind==="document") return this.page;
    if(!this.basicVisible && (this.kind==="spreadsheet" || this.pdf?.count!==basic.pages.length)) return 0;
    return (basic.pages[this.page-1]?.index??-1)+1;
  }
  async edit(full:boolean,recover=false){
    if(this.working || this.editor || !this.options.edit || !this.ext) return;
    this.working="Opening editor…";
    this.warning="";
    let release:(()=>void)|undefined;
    let recovery:Basic|undefined;
    try {
      release=await reserve(this.session,this.file);
      await this.start();
      this.signal.throwIfAborted();
      const latest=this.server?null:await readDraft(this.session.bridge,target(this.file));
      this.draft=latest;
      if(latest && !recover) throw Error("Recover or discard your draft before starting a new edit.");
      if(!latest && recover) throw Error("This draft has already been saved or discarded.");
      this.generation++;
      const bytes=latest?.blob??await this.bytes();
      // Keep the original model until the new editor is actually usable.
      // Discard after a failed recovery must never expose the draft as source.
      if(latest) recovery=await office.preview(this.file,bytes);
      const basic=recovery??await this.parse();
      if(basic.readonly) throw Error("This file is read-only.");
      this.signal.throwIfAborted();
      if(full) await this.withEngine(engine=>engine.prepare(engine.automatic?"auto":"cache"));
      const page=this.position(basic);
      const sheet=!full && this.kind==="spreadsheet" && !this.basicVisible ? 1 : this.page;
      this.full=full;
      this.page=Math.min(sheet,full?this.count:basic.pages.length||1);
      await tick();
      const open=(runtime:Runtime)=>office.open!(this.file,bytes,basic,{runtime,page,full});
      const api=await (full?this.withEngine(open):open(this.runtime));
      if(this.signal.aborted){await api.close();return;}
      const editor=new Editing(this.session,this.file,api,release,{
        version:(file,blob)=>{
          this.publishOnClose=true;
          this.source=Promise.resolve(blob);
          const before=this.file;
          this.file=file;
          this.options.change({before,file});
        },
        copy:this.options.copied,server:this.server,
      },latest);
      if(recovery){
        this.basic?.dispose();
        this.basic=recovery;
        this.sourceView=undefined;
        recovery=undefined;
      }
      this.editor=editor;
      this.draft=null;
      release=undefined;
      if(full) this.listen(editor);
    } catch(err){
      this.full=false;
      this.warning=message(err);
      this.recover();
    } finally {recovery?.dispose();release?.();this.working="";}
  }
  private listen(editor:Editing){
    this.runtime.onNotice=notice=>{
      if(notice==="input"||notice==="accepted") editor.cellInput(notice==="input");
      if(notice==="modified") editor.changed();
      if(notice==="save") void editor.save();
      if(notice==="closed") editor.engineClosed();
    };
  }
  switching=$state(false);
  async useFullEditor(){
    const editor=this.editor;
    const basic=this.basic;
    if(!editor || !basic || this.full || this.working || this.switching || editor.stopped) return;
    this.switching=true;
    this.warning="";
    let started=false;
    try {
      // Leave text fields usable throughout the download and startup.
      await this.withEngine(engine=>engine.prepare(engine.automatic?"auto":"cache"));
      if(this.signal.aborted || this.full || this.working || this.editor!==editor) return;
      started=true;
      const page=this.position(basic);
      this.working="Opening "+this.app+"…";
      this.full=true;
      await tick();
      const opened=await editor.useFullEditor(bytes=>this.withEngine(runtime=>
        office.open!(this.file,bytes,basic,{runtime,page,full:true})));
      if(this.signal.aborted) return;
      if(!opened){this.full=false;return;}
      this.listen(editor);
      basic.dispose();
      this.basic=undefined;
      this.sourceView=undefined;
    } catch(err){
      this.full=false;
      this.warning=message(err);
      this.recover();
    } finally {
      this.switching=false;
      if(started) this.working="";
    }
  }
  async discard(){
    if(!this.draft || this.server) return;
    try {
      await this.session.bridge.call("discardDraft",{...target(this.file),revision:this.draft.meta.revision});
      this.draft=null;
      this.warning="";
    } catch(err){this.warning=message(err);}
  }
  async exportPdf(){
    if(this.working) return;
    this.working="Preparing PDF…";
    try {
      const bytes=this.editor ? await this.editor.pdf() : this.previewBytes;
      if(!bytes) throw Error("Use the full Office editor to export this file as a PDF.");
      saveBlob(bytes,this.file.name.replace(/\.[^.]+$/,"")+".pdf");
    } catch(err){this.warning=message(err);}
    finally {this.working="";}
  }
  async download(){
    if(this.editor) return this.editor.download();
    try {
      if(this.server && !this.source) await this.server.download(this.file);
      else if(this.handler===pdf && !this.source) await download(this.session.bridge,this.file);
      else saveBlob(await this.bytes(),this.file.name);
    } catch(err){if((err as Error).name!=="AbortError") this.warning=message(err);}
  }
  async leave(keep=false){
    if(this.working) return false;
    this.working="Closing…";
    try {
      // After the engine has stopped there is nothing left to save, but
      // discarding still has to deal with a save that is under way.
      if(this.editor && (!this.editor.stopped || keep && this.server) && !await this.editor.finish(keep)) return false;
      return true;
    } finally {this.working="";}
  }
  needsPreview(){return !this.server && this.publishOnClose;}
  dispose(){
    this.life.abort();
    this.editor?.dispose();
    this.basic?.dispose();
    this.pdf?.dispose();
  }
}
