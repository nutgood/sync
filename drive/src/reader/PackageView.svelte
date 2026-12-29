<script lang="ts">
  import { onMount } from "svelte";
  import { ChevronLeft, ChevronRight } from "@lucide/svelte";
  import { message } from "../bridge";
  import { load } from "../release";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import ArchiveBrowser from "./ArchiveBrowser.svelte";
  import Attachment from "./Attachment.svelte";
  import { picture, type PackageType } from "./packed";
  import { openArchive, type Archive, type ReadRange } from "./zip";

  let {kind,size,read}:{kind:PackageType;size:number;read:ReadRange}=$props();
  let archive=$state.raw<Archive>();
  let failure=$state("");
  let page=$state(0);
  const pages=$derived.by(()=>{
    if(!archive || kind==="zip" || kind==="epub")return [];
    const entries=Array.from(archive.members.values()).filter(e=>!e.folder);
    if(kind==="cbz")return entries.filter(e=>picture(e.path)&&!/(^|\/)(__MACOSX\/|\._)/.test(e.path))
      .sort((a,b)=>a.path.localeCompare(b.path,undefined,{numeric:true}));
    const pdf=entries.find(e=>/^QuickLook\/Preview\.pdf$/i.test(e.path));
    if(pdf)return [pdf];
    const cover=entries.find(e=>/^preview\.(jpeg|jpg|png)$/i.test(e.path));
    const fallback=entries.find(e=>/^(QuickLook\/Thumbnail|preview-(web|micro))\.(jpeg|jpg|png)$/i.test(e.path));
    return cover?[cover]:fallback?[fallback]:[];
  });
  // Parent keys this reader by file and version. Folder refreshes may
  // replace their object snapshots while the reader is still open.
  onMount(()=>{
    const life=new AbortController();
    void openArchive(size,read,life.signal).then(result=>{
      if(!life.signal.aborted)archive=result;
    }).catch(e=>{if(!life.signal.aborted)failure=message(e);});
    return ()=>life.abort();
  });
</script>
<div class="package">
  {#if failure}
    <div class="status" role="alert">{failure}</div>
  {:else if archive}
    {#if kind==="zip"}
      <ArchiveBrowser {archive}/>
    {:else if kind==="epub"}
      {#await load(()=>import("./BookReader.svelte"))}
        <div class="status"><Spinner/></div>
      {:then module}
        <module.default {archive}/>
      {:catch error}
        <div class="status" role="alert">{message(error)}</div>
      {/await}
    {:else if pages[page]}
      <div class="bar">
        {#if kind==="cbz"}
          <IconButton label="Previous image" disabled={page===0} onclick={()=>page--}><ChevronLeft size={18}/></IconButton>
          <select aria-label="Go to image" bind:value={page}>
            {#each pages as entry,i}<option value={i}>{i+1} · {entry.path}</option>{/each}
          </select>
          <span>of {pages.length}</span>
          <IconButton label="Next image" disabled={page+1===pages.length} onclick={()=>page++}><ChevronRight size={18}/></IconButton>
        {:else}
          <span>Embedded preview · Download the original for the full document.</span>
        {/if}
      </div>
      {#key page}<Attachment {archive} entry={pages[page]}/>{/key}
    {:else}
      <div class="status">This file has no readable preview. Download it to open it locally.</div>
    {/if}
  {:else}
    <div class="status"><Spinner/></div>
  {/if}
</div>

<style>
  .package{display:flex;flex-direction:column;width:100%;min-width:0;height:min(66dvh,700px);border:1px solid var(--line);border-radius:12px;background:white;overflow:hidden}
  .status,.bar{display:flex;align-items:center;justify-content:center;color:var(--muted);text-align:center}
  .bar{flex:none;gap:9px;border-bottom:1px solid var(--line);background:#f7f9fc;padding:10px 12px;font-size:13px}
  select{border:1px solid var(--line);border-radius:7px;padding:5px 7px;max-width:55%;background:white;font:inherit;color:var(--ink)}
  .status{flex:1;padding:20px;font-size:14px}
</style>
