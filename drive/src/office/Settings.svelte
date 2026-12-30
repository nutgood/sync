<script lang="ts">
  import { onMount } from "svelte";
  import { ArrowDownToLine, Check, Download, Trash2 } from "@lucide/svelte";
  import { type Bridge, message } from "../bridge";
  import { date, saveBlob } from "../common";
  import type { Draft } from "../types";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Modal from "../ui/Modal.svelte";
  import Progress from "./Progress.svelte";
  import { readDraft } from "./recovery";
  import { packageParts } from "./assets";
  import type { Runtime } from "./runtime.svelte";
  import zetajs from "../../node_modules/zetajs/LICENSE?raw";
  import pdfjs from "pdfjs-dist/LICENSE?raw";

  let {runtime,bridge,close,installed,reset,open}:{runtime:Runtime;bridge:Bridge;close:()=>void;
    installed:()=>void;reset:()=>void;open?:(draft:Draft)=>void}=$props();
  let error=$state("");
  let busy=$state(false);
  let drafts=$state.raw<Draft[]>([]);
  let removing=$state("");
  async function run(work:()=>Promise<void>){
    if(busy) return;
    busy=true;
    error="";
    try {await work();} catch(e){if(!(e instanceof DOMException && e.name==="AbortError")) error=message(e);}
    finally {busy=false;}
  }
  onMount(()=>{
    void run(async()=>{
      if(open) drafts=await bridge.call("drafts");
      await runtime.inspect();
    });
  });
  const install=()=>run(async()=>{
    await runtime.prepare("install");
    if(runtime.cached) installed();
  });
  const remove=()=>run(async()=>{
    await runtime.removeDownload();
    reset();
    close();
  });
  function discard(draft:Draft){
    if(removing!==draft.revision){removing=draft.revision;return;}
    void run(async()=>{
      await bridge.call("discardDraft",{space:draft.space,node:draft.node,revision:draft.revision});
      drafts=drafts.filter(d=>d!==draft);
      removing="";
    });
  }
</script>

<Modal title="Office on this browser" onClose={close} {busy}>
  <section>
    <p>Quick edit is built in. Change text and cell values in Word, Excel, PowerPoint and OpenDocument files without an extra download.</p>
    <div class="engine">
      <h3>Full Office editor</h3>
      {#if runtime.mode==="off"}
        <p>The host has disabled the full editor.</p>
      {:else if runtime.available===false}
        <p>{runtime.requirement || "This browser couldn’t start Office."} You can still use Quick edit.</p>
      {:else if runtime.phase}
        <Progress {runtime}/>
      {:else if runtime.cached}
        <p class="ready"><Check size={16}/> Installed in this browser</p>
        <p>Open a file while online to keep editing in this tab without a connection. Your browser can clear downloaded components when it runs out of space.</p>
        <Button disabled={busy} onclick={remove}>Remove download</Button>
      {:else if runtime.available}
        <p>Use LibreOffice for formatting, formulas, slide editing, full page layouts and PDF export. Files stay on your device while you edit.</p>
        {#if runtime.mode==="ask" || runtime.mode==="auto"}
          <p>Installing connects to <b>cdn.zetaoffice.net</b> for the editor only. The download receives no names or file contents.</p>
        {:else}
          <p>The editor downloads from this Drive host.</p>
        {/if}
        <p>Allow 251 MiB of browser storage. The installation is shared by accounts on this browser.</p>
        {#if runtime.ready && !runtime.cached}
          <p class="ready">This tab is ready. Your browser couldn’t keep a copy for next time.</p>
          <Button onclick={installed}>Use in this tab</Button>
        {:else}
          <Button class="primary" icon={ArrowDownToLine} disabled={busy} onclick={install}>Install Office</Button>
        {/if}
      {/if}
      {#if !runtime.phase && !runtime.cached && runtime.stored>0}
        <div class="partial">
          <p>This browser has {runtime.stored} of {packageParts} Office files. Drive checks them before downloading what’s missing.</p>
          <p>Removing these files also turns off automatic downloads.</p>
          <Button disabled={busy} onclick={remove}>Remove partial download</Button>
        </div>
      {/if}
      {#if busy && runtime.available===undefined}<Progress {runtime}/>{/if}
      {#if runtime.available && (runtime.mode==="auto" || runtime.mode==="local")}
        {#if runtime.metered}
          <p>Data Saver is on. Choose Install Office to download the editor.</p>
        {:else}
          <label class="auto">
            <input type="checkbox" checked={!runtime.manual} disabled={busy || !!runtime.phase}
              onchange={event=>runtime.setManual(!event.currentTarget.checked)}/>
            Download automatically when I open or create an Office file
          </label>
        {/if}
      {/if}
    </div>
    {#if drafts.length}
      <h3>Encrypted drafts</h3>
      <p>Only available in this browser. Open a file to recover its draft.</p>
      {#each drafts as draft (draft.revision)}
        <div class="row">
          <button class="name" disabled={busy} onclick={()=>open?.(draft)}><bdi>{draft.name}</bdi><small>{date(draft.time,true)}</small></button>
          <IconButton label="Download draft" disabled={busy} onclick={()=>run(async()=>{
            const latest=await readDraft(bridge,draft);
            if(!latest) throw Error("That draft is no longer available.");
            saveBlob(latest.blob,latest.meta.name);
          })}><Download size={17}/></IconButton>
          {#if removing===draft.revision}
            <Button disabled={busy} class="danger" onclick={()=>discard(draft)}>Discard</Button>
          {:else}
            <IconButton label="Discard draft" disabled={busy} onclick={()=>discard(draft)}><Trash2 size={17}/></IconButton>
          {/if}
        </div>
      {/each}
    {/if}
    <details>
      <summary>Components and licenses</summary>
      <p>The optional editor uses <a href="https://zetaoffice.net/" target="_blank" rel="noreferrer">ZetaOffice</a>.
        <a href="https://github.com/allotropia/zetajs#readme" target="_blank" rel="noreferrer">Source and build information</a></p>
      <pre>ZetaJS{"\n"}{zetajs}{"\n\n"}PDF.js{"\n"}{pdfjs}</pre>
    </details>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  </section>
  <div class="modal-actions"><Button disabled={busy} onclick={close}>Done</Button></div>
</Modal>

<style>
  section{color:var(--muted);font-size:13px}
  p{margin:0 0 12px}
  .engine{background:#f4f7fb;border-radius:14px;padding:19px 20px;margin-bottom:18px}
  h3{margin:0 0 7px;font-size:15px;color:var(--ink)}
  .auto,.row,.ready{display:flex;align-items:center;gap:8px}
  .auto{margin:14px 0 0;line-height:1.4;cursor:pointer}
  .auto input{flex:none;width:16px;height:16px;accent-color:var(--blue)}
  .ready{color:var(--green);font-weight:600}
  .partial{margin-top:16px;padding-top:14px;border-top:1px solid var(--line)}
  .row{padding:9px 0;border-bottom:1px solid var(--line)}
  .name{min-width:0;flex:1;font-weight:570;color:var(--ink)}
  .name bdi{display:block;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}
  small{display:block;color:var(--muted);font-weight:450}
  details{margin:14px 0}
  summary{cursor:pointer}
  pre{white-space:pre-wrap;font-size:11px;max-height:190px;overflow:auto}
  a{color:var(--blue)}
  .error{color:var(--red)}
</style>
