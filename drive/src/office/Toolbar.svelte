<script lang="ts">
  import { ArrowDownToLine, Check, Download, Ellipsis, FileDown, FilePenLine, FileSpreadsheet, FileText, History,
    LockKeyhole, LockKeyholeOpen, MonitorDown, Pencil, Play, Presentation, Save, Share2, X } from "@lucide/svelte";
  import type { SyncStatus } from "../types";
  import { target } from "../model";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import type { View } from "./view.svelte";

  let {view,readable,saveCopy,status,viewer,canEdit,settings,share,history,close,present,copy}: {
    view:View;readable:boolean;saveCopy:()=>void;status?:SyncStatus|null;viewer:boolean;canEdit:boolean;settings:()=>void;
    share?:(()=>void);history?:(()=>void);close:()=>void;present:()=>void;copy:()=>void;
  }=$props();
  const editor=$derived(view.editor);
  const kind=$derived(view.kind);
  const runtime=$derived(view.runtime);
  const active=$derived(runtime.available && (runtime.cached||runtime.ready));
  const editFull=$derived(active || (!!view.basic && !view.basic.editable && runtime.available));
  const allowed=$derived(!view.draft && !view.basic?.readonly && !view.failure && !!view.ext && canEdit);
  const canExport=$derived((view.ext||view.original) && (editor?view.full && !editor.stopped:!!view.pdf));
  const busy=$derived(!!view.working || editor?.saving);
  const Icon=$derived(kind==="presentation"?Presentation:kind==="spreadsheet"?FileSpreadsheet:FileText);
  let menu=$state(false);
  let more:HTMLDivElement;
  const statusText=$derived.by(()=>{
    if(view.working) return view.working;
    if(!view.server && status?.updateRequired.includes(target(view.file).space)) return "Update Drive to resume sync";
    if(!view.server && status?.documentErrors?.includes(target(view.file).space)) return "Document sync paused";
    if(!view.server && status?.waitingForMemory?.includes(target(view.file).space)) return "Sync needs more memory";
    if(!editor && view.reading && !view.basic && !view.pdf) return "Opening…";
    if(!editor && view.preparing) return "Preparing full layout…";
    if(!editor) return view.pdf?"Full layout":view.basic?.readonly||view.original?"Read only":"Text preview";
    if(editor.stopped) return "Closed";
    if(editor.saving) return "Saving…";
    if(editor.enteringCell) return "Editing cell · Enter to finish";
    if(view.server && (editor.dirty || editor.draft)) return "Unsaved changes";
    if(view.server && editor.savedAt) return "Saved";
    if(editor.dirty) return "Encrypting draft…";
    if(editor.draft) return "Draft saved on this device";
    if(editor.savedAt && (!status?.online || status.blocked || status.pending)) return "Saved locally";
    if(editor.savedAt) return "Saved";
    return view.full?"Full editor":"Quick edit";
  });
  function action(fn:()=>unknown){ menu=false;fn(); }
  function edit(){
    if(editFull && !active) settings();
    else void view.editPreferred();
  }
</script>

<svelte:window onpointerdown={e=>{if(menu && !more?.contains(e.target as Node)) menu=false;}}
  onkeydown={e=>{if(menu && e.key==="Escape"){e.preventDefault();menu=false;}}}/>
<header>
  <IconButton label="Close file" disabled={!!view.working} onclick={close}><X size={20}/></IconButton>
  <span class={["symbol",kind]}><Icon size={20}/></span>
  <div class="info">
    <h2 title={view.file.name}><bdi>{view.file.name}</bdi></h2>
    <div class="meta">
      {#if busy || view.preparing}<Spinner size={12}/>{:else if statusText==="Saved"}<Check size={13}/>{:else if readable}<LockKeyholeOpen size={12}/>{:else}<LockKeyhole size={12}/>{/if}
      <span aria-live="polite">{statusText}</span>
      {#if view.full}<strong>{view.app}</strong>{:else if allowed && active && !editor && runtime.ready}
        <strong class="ready">{view.app} ready</strong>
      {/if}
      {#if readable}<span class="host-label">{view.server?"Unencrypted on server":"Server-readable"}</span>
      {:else}<span class="privacy-note">End-to-end encrypted</span>{/if}
    </div>
  </div>
  <div class="actions">
    {#if !editor}
      <!-- Preview actions appear as the file loads. Let them grow to the left
           so the file controls stay under the pointer throughout a click. -->
      {#if kind==="presentation" && (view.pdf||view.basic?.pages.length)}
        <Button icon={Play} class="present" disabled={busy} onclick={present}>Present</Button>
      {/if}
      {#if !viewer && view.converted && (!view.server || canEdit)}
        <Button icon={Pencil} class="primary" disabled={busy} onclick={copy}>Edit a copy</Button>
      {:else if allowed && (editFull||!view.basic||view.basic.editable)}
        <Button icon={Pencil} class="primary" title={active?"Edit in "+view.app:undefined}
          disabled={busy || view.reading && !view.pdf && !view.basic} onclick={edit}>Edit</Button>
      {/if}
      <IconButton class="large" label="Download original" onclick={()=>view.download()}><Download size={18}/></IconButton>
      {#if history}<IconButton class="large" label="Version history" onclick={history}><History size={18}/></IconButton>{/if}
      {#if share}<IconButton class="large" label="Share file" onclick={share}><Share2 size={18}/></IconButton>{/if}
    {:else if !editor.stopped}
      <Button icon={Save} class="primary" disabled={busy || editor.conflict} onclick={()=>editor.save()}>Save</Button>
    {/if}
    <div class="more" bind:this={more}>
      <IconButton label="File options" aria-expanded={menu} onclick={()=>menu=!menu}><Ellipsis size={20}/></IconButton>
      {#if menu}
        <div class="popup">
          <button type="button" disabled={editor?.stopped && !editor.draft} onclick={()=>action(()=>view.download())}><Download size={16}/>{editor?"Download changes":"Download original"}</button>
          {#if canExport}
            <button type="button" disabled={busy} onclick={()=>action(()=>view.exportPdf())}><FileDown size={16}/>Export PDF</button>
          {/if}
          {#if !editor}
            {#if history}<button type="button" disabled={busy} onclick={()=>action(history!)}><History size={16}/>Version history</button>{/if}
            {#if share}<button type="button" disabled={busy} onclick={()=>action(share!)}><Share2 size={16}/>Share file</button>{/if}
            {#if allowed && view.basic?.editable}
              <button type="button" disabled={busy} onclick={()=>action(()=>view.edit(false))}><FilePenLine size={16}/>Quick edit</button>
            {/if}
            {#if !viewer && (view.ext || view.original)}
              <button type="button" disabled={busy} onclick={()=>action(settings)}><MonitorDown size={16}/>Office settings</button>
            {/if}
          {:else if !editor.stopped}
            {#if !view.full && runtime.mode!=="off"}
              {#if active}
                <button type="button" disabled={busy || view.switching} onclick={()=>action(()=>view.useFullEditor())}><FilePenLine size={16}/>Open in {view.app}</button>
              {/if}
              <button type="button" disabled={busy} onclick={()=>action(settings)}><MonitorDown size={16}/>Office settings</button>
            {/if}
            <button type="button" disabled={busy} onclick={()=>action(saveCopy)}><ArrowDownToLine size={16}/>{view.server?"Save a copy":"Save a copy to My drive"}</button>
          {/if}
        </div>
      {/if}
    </div>
  </div>
</header>

<style>
  header,.meta,.actions,.symbol,.popup button{display:flex;align-items:center}
  header{gap:12px;position:relative;padding:13px 19px 13px 13px;min-width:0;border-bottom:1px solid var(--line);background:white;z-index:2}
  .symbol{width:38px;height:42px;border-radius:9px;justify-content:center;background:#eaf1ff;color:#2a63d7;flex:none}
  .spreadsheet{background:#e2f4ec;color:#107654}
  .presentation{background:#fff0e7;color:#c45324}
  .pdf{background:#ffedf1;color:#ce324b}
  .info{flex:1;min-width:0}
  h2{margin:0;font:680 15px/1.4 var(--title);white-space:nowrap;text-overflow:ellipsis;overflow:hidden;letter-spacing:-.02em}
  .meta{gap:5px;white-space:nowrap;color:var(--muted);font-size:11.5px;margin-top:3px}
  .meta span{overflow:hidden;text-overflow:ellipsis}
  .meta strong{display:inline-flex;align-items:center;gap:5px;color:var(--ink);font-weight:570}
  .meta strong::before,.privacy-note::before{content:"·";color:var(--muted)}
  .privacy-note::before{margin-right:6px}
  .host-label {color:#8a5004;background:#fff1d5;border-radius:5px;padding:2px 6px;font-weight:550}
  @media(max-width:610px){
    .meta:has(.host-label){flex-wrap:wrap;gap:2px 4px}
    .host-label {font-size:10px}
  }
  .actions{gap:5px}
  .actions :global(.button){margin-left:6px;padding:8px 16px;min-height:36px}
  .more{position:relative}
  .popup{position:absolute;right:0;top:calc(100% + 10px);border:1px solid var(--line);background:white;border-radius:14px;padding:6px;box-shadow:0 12px 36px #1327481f,0 2px 5px #182f4609;min-width:206px}
  .popup button{width:100%;padding:10px 12px;gap:11px;white-space:nowrap;font-size:13px;font-weight:510}
  .popup button:hover{background:var(--hover)}
  .popup :global(svg){color:var(--muted)}
  @media(max-width:760px){
    header{padding:10px 6px;gap:7px}
    .privacy-note,.ready,.actions :global(.large){display:none}
    h2{font-size:14px}
    .actions{gap:2px}
    .actions :global(.button){padding:7px 11px;margin-left:1px;font-size:13px}
    .symbol{width:31px;height:36px}
  }
  @media(max-width:520px){
    .symbol,.actions :global(.button svg){display:none}
    .actions :global(.button){padding:7px 9px}
    h2{font-size:13px}
    .meta{font-size:11px}
  }
</style>
