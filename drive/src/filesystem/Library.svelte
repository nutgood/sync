<script lang="ts">
  import { warnBeforeLeaving } from "../release";
  import { onDestroy,onMount,untrack } from "svelte";
  import { AlertCircle, ArrowDown, ArrowUp, Check, ChevronDown, ChevronRight, Download, Ellipsis, FilePenLine,
    FilePlus2, FileUp, FolderInput, FolderOpen, FolderPlus, FolderUp, HardDrive, History, Info, LockKeyholeOpen,
    RefreshCw, RotateCcw, Trash2, Upload, X, PanelsTopLeft } from "@lucide/svelte";
  import type { Bridge } from "../bridge";
  import { date, readable } from "../common";
  import { anchor, type MenuAnchor, type Order } from "../library";
  import { fromDrop,fromPicker } from "../model";
  import Menu from "../Menu.svelte";
  import Option from "../Option.svelte";
  import Button from "../ui/Button.svelte";
  import FileIcon from "../ui/FileIcon.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { ambiguousTemplate,isCompound,supported } from "../office/formats";
  import { ServerDocuments } from "./office";
  import { Browser } from "./browser.svelte";
  import { display,reason } from "./client";
  import type { Library, Location, NativeEntry } from "./types";
  import Details from "./Details.svelte";
  import FileView from "./FileView.svelte";
  import SaveCopy from "./SaveCopy.svelte";
  import Pending from "./Pending.svelte";
  import type { Dialog } from "./dialogs";
  import type { Hold } from "../drive-state.svelte";

  let {bridge,library,location,query,go,success,paused,renew,office,hold}:{
    bridge:Bridge;library:Library;location:Location;query:string;go:(loc:Location)=>void;
    success:(message:string)=>void;paused:boolean;renew:()=>void;
    office:(server:ServerDocuments,file?:NativeEntry)=>void;hold:Hold;
  }=$props();
  const browser=new Browser(untrack(()=>bridge),()=>library,()=>location,()=>paused,text=>success(text));
  const trash=$derived(location.trash);
  const name=$derived(trash?"Trash":location.path.at(-1)?.name??library.name);
  const page=$derived(browser.snapshot);
  let gathering=$state.raw<AbortController>();
  const busy=$derived(!!browser.transfer || !!gathering);
  const edit=$derived(library.access!=="reader" && !paused);
  const owner=$derived(library.access==="owner" && !paused);
  let limit=$state(160);
  let order=$state<Order>({by:"name",reverse:false});
  let dialog=$state.raw<Dialog>();
  let menu=$state.raw<{at:MenuAnchor;file?:NativeEntry}>();
  let picker:HTMLInputElement,folders:HTMLInputElement,replace:HTMLInputElement;
  let replacing:NativeEntry|undefined;
  let error=$state("");
  let drag=$state(0);
  let unreadable=$state.raw<string[]>([]);
  const writable=$derived(browser.writable && !busy && !!page);
  const collator=new Intl.Collator(undefined,{numeric:true,sensitivity:"base"});
  const rows=$derived.by(()=>{
    const q=query.toLocaleLowerCase().trim();
    const rows=page?.entries.filter(e=>e.name.toLocaleLowerCase().includes(q))??[];
    const {by,reverse}=order;
    return rows.sort((a,b)=>{
      if(a.kind!==b.kind)return a.kind==="folder"?-1:1;
      const diff=by==="name"?collator.compare(a.name,b.name):
        by==="modified"?(a.deleted??a.modified)-(b.deleted??b.modified):a.size-b.size;
      return (reverse?-1:1)*diff || collator.compare(a.name,b.name) || a.node-b.node;
    });
  });
  const here=$derived(location.path);
  const home=()=>go({id:library.id,path:[],trash:false});
  export function refresh(){error="";void browser.refresh();}
  function close(){dialog=undefined;void browser.forget();}
  function documents(){
    return new ServerDocuments(browser,file=>dialog={kind:"versions",file});
  }
  function enter(file:NativeEntry) {
    if(trash){
      if(edit && file.recoverable)dialog={kind:"restore",file};
      else if(file.kind==="file")dialog={kind:"versions",file};
      else dialog={kind:"info"};
    }else if(file.kind==="folder"){
      go({...location,path:[...here,{node:file.node,name:file.name}]});
    }else if(supported(display(file))){
      if(ambiguousTemplate(file.name)){
        const start=location;
        void perform(async()=>{
          const bytes=file.size<8?new Uint8Array():new Uint8Array(await (
            await browser.api.read(file,0,8,new AbortController().signal)).arrayBuffer());
          if(start!==location || dialog)return;
          if(isCompound(bytes))office(documents(),file);
          else dialog={kind:"preview",file};
        });
      }else office(documents(),file);
    }else dialog={kind:"preview",file};
  }
  function sort(by:Order["by"]){
    order={by,reverse:order.by===by?!order.reverse:by!=="name"};
  }
  async function perform(run:()=>Promise<unknown>){
    error="";
    try{await run();}
    catch(e){if((e as Error)?.name!=="AbortError")error=reason(e);}
  }
  function take(input:HTMLInputElement,file?:NativeEntry){
    const items=fromPicker(input.files);
    input.value="";
    if(writable && items.length)void perform(()=>browser.upload(items,file));
  }
  const canDrop=$derived(writable && !dialog && !browser.conflict);
  function cancelSelection(){
    if(!gathering)return;
    gathering.abort();
    gathering=undefined;
    success("Upload canceled. No files were sent.");
  }
  // Navigating inside this library keeps the selection and its original
  // destination. Leaving the library must never send files to another one.
  onDestroy(cancelSelection);
  function drop(e:DragEvent){
    drag=0;
    const data=e.dataTransfer;
    if(!canDrop || !data || !data.types.includes("Files"))return;
    e.preventDefault();
    void perform(async()=>{
      const target=location;
      const selection=gathering=new AbortController();
      const skipped:string[]=[];
      let files;
      try{
        files=await fromDrop(data,skipped,selection.signal);
        selection.signal.throwIfAborted();
      }finally{
        if(gathering===selection)gathering=undefined;
      }
      unreadable=skipped;
      if(paused || library.access==="reader"){
        success("Upload canceled. Check your access and drop the files again.");
        return;
      }
      await browser.upload(files,undefined,target);
    });
  }
  onMount(()=>folders.setAttribute("webkitdirectory",""));
  $effect(()=>{
    void location;
    menu=undefined;
    dialog=undefined;
    error="";
    unreadable=[];
    drag=0;
  });
  $effect(()=>{void location;void query;limit=160;});
</script>

<svelte:window ondragenter={e=>{if(canDrop&&e.dataTransfer?.types.includes("Files")){e.preventDefault();drag++;}}}
  ondragover={e=>{e.preventDefault();if(e.dataTransfer)e.dataTransfer.dropEffect=canDrop?"copy":"none";}}
  ondragleave={()=>drag=Math.max(0,drag-1)} ondrop={drop}
  onbeforeunload={e=>{if(busy) warnBeforeLeaving(e);}}/>

{#if here.length || trash}
  <div class="crumbs">
    <button onclick={home}>{library.name}</button><ChevronRight size={14}/>
    {#if !trash}
      {#each here.slice(0,-1) as part,i}
        <button onclick={()=>go({...location,path:here.slice(0,i+1)})}>{part.name}</button><ChevronRight size={14}/>
      {/each}
    {/if}
  </div>
{/if}

<div class="title-row">
  <div class="heading"><h1><bdi>{name}</bdi></h1>{#if !edit && !paused}<span class="view-only">Read only</span>{/if}</div>
  <div class="button-group">
    {#if trash}
      <Button icon={FolderOpen} onclick={home}>Back to files</Button>
      {#if owner}
        <Button icon={Trash2} disabled={!page?.entries.length || busy || browser.loading || !!query.trim()}
          onclick={()=>{if(page)dialog={kind:"empty",count:page.entries.length,revision:page.revision};}}>Empty trash</Button>
      {/if}
    {:else if edit}
      <Button icon={FolderPlus} disabled={!writable} onclick={()=>dialog={kind:"folder"}}>New folder</Button>
      <div class="split">
        <Button class="primary" icon={Upload} disabled={!writable} onclick={()=>picker.click()}>Upload</Button>
        <IconButton label="More library actions" disabled={!writable} aria-haspopup="menu" onclick={e=>menu={at:anchor(e)}}>
          <ChevronDown size={17}/>
        </IconButton>
      </div>
    {/if}
  </div>
</div>
<div class="native-toolbar">
  <button class="mode" onclick={()=>dialog={kind:"info"}}>
    <LockKeyholeOpen size={15}/>Unencrypted on server<Info size={14}/>
  </button>
  <span class="native-count" role="status">
    {#if browser.loading}<Spinner size={14}/>Checking folder…
    {:else if browser.problem || paused}<AlertCircle size={15}/>Disconnected
    {:else if browser.checked}
      <Check size={15}/>{rows.length.toLocaleString()} {rows.length===1?"item":"items"}
    {/if}
  </span>
  {#if owner}
    <IconButton label="Library storage" onclick={()=>dialog={kind:"info"}}><HardDrive size={17}/></IconButton>
  {/if}
  {#if !trash}
    <button class="trash-link" onclick={()=>go({id:library.id,path:[],trash:true})}><Trash2 size={16}/>Library trash</button>
  {/if}
</div>

{#if paused}
  <div class="notice banner">Sign in again to use this library.<Button onclick={renew}>Sign in</Button></div>
{:else if browser.problem || error}
  <div class="notice banner error" role="alert">{error || browser.problem}
    <Button icon={RefreshCw} onclick={refresh}>Refresh</Button>
  </div>
{/if}
{#if unreadable.length}
  <div class="notice banner" role="status">
    <details class="skipped">
      <summary>{unreadable.length} {unreadable.length===1?"file was":"files were"} skipped</summary>
      {#each unreadable as reason}<p><bdi>{reason}</bdi></p>{/each}
    </details>
    <IconButton label="Dismiss skipped files" onclick={()=>unreadable=[]}><X size={16}/></IconButton>
  </div>
{/if}
{#if page?.skipped}
  <details class="notice skipped">
    <summary>Skipped {page.skipped} {page.skipped===1?"entry":"entries"}</summary>
    <ul>
      {#each page.notices??[] as item}
        <li><strong><bdi>{item.name}</bdi></strong> · {item.reason==="ignored"?"Excluded by library settings":item.reason==="unavailable"?"Busy or temporarily unavailable":"Unsupported file type, link or mount"}</li>
      {/each}
    </ul>
    {#if page.skipped>(page.notices?.length??0)}Some entries have unsupported names or exceed this list’s limit.{/if}
  </details>
{/if}
{#if edit && !trash && page}
  {#key library.id}<Pending {browser}/>{/key}
{/if}
{#if trash}
  <p class="notice">Deleted items in <bdi>{library.name}</bdi>
    {#if library.trashDays}are kept for up to {library.trashDays} {library.trashDays===1?"day":"days"}.{:else}stay here until the owner removes them.{/if}
    {#if library.history==="managed"} Files deleted outside Drive may have no saved copy.{/if}
  </p>
{/if}

{#if gathering}
  <div class="transfer">
    <Spinner size={16}/>
    <div class="transfer-info" role="status">Reading selection…</div>
    <IconButton label="Cancel selection" onclick={cancelSelection}><X size={18}/></IconButton>
  </div>
{:else if browser.transfer}
  {const transfer=$derived(browser.transfer)}
  <div class="transfer" role="status">
    <div class="transfer-info">
      <div class="inline"><strong>{transfer.action} <bdi>{transfer.name}</bdi></strong>
        {#if transfer.files>1}<span>{transfer.index} of {transfer.files}</span>{/if}
      </div>
      <progress aria-label={transfer.action} max={Math.max(1,transfer.total)} value={transfer.done}></progress>
      <small>{readable(transfer.done)} of {readable(transfer.total)}{transfer.speed?" · "+readable(transfer.speed)+"/s":""}</small>
    </div>
    <IconButton label="Cancel transfer" onclick={()=>browser.cancel()}><X size={18}/></IconButton>
  </div>
{/if}

{#snippet sortLabel(by:Order["by"],text:string)}
  <button class="by" aria-label={"Sort by "+text.toLowerCase()} onclick={()=>sort(by)}>
    {text}{#if order.by===by}{#if order.reverse}<ArrowDown size={13}/>{:else}<ArrowUp size={13}/>{/if}{/if}
  </button>
{/snippet}

{#if page && rows.length}
  <div class="listing">
    <div class="listing-head">{@render sortLabel("name","Name")}<div class="when">{@render sortLabel("modified",trash?"Deleted":"Modified")}</div>
      <div class="size">{@render sortLabel("size","Size")}</div></div>
    {#each rows.slice(0,limit) as file (file.node)}
      {const shown=$derived(display(file))}
      <div class="line">
        <button class="entry" aria-label={"Open "+file.name} onclick={()=>enter(file)}>
          <FileIcon entry={shown} size={32}/>
          <span class="label"><bdi>{file.name}</bdi>
            {#if trash && !file.recoverable}<small>No saved copy</small>{/if}
          </span>
        </button>
        <span class="when">{date(file.deleted??file.modified)}</span>
        <span class="size">{file.kind==="file"?readable(file.size):"—"}</span>
        <div class="row-actions">
          {#if !trash && file.kind==="file"}
            <IconButton class="quick" label={"Download "+file.name} disabled={busy} onclick={()=>perform(()=>browser.download(file))}><Download size={16}/></IconButton>
          {:else if trash && edit && file.recoverable}
            <IconButton class="quick" label={"Restore "+file.name} disabled={busy} onclick={()=>dialog={kind:"restore",file}}><RotateCcw size={16}/></IconButton>
          {/if}
          <IconButton label={"More actions for "+file.name} disabled={busy || browser.loading} aria-haspopup="menu" onclick={e=>menu={at:anchor(e),file}}><Ellipsis size={20}/></IconButton>
        </div>
      </div>
    {/each}
  </div>
  {#if rows.length>limit}
    <div class="more"><Button onclick={()=>limit+=160}>Show more ({rows.length-limit} remaining)</Button></div>
  {/if}
{:else if page}
  <div class="empty">
    {#if trash}<Trash2 size={44}/>{:else}<FolderOpen size={50}/>{/if}
    <h2>{query.trim()?"No matches":trash?"Library trash is empty":"This folder is empty"}</h2>
    {#if query.trim()}<p>Try another file name in this folder.</p>
    {:else if writable}<p>Drop files here or add them directly to the server folder.</p>
      <Button icon={FilePlus2} onclick={()=>dialog={kind:"note"}}>New text file</Button>
    {/if}
  </div>
{:else if browser.loading}
  <div class="empty"><Spinner size={29}/><p>Reading from the server…</p></div>
{/if}

<input hidden bind:this={picker} type="file" aria-label="Upload library files" multiple onchange={e=>take(e.currentTarget)}/>
<input hidden bind:this={folders} type="file" aria-label="Upload library folder" multiple onchange={e=>take(e.currentTarget)}/>
<input hidden bind:this={replace} type="file" aria-label="Upload library replacement" onchange={e=>take(e.currentTarget,replacing)}/>
{#if drag && canDrop}<div class="drag-overlay"><div><Upload size={34}/><h2>Upload to {name}</h2><p>Unencrypted on server</p></div></div>{/if}

{#if menu}
  <Menu at={menu.at} close={()=>menu=undefined}>
    {#if menu.file}
      {const file=$derived(menu.file)}
      {#if !trash}
        <Option icon={FolderOpen} action={()=>enter(file)}>Open</Option>
      {:else if edit && file.recoverable}
        <Option icon={RotateCcw} disabled={busy} action={()=>dialog={kind:"restore",file}}>Restore</Option>
      {/if}
      {#if file.kind==="file"}
        {#if !trash || file.recoverable}
          <Option icon={Download} disabled={busy} action={()=>perform(()=>browser.download(file))}>Download</Option>
        {/if}
        <Option icon={History} action={()=>dialog={kind:"versions",file}}>Version history</Option>
        {#if writable}
          <Option icon={FileUp} action={()=>{replacing=file;replace.value="";replace.click();}}>Upload new version</Option>
        {/if}
      {/if}
      {#if !trash && edit}
        <hr/>
        <Option icon={FilePenLine} disabled={busy} action={()=>dialog={kind:"rename",file}}>Rename</Option>
        <Option icon={FolderInput} disabled={busy} action={()=>dialog={kind:"move",file}}>Move</Option>
        <Option icon={Trash2} disabled={busy} danger action={()=>dialog={kind:"delete",file}}>Move to trash</Option>
      {:else if trash && owner}
        <hr/><Option icon={Trash2} disabled={busy} danger action={()=>dialog={kind:"purge",file}}>Delete forever</Option>
      {:else if trash && file.kind==="folder" && (!edit || !file.recoverable)}
        <Option icon={Info} action={()=>dialog={kind:"info"}}>Library details</Option>
      {/if}
    {:else}
      <Option icon={Upload} action={()=>picker.click()}>Upload files</Option>
      <Option icon={FolderUp} action={()=>folders.click()}>Upload folder</Option>
      <hr/>
      <Option icon={FilePlus2} action={()=>dialog={kind:"note"}}>New text file</Option>
      <Option icon={PanelsTopLeft} action={()=>office(documents())}>New Office file</Option>
    {/if}
  </Menu>
{/if}
{#if dialog?.kind==="preview"}
  {const file=$derived(dialog.file)}
  <FileView {browser} {file} {hold} {close} versions={()=>dialog={kind:"versions",file}}/>
{:else if dialog}
  {#key dialog}<Details {browser} {dialog} {hold} {close} {library} {success}/>{/key}
{/if}
{#if browser.conflict}
  {#key browser.conflict}<SaveCopy conflict={browser.conflict}/>{/key}
{/if}

<style>
  h1 { overflow-wrap:anywhere }
  .skipped {margin-bottom:14px}
  .skipped summary {cursor:pointer;font-weight:550}
  .skipped ul {list-style:none;margin:8px 0 0;padding:0;line-height:1.65}
  .native-toolbar,.mode,.trash-link,.native-count,.entry,.row-actions,.by,.transfer { display:flex; align-items:center }
  .native-toolbar { gap:17px; margin:18px 0 22px; flex-wrap:wrap; font-size:13px; color:var(--muted) }
  .mode { padding:6px 10px; gap:7px; border-radius:8px; font-size:12px; font-weight:550; background:#fff4df; color:#85510e }
  .mode:hover { background:#ffebc5 }
  .native-count,.by,.trash-link { gap:6px }
  .native-count :global(svg) { color:var(--green) }
  .trash-link { margin-left:auto; padding:7px 0; font-weight:540 }
  .trash-link:hover,.by:hover { color:var(--blue) }
  .listing { margin-top:24px; --cols:minmax(0,1fr) 22% 13% 84px }
  .line,.listing-head { display:grid; grid-template-columns:var(--cols); gap:10px; align-items:center; padding:0 10px; border-bottom:1px solid #eaf0f7 }
  .listing-head { padding-bottom:10px; color:var(--muted); font-size:12px; font-weight:550; border-color:var(--line) }
  .line { min-height:60px; color:var(--muted); font-size:13px }
  .line:hover,.line:focus-within { background:#f6f9fe }
  .entry { text-align:left; color:var(--ink); gap:13px; min-width:0; min-height:59px; font-weight:530; font-size:14px }
  .label,bdi,.transfer-info strong { min-width:0; white-space:nowrap; overflow:hidden; text-overflow:ellipsis }
  .label bdi {display:block}
  .heading bdi { white-space:normal }
  .label small { color:var(--muted); font-weight:430 }
  .entry:hover { color:var(--blue) }
  .row-actions { justify-content:flex-end; gap:5px }
  .row-actions :global(.quick) { opacity:0 }
  .line:hover :global(.quick),.line:focus-within :global(.quick){opacity:1}
  .transfer { background:#f3f7ff; border-radius:12px; padding:12px 16px; gap:14px; margin:12px 0 }
  .transfer-info { flex:1; min-width:0 }
  .transfer-info span,.transfer-info small { flex-shrink:0; color:var(--muted) }
  progress { width:100%; height:6px; accent-color:var(--blue) }
  .empty :global(svg) {color:var(--blue)}
  .more { display:flex; justify-content:center; padding:17px }
  @media(max-width:840px){
    .when {display:none}
    .listing {--cols:minmax(0,1fr) 17% 44px}
    .row-actions :global(.quick){display:none}
  }
  @media(max-width:600px){
    .listing {--cols:minmax(0,1fr) 61px 35px;margin-top:19px}
    .line,.listing-head {padding:0;gap:4px}
    .size {font-size:12px;text-align:right;justify-self:end}
    .native-toolbar {gap:9px;margin:17px 0 14px}
    .native-count {display:none}
    .entry {gap:8px}
    .trash-link {font-size:12px}
    .heading {width:100%}
  }
</style>
