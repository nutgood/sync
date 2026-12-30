<script lang="ts">
  import { warnBeforeLeaving } from "../release";
  import { onDestroy, tick, untrack } from "svelte";
  import { Download, MonitorDown, X } from "@lucide/svelte";
  import { trackDraft } from "../draft";
  import { message } from "../bridge";
  import { date, saveBlob } from "../common";
  import type { ServerDocuments } from "../filesystem/office";
  import type { Session } from "../session";
  import { ROOT, type Draft, type Folder, type Item, type Space, type SyncStatus } from "../types";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import Modal from "../ui/Modal.svelte";
  import Canvas from "./Canvas.svelte";
  import Create from "./Create.svelte";
  import ImportCopy from "./ImportCopy.svelte";
  import type { WriterSource } from "./new";
  import Settings from "./Settings.svelte";
  import Progress from "./Progress.svelte";
  import Toolbar from "./Toolbar.svelte";
  import { Runtime } from "./runtime.svelte";
  import { supported } from "./formats";
  import { View, type OpenOptions } from "./view.svelte";

  let {session,spaces,status,canEdit,canShare,history,share,change,notify}:{
    session:Session;spaces:Map<string,Space>;status?:SyncStatus|null;canEdit:(file:Item)=>boolean;canShare:(file:Item)=>boolean;
    history:(file:Item)=>void;share:(file:Item)=>void;change:OpenOptions["change"];notify:(msg:string)=>void;
  }=$props();
  const {viewer,bridge}=untrack(()=>session);
  let desk:HTMLDialogElement;
  let screen:HTMLDivElement;
  let host:HTMLDivElement;
  let runtime=$state.raw<Runtime>();
  let view=$state.raw<View>();
  const homeReadable=$derived(spaces.get(session.home)?.confidentiality==="plaintext");
  const readable=$derived(!!view && (view.server!==undefined || spaces.get(view.file.mount??view.file.space)?.confidentiality==="plaintext"));
  let confirmCopy=$state.raw<View>();
  function saveCopy(current:View) {
    if (!current.server && homeReadable && !readable) confirmCopy=current;
    else void current.editor?.copy();
  }
  let settings=$state(false);
  let create=$state.raw<{folder:Folder;name:string;server?:ServerDocuments;source?:WriterSource;done?:()=>void}>();
  let presenting=$state(false);
  let discard=$state(false);
  let importing=$state(false);
  let hideOffer=$state(false);
  let closing=$state(false);
  let generator:View|undefined;
  let tasks=Promise.resolve();
  let alive=true;
  type Target={space:string;node:string};

  const register=trackDraft();
  $effect(()=>{
    const editor=view?.editor;
    if(editor) return register(()=>editor.rescue());
  });

  function engine(){
    if(!runtime || runtime.disposed){
      runtime=new Runtime(host);
      if(view) view.runtime=runtime;
    }
    return runtime;
  }
  function reset(){
    runtime?.dispose();
    runtime=undefined;
    if(view){
      view.runtime=engine();
      void view.runtime.inspect().catch(e=>{if(view) view.warning=message(e);});
    }
  }
  function dismiss(){
    importing=false;
    view?.dispose();
    view=undefined;
    discard=false;
    hideOffer=false;
    settings=false;
    presenting=false;
    desk.close();
  }
  function copied(file:Item){
    change();
    notify("Copy saved to My drive");
    const current=view;
    void tick().then(async()=>{
      if(current?.editor && view===current && !closing) {
        if(!await current.editor.finish(true) || view!==current) return;
        dismiss();
        queue([{space:file.space,node:file.id}]);
      }
    });
  }
  export function open(file:Item,edit=false,server?:ServerDocuments){
    if(!alive || view) return;
    const v=view=new View(session,file,{engine,server,edit:server?server.editable:canEdit(file),
      change:server?.changed??change,copied});
    desk.showModal();
    void v.start(edit).then(async()=>{
      if(edit && view===v && !v.failure) await v.editPreferred();
    });
  }
  export function configure(){
    const current=engine();
    if(view) view.runtime=current;
    settings=true;
  }
  async function retry(v:View){
    const current=engine();
    v.runtime=current;
    current.issue="";
    await current.preload();
    if(view!==v || !current.ready) return;
    if(v.editor) await v.useFullEditor();
    else await v.fullPreview(false).catch(e=>v.warning=message(e));
  }
  export function start(folder:Folder,name="",server?:ServerDocuments){
    create={folder,name,server};
    if(!viewer) void engine().preload();
  }
  export function copyDocument(source:WriterSource,done:()=>void){
    if(viewer || create || view || !alive) return;
    create={folder:{space:session.home,node:ROOT,name:"My drive"},name:source.name.replace(/\.odt$/i,""),source,done};
    void engine().preload();
  }
  function created(file:Item,server=create?.server){
    create?.done?.();
    create=undefined;
    if(server)server.changed();else change();
    void tick().then(()=>open(file,true,server));
  }
  export function queue(list:Target[]){
    // Upload completion never waits for optional previews. Generate one at
    // a time from the exact uploaded version, then release all plaintext.
    for(const ref of list) tasks=tasks.then(async()=>{
      if(!alive) return;
      const entry=await bridge.call("entry",ref);
      if(!alive || !supported(entry) || !entry.version) return;
      const file={...entry,space:ref.space};
      const owner=generator=new View(session,file,{engine,edit:true,change,copied});
      try {await owner.publish();}
      finally {owner.dispose();generator=undefined;}
    }).catch(()=>{ /* Rebuild from the original when it is next opened. */ });
  }
  async function recover(meta:Draft){
    try {
      const file={...await bridge.call("entry",{space:meta.space,node:meta.node}),space:meta.space};
      if(!supported(file)) throw Error("Original unavailable");
      settings=false;
      await tick();
      open(file);
    } catch {notify("The original is unavailable. Use Download draft to keep a copy.");}
  }
  function end(){
    presenting=false;
    if(document.fullscreenElement===screen) void document.exitFullscreen().catch(()=>{});
  }
  function present(){
    presenting=true;
    void screen.requestFullscreen?.().catch(()=>{});
  }
  function versions(){
    const server=view?.server;
    return close(server?file=>server.history(file):history);
  }
  function askDiscard(){
    if(view?.server) view.editor?.hold();
    discard=true;
  }
  function keepEditing(){
    discard=false;
    view?.editor?.resume();
  }
  async function discardChanges(){
    discard=false;
    const editor=view?.editor;
    await close(undefined,true);
    if(view?.editor){view.editor.resume();return;}
    if(editor?.landed) notify("Your last save had already reached the server");
    else if(editor?.unconfirmed) notify("Your last save may already have reached the server");
  }
  async function close(next?:(file:Item)=>void,keep=false){
    if(closing || !view) return;
    if(presenting){end();return;}
    if(!keep && view.server && view.editor?.stopped && (view.editor.draft || view.editor.dirty)){
      askDiscard();return;
    }
    closing=true;
    try {
      if(!await view.leave(keep)) return;
      const file=view.file;
      const update=view.needsPreview();
      if(keep && !view.server) notify("Encrypted draft kept in this browser");
      dismiss();
      if(update) queue([{space:file.mount??file.space,node:file.mount?ROOT:file.id}]);
      next?.(file);
    } finally {closing=false;}
  }
  function installed(){
    settings=false;
    if(view?.editor) void view.useFullEditor();
    else if(view) void view.fullPreview(true).catch(e=>{if(view) view.warning=message(e);});
    else notify("Office is ready");
  }
  function key(e:KeyboardEvent){
    if(!view || settings || discard) return;
    if(view.editor && (e.ctrlKey||e.metaKey) && e.key.toLowerCase()==="s"){
      e.preventDefault();
      void view.editor.save();
    }
    if(presenting && e.key==="Escape"){e.preventDefault();end();}
  }
  onDestroy(()=>{alive=false;generator?.dispose();view?.dispose();runtime?.dispose();});
</script>

<svelte:window onkeydown={key} onbeforeunload={e=>{
  if(view?.editor?.dirty || view?.editor?.saving || (view?.server && view.editor?.draft)) warnBeforeLeaving(e);
}}/>
<svelte:document onvisibilitychange={()=>{if(document.hidden && view?.editor) void view.editor.flush();}}
  onfullscreenchange={()=>{if(!document.fullscreenElement) presenting=false;}}/>
<dialog aria-label={view?.file.name || "Office"} bind:this={desk} oncancel={e=>{e.preventDefault();void close();}}>
  <div class="screen" bind:this={screen}>
    {#if view && !presenting}
      {const v=$derived(view)}
      {const edit=$derived(view.editor)}
      <Toolbar view={v} {readable} saveCopy={()=>saveCopy(v)} {status} {viewer} canEdit={v.server?v.server.writable:canEdit(v.file)} settings={configure} copy={()=>importing=true}
        share={!v.server && canShare(v.file)?()=>close(share):undefined}
        history={viewer?undefined:versions} close={()=>close()} {present}/>
      {#if runtime?.slow}
        <div class="band issue" role="status">
          <span>{v.app} is taking longer than usual. Your document is still open. Stopping {v.app} loses edits made after the last draft.</span>
          <Button onclick={()=>runtime?.stop()}>Stop {v.app}</Button>
        </div>
      {/if}
      {#if v.coverOnly}
        <div class="band issue" role="alert">Only the first page is available. {v.failure}</div>
      {/if}
      {#if edit?.error}
        <div class="band issue" role="alert">
          <span>{edit.error}</span>
          {#if !edit.stopped}
            <Button disabled={edit.saving} onclick={()=>saveCopy(v)}>{v.server?"Save a copy":"Save a copy to My drive"}</Button>
            {#if !v.server && edit.draft && !edit.dirty}<Button disabled={edit.saving} onclick={()=>close(undefined,true)}>Keep draft and close</Button>{/if}
          {/if}
          {#if v.server}
            {#if !edit.stopped || edit.draft}<Button disabled={edit.saving} onclick={()=>edit.download()}>Download changes</Button>{/if}
            {#if !edit.stopped || edit.draft || edit.dirty}<Button disabled={edit.saving} onclick={askDiscard}>Discard edits</Button>{/if}
          {/if}
        </div>
      {:else if v.draft}
        {const draft=$derived(v.draft)}
        <div class="band recovery">
          {#if v.warning}<span role="alert">{v.warning}</span>{/if}
          {#if runtime?.phase}<Progress {runtime}/>{/if}
          <span>Encrypted draft from {date(draft.meta.time,true)}{draft.meta.version!==v.file.version?" · Original changed":""}</span>
          {#if canEdit(v.file)}<Button class="primary" disabled={!!v.working} onclick={()=>v.editPreferred(true)}>Recover draft</Button>{/if}
          {#if v.warning && canEdit(v.file) && runtime?.available && runtime.cached}
            <Button disabled={!!v.working} onclick={()=>v.edit(false,true)}>Quick edit draft</Button>
          {/if}
          <IconButton label="Download draft" onclick={()=>saveBlob(draft.blob,draft.meta.name)}><Download size={17}/></IconButton>
          <Button disabled={!!v.working} onclick={()=>discard=true}>Discard</Button>
        </div>
      {:else if v.warning}
        <div class="band issue" role="alert"><span>{v.warning}</span><IconButton label="Dismiss" onclick={()=>v.warning=""}><X size={17}/></IconButton></div>
      {:else if v.basic?.readonly}
        <div class="band"><span>Protected, signed and macro-enabled files are limited to text preview.</span></div>
      {:else if v.original && !v.failure && runtime}
        <div class="band">
          {#if runtime.phase}
            <Progress {runtime}/>
          {:else if v.converted}
            <span>Converted preview · Your original {v.original.ext.toUpperCase()} file is unchanged.</span>
          {:else if runtime.issue || runtime.requirement}
            <span>{runtime.issue || runtime.requirement}</span>
            {#if !viewer}<button class="link" onclick={configure}>Office settings</button>{/if}
          {:else if !v.reading && runtime.available}
            {#if viewer}
              <span>{runtime.cached?"Office is available on this device.":"Preview with Office in your browser. This downloads the editor from "+(runtime.mode==="local"?"this Drive host":"cdn.zetaoffice.net")+"."}</span>
              <button class="link" disabled={v.preparing} onclick={()=>v.fullPreview(true).catch(e=>v.warning=message(e))}>
                {runtime.cached?"Preview with Office":"Get Office and preview"}
              </button>
            {:else}
              <span>Opening this file requires the full editor on this device.</span>
              <button class="link" onclick={configure}>Get Office</button>
            {/if}
          {:else if !v.reading}
            <span>This browser doesn’t have the Office editor available.</span>
          {:else}
            <span>Preparing a read-only preview…</span>
          {/if}
        </div>
      {:else if v.ext && !viewer && !v.full && !v.failure && runtime?.phase}
        <div class="band loading">
          <Progress {runtime}/>
          {#if runtime.downloaded!==undefined}
            <span class="source">From {runtime.mode==="local"?"this Drive host":"cdn.zetaoffice.net"} · {edit?"You can keep editing.":"Quick edit is available."}</span>
          {/if}
        </div>
      {:else if v.ext && !viewer && !v.full && !v.failure && runtime?.issue && !hideOffer}
        <div class="band issue" role="alert">
          <span>{runtime.issue}</span>
          <Button disabled={!!v.working} onclick={()=>retry(v)}>Retry Office</Button>
          <IconButton label="Dismiss" onclick={()=>hideOffer=true}><X size={16}/></IconButton>
        </div>
      {:else if v.ext && !viewer && !v.full && !v.failure && runtime?.requirement && !hideOffer}
        <div class="band">
          <span>{runtime.requirement} Quick edit is still available.</span>
          <IconButton label="Dismiss" onclick={()=>hideOffer=true}><X size={16}/></IconButton>
        </div>
      {:else if v.ext && !edit && !v.failure && !hideOffer && !viewer && runtime?.available && !runtime.ready && !runtime.cached}
        <div class="band">
          <MonitorDown size={17}/><span>Keep the original layout, edit formulas and export PDFs with the full editor.</span>
          <button class="link" onclick={configure}>Get Office</button>
          <IconButton label="Dismiss" onclick={()=>hideOffer=true}><X size={16}/></IconButton>
        </div>
      {:else if edit && !v.full && !edit.stopped && runtime?.available}
        <div class="band">
          <MonitorDown size={17}/>
          <span>{runtime.ready || runtime.cached ? "Keep editing this file with the full Office tools." : "Quick edit changes text and existing values."}</span>
          {#if runtime.cached || runtime.ready}
            <Button disabled={!!v.working || v.switching || edit.saving} onclick={()=>v.useFullEditor()}>Open in {v.app}</Button>
          {:else}
            <Button onclick={configure}>Get Office</Button>
          {/if}
        </div>
      {:else if v.basicVisible && (v.basic?.limited || edit && !v.full) && !hideOffer}
        <div class="band"><span>{v.basic?.limited?"Showing part of the file.":"Quick edit changes text and existing values."} Layout and graphics may differ from the original.</span>
          <IconButton label="Dismiss" onclick={()=>hideOffer=true}><X size={16}/></IconButton>
        </div>
      {/if}
    {/if}
    <!-- A document can receive focus while opening. Inert would silently
         drop the first keystrokes when the editor reports readiness. -->
    <div class={["engine",{active:!!view?.full,loading:!!view?.working}]} bind:this={host}
      inert={!view?.full || !!view?.editor?.stopped}>
      {#if view?.full && (!view.editor || view.switching)}
        <div class="boot" role="status"><Spinner size={19}/>Opening {view.app}…</div>
      {/if}
    </div>
    {#if view && !view.full}
      <Canvas {view} {presenting} finish={end}/>
    {/if}
  </div>
</dialog>

{#if confirmCopy && view && confirmCopy===view}
  <Modal title="Save a server-readable copy?" onClose={()=>confirmCopy=undefined}>
    <p>Your host can read the new copy of <bdi>{view.file.name}</bdi> in My drive. The original stays encrypted.</p>
    <div class="modal-actions">
      <Button onclick={()=>confirmCopy=undefined}>Cancel</Button>
      <Button class="primary" onclick={()=>{const editor=confirmCopy?.editor;confirmCopy=undefined;void editor?.copy();}}>Save server-readable copy</Button>
    </div>
  </Modal>
{:else if importing && view?.original && view.converted && !viewer}
  <ImportCopy {bridge} readable={homeReadable} server={view.server} space={session.home} name={view.file.name} bytes={view.converted}
    format={view.original.destination} close={()=>{importing=false;void view?.server?.forget();}} open={file=>{const server=view?.server;dismiss();created(file,server);}}/>
{:else if create}
  <Create {bridge} {runtime} readable={spaces.get(create.folder.space)?.confidentiality==="plaintext"} server={create.server} folder={create.folder} source={create.source} initialName={create.name} close={()=>{void create?.server?.forget();create=undefined;}} open={created}/>
{:else if settings && runtime}
  <Settings {runtime} {bridge} close={()=>settings=false} open={view?undefined:recover} {installed} {reset}/>
{:else if discard && view?.server}
  {const edit=$derived(view.editor)}
  <Modal title="Discard your changes?" onClose={keepEditing}>
    {#if edit?.landed}
      <p>Your latest save reached the server before you could discard it. If this library keeps earlier versions, you can go back to one in Version history.
        {#if edit.draft || edit.dirty}Edits made after that save will be lost.{/if}</p>
    {:else}
      <p>Unsaved edits in this tab will be lost. {#if edit?.saving}A save is still under way. Drive will stop it unless the server already has it.
        {:else if edit?.unconfirmed}Drive couldn’t confirm the last save, so the server may already have it.
        {:else}The file on the server will stay as it is.{/if}</p>
    {/if}
    <div class="modal-actions">
      <Button onclick={keepEditing}>Keep editing</Button>
      <Button class="danger" onclick={discardChanges}>Discard changes</Button>
    </div>
  </Modal>
{:else if discard && view}
  <Modal title="Discard this local draft?" onClose={()=>discard=false}>
    <p>This permanently removes the unsaved changes from this browser. The version in Drive stays as it is.</p>
    <div class="modal-actions">
      <Button onclick={()=>discard=false}>Keep draft</Button>
      <Button class="danger" onclick={()=>{discard=false;void view?.discard();}}>Discard draft</Button>
    </div>
  </Modal>
{/if}

<style>
  dialog{position:fixed;inset:0;margin:auto;border:0;max-width:none;max-height:none;width:100vw;height:100dvh;padding:0;overflow:hidden;color:var(--ink);background:#eef1f6}
  dialog::backdrop{background:#171f35ad}
  .screen{position:relative;display:flex;flex-direction:column;width:100%;height:100%;min-width:0}
  .engine{position:absolute;inset:68px 0 0;visibility:hidden;pointer-events:none}
  .engine.active{position:relative;inset:auto;visibility:visible;pointer-events:auto;flex:1;min-height:0}
  .engine.active.loading{pointer-events:none}
  .boot{position:absolute;inset:0;z-index:1;display:flex;align-items:center;justify-content:center;gap:9px;color:var(--muted);background:#f6f8fb;font-size:14px}
  .engine :global(iframe){display:block;border:0;width:100%;height:100%;background:white}
  .band{display:flex;align-items:center;justify-content:center;flex-wrap:wrap;gap:5px 12px;padding:3px 14px;background:#f5f8ff;border-bottom:1px solid #dce6fa;color:#425982;font-size:12.5px}
  .band span{padding:7px 0}
  .band .source{font-size:12px;white-space:nowrap}
  .band.loading{gap:8px 24px}
  @media(max-width:820px){.band .source{display:none}}
  .link{color:var(--blue);font-weight:650;text-decoration:underline;text-underline-offset:3px}
  .band.issue,.recovery{padding:9px 16px;background:#fff8e9;border-color:#f5e2b6;color:#7c500c}
  .band :global(.button){padding:6px 9px;font-size:12px;min-height:31px}
  @media(max-width:660px){
    .band{justify-content:space-between;gap:5px;font-size:12px;line-height:1.37}
    .band span{flex:1;min-width:130px}
    .band>:global(svg){display:none}
    .issue span,.recovery span{flex-basis:100%}
  }
</style>
