<script lang="ts">
  import { onDestroy,untrack } from "svelte";
  import { Download, FilePenLine, History, LockKeyholeOpen, Save } from "@lucide/svelte";
  import { date,fileType,readable } from "../common";
  import { parseSheet, separator } from "../csv";
  import { maxPdf } from "../office/formats";
  import { preview } from "../preview.svelte";
  import CsvEditor from "../CsvEditor.svelte";
  import FileContent from "../FileContent.svelte";
  import Button from "../ui/Button.svelte";
  import Modal from "../ui/Modal.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import type { Browser } from "./browser.svelte";
  import type { NativeEntry } from "./types";
  import { display,reason } from "./client";

  let {browser,file,close,versions}:{browser:Browser;file:NativeEntry;close:()=>void;versions:()=>void}=$props();
  const item=$derived(display(file));
  const type=$derived(fileType(item));
  const client=untrack(()=>browser.api);
  const source=$derived(client.preview(file));
  const get=preview(()=>source,()=>item,false);
  const data=$derived(get());
  const life=new AbortController();
  const pdf=$derived({size:file.size,signal:life.signal,
    read:(start:number,end:number,signal:AbortSignal)=>client.read(file,start,end,signal)});
  let editing=$state(false),busy=$state(false),discard=$state(false);
  let text=$state(""),error=$state("");
  const sheet=$derived(type==="sheet" && editing?parseSheet(text,separator(item)):null);
  const dirty=$derived(editing && text!==data.text?.body);
  onDestroy(()=>life.abort());

  function dismiss(){
    if(dirty)discard=true;
    else close();
  }
  async function run(fn:()=>Promise<unknown>){
    error="";
    busy=true;
    try{await fn();}
    catch(e){if((e as Error).name!=="AbortError")error=reason(e);}
    finally{busy=false;}
  }
  function save(){
    const original=data.text;
    if(!original?.newline)return;
    const blob=new Blob([original.bom?"\ufeff":"",text.replaceAll("\n",original.newline)]);
    if(blob.size>1024*1024){error="Text edits are limited to 1 MB.";return;}
    void run(async()=>{await browser.write(file.name,blob,file);close();});
  }
</script>

<svelte:window onbeforeunload={e=>{if(dirty){e.preventDefault();e.returnValue=true;}}}/>
<Modal title={file.name} onClose={dismiss} class="preview" {busy}>
  {#if editing}
    {#if sheet && !sheet.clipped}
      <CsvEditor {sheet} {text} change={value=>text=value} disabled={busy}/>
    {:else}
      <textarea aria-label="File contents" spellcheck="false" data-focus bind:value={text} disabled={busy}></textarea>
    {/if}
  {:else if type==="pdf" && file.size<=maxPdf && file.size>0}
    {#await import("../reader/InlinePdf.svelte")}
      <Spinner/>
    {:then module}
      <module.default source={pdf}/>
    {:catch}
      <p class="notice error">The PDF reader could not load.</p>
    {/await}
  {:else}
    <FileContent file={item} {data} bridge={source}/>
  {/if}
  {#if error}<p class="notice error" role="alert">{error}</p>{/if}
  <div class="preview-footer">
    <p class="inline"><LockKeyholeOpen size={14}/>Unencrypted on server · {readable(file.size)} · {date(file.modified)}</p>
    <div class="button-group">
      {#if editing}
        <Button disabled={busy} onclick={dismiss}>Cancel</Button>
        <Button icon={Save} class="primary" disabled={busy || !dirty} onclick={save}>Save</Button>
      {:else}
        <Button icon={History} disabled={busy} onclick={versions}>Versions</Button>
        {#if browser.writable && data.text?.newline}
          <Button icon={FilePenLine} disabled={busy} onclick={()=>{text=data.text!.body;editing=true;}}>Edit</Button>
        {/if}
        <Button icon={Download} class="primary" disabled={busy || !!browser.transfer} onclick={()=>run(()=>browser.download(file))}>
          {busy?"Downloading…":"Download"}
        </Button>
      {/if}
    </div>
  </div>
</Modal>
{#if discard}
  <Modal title="Discard your changes?" onClose={()=>discard=false}>
    <p>These edits haven’t been saved to the server.</p>
    <div class="modal-actions">
      <Button onclick={()=>discard=false}>Keep editing</Button>
      <Button class="danger" onclick={close}>Discard changes</Button>
    </div>
  </Modal>
{/if}
<style>
  textarea { min-height:min(54dvh,520px); line-height:1.6; font-family:ui-monospace,monospace }
  p.inline {font-size:12px;color:var(--muted)}
  .button-group { flex-wrap:wrap }
</style>
