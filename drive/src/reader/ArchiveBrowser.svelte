<script lang="ts">
  import { onDestroy } from "svelte";
  import { ArrowLeft, Download, FileArchive, LockKeyhole, Search, X } from "@lucide/svelte";
  import { message } from "../bridge";
  import { readable, saveBlob } from "../common";
  import FileIcon from "../ui/FileIcon.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import Attachment from "./Attachment.svelte";
  import { picture } from "./packed";
  import { unavailable, type Archive, type Member } from "./zip";

  let {archive}:{archive:Archive}=$props();
  type Row={path:string;entry?:Member};
  const order=new Intl.Collator(undefined,{numeric:true,sensitivity:"base"});
  const all=$derived(Array.from(archive.members.values()));
  const count=$derived(all.filter(e=>!e.folder).length);
  let current=$state.raw<Member>();
  let directory=$state("");
  let query=$state("");
  let limit=$state(160);
  let busy=$state("");
  let error=$state("");
  const life=new AbortController();
  onDestroy(()=>life.abort());
  const filter=$derived(query.trim().toLowerCase());
  const rows=$derived.by(()=>{
    const list:Row[]=[], seen=new Set<string>();
    for(const entry of all){
      const path=entry.path;
      if(filter){
        if(!entry.folder && path.toLowerCase().includes(filter))list.push({path,entry});
      }else if(path.startsWith(directory) && path!==directory){
        const end=path.indexOf("/",directory.length);
        if(end===-1)list.push({path,entry});
        else {
          const folder=path.slice(0,end+1);
          if(!seen.has(folder))list.push({path:folder});
          seen.add(folder);
        }
      }
    }
    return list.sort((a,b)=>Number(!!a.entry)-Number(!!b.entry)||order.compare(a.path,b.path));
  });
  function back(){
    error="";
    if(current)current=undefined;
    else if(filter)query="";
    else directory=directory.slice(0,directory.lastIndexOf("/",directory.length-2)+1);
    limit=160;
  }
  async function save(entry:Member){
    if(busy)return;
    error="";
    busy=entry.path;
    try {
      const bytes=await archive.extract(entry.path,life.signal);
      life.signal.throwIfAborted();
      saveBlob(bytes,entry.path.split("/").at(-1)!);
    } catch(e){if(!life.signal.aborted)error=message(e);}
    finally {busy="";}
  }
</script>

{#snippet download(entry:Member)}
  {const reason=$derived(unavailable(entry))}
  {#if reason}
    <span class="limited" title={reason} aria-label={reason} role="img">
      {#if entry.flags&0x2041}<LockKeyhole size={17}/>{:else}<FileArchive size={17}/>{/if}
    </span>
  {:else if busy===entry.path}
    <Spinner size={16}/>
  {:else}
    <IconButton label={"Download "+entry.path} disabled={!!busy} onclick={()=>save(entry)}><Download size={16}/></IconButton>
  {/if}
{/snippet}
<div class="bar">
  {#if current || directory || filter}
    <IconButton label={current?"Back to archive":filter?"Clear search":"Parent folder"} onclick={back}><ArrowLeft size={17}/></IconButton>
  {:else}
    <FileArchive size={18}/>
  {/if}
  {#if current}
    <strong title={current.path}>{current.path}</strong>
    <small>{readable(current.size)}</small>
    {@render download(current)}
  {:else}
    <strong title={directory}>{filter?"Search results":directory||"Archive"}</strong>
    <div class="search">
      <Search size={15}/>
      <input type="text" aria-label="Search archive" maxlength="128" placeholder="Search archive" bind:value={query} oninput={()=>limit=160}/>
      {#if query}<IconButton label="Reset search" onclick={()=>query=""}><X size={13}/></IconButton>{/if}
    </div>
  {/if}
</div>
{#if error}<p class="notice error" role="alert">{error}</p>{/if}
{#if current}
  {#key current.path}<Attachment {archive} entry={current}/>{/key}
{:else}
  <div class="list" role="list" aria-label="Archive contents">
    {#each rows.slice(0,limit) as {path,entry} (path)}
      {const name=$derived(filter?path:path.slice(directory.length).replace(/\/$/,""))}
      <div class="row" role="listitem">
        <button class="open" type="button" aria-label={"Open "+name} title={path} onclick={()=>{
          if(entry)current=entry;
          else{directory=path;limit=160;}
          error="";
        }}>
          <FileIcon entry={{name,kind:entry?"file":"folder",media:picture(path)??null}} size={28}/>
          <span>{name}</span>
        </button>
        {#if entry}
          <small>{readable(entry.size)}</small>
          {@render download(entry)}
        {/if}
      </div>
    {:else}
      <p>{filter?"No matching files.":directory?"This folder is empty.":"This archive is empty."}</p>
    {/each}
    {#if rows.length>limit}
      <button class="more" type="button" onclick={()=>limit+=160}>Show more</button>
    {/if}
  </div>
  <div class="totals">{filter?rows.length+" matches · ":""}{count} {count===1?"file":"files"} in archive</div>
{/if}

<style>
  .bar,.search,.row,.open,.limited{display:flex;align-items:center}
  .bar,.totals{background:#f7f9fd;border-color:var(--line);color:var(--muted);padding:10px 18px}
  .bar{gap:10px;border-bottom:1px solid var(--line);font-size:14px;min-height:56px}
  strong,.open span{overflow:hidden;white-space:nowrap;text-overflow:ellipsis;color:var(--ink);flex:1}
  .open span{direction:ltr}
  .search{border:1px solid var(--line);border-radius:8px;gap:7px;background:white;height:32px;width:min(50%,240px);padding:0 8px}
  .search input{border:none;background:transparent;font-size:13px;padding:0;min-width:0;flex:1;width:90px}
  .list{flex:1;min-height:0;overflow:auto}
  .row{padding:0 15px;gap:10px;font-size:14px;border-bottom:1px solid var(--line)}
  .row:hover,.row:focus-within{background:var(--surface,#f6f8fd)}
  .open,.more{border:0;background:transparent;font:inherit;cursor:pointer}
  .open{flex:1;min-width:0;padding:12px 2px;text-align:left;gap:12px}
  .totals{font-size:12px;font-weight:550;border-top:1px solid var(--line)}
  .more{display:block;margin:10px auto;color:var(--blue);padding:8px;font-size:14px}
  .limited{width:32px;justify-content:center}
  small,p,.limited{color:var(--muted)}
  p{text-align:center;font-size:14px;margin:24px}
  @media(max-width:570px){.row,.bar{gap:5px;padding-inline:9px}.open{gap:7px}.row{font-size:13px}}
</style>
