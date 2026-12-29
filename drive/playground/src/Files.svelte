
<script lang="ts">
  import { untrack } from "svelte";
  import { ArchiveRestore, ArrowDownToLine, ArrowUp, ArrowUpRight, Box, ChevronRight, Database, File, FilePlus, Folder, FolderPlus, History, Pin, Trash2, Upload, Users, Eye } from "@lucide/svelte";
  import { brief,bytes,fullPath,type Command,type Version,type NodeRecord,type Output } from "./model";
  import { download,encode } from "./save";
  import type { Lab } from "./lab.svelte";
  import Versions from "./Versions.svelte";
  let {lab}:{lab:Lab}=$props();
  const initial=untrack(()=>lab.device);
  let device=$state(initial);
  let choice=$state(untrack(()=>lab.sid));
  let d=$derived(lab.current!.devices[device]);
  let space=$derived(d.spaces.find(s=>s.id===choice)??d.spaces[0]);
  let nodes=$derived(space?.nodes??[]);
  let directory=$state("");
  let root=$derived(nodes.find(n=>!n.parent));
  let parent=$derived(nodes.find(n=>n.id===directory)??root);
  let selected=$state("");
  let item=$derived(nodes.find(n=>n.id===selected));
  let trash=$state(false);
  let list=$derived(nodes.filter(n=>trash?n.deleted:!!n.parent&&n.parent===parent?.id&&!n.deleted)
    .sort((a,b)=>Number(b.kind==="Folder")-Number(a.kind==="Folder")||a.name.localeCompare(b.name)));
  let folder=$derived(parent?fullPath(parent,nodes):"/");
  let path=$derived(item?fullPath(item,nodes):"");
  let files=$state<"new"|"folder"|"">("");
  let name=$state("");
  let text=$state("");
  let field=$state("playground.color");
  let value=$state("violet");
  let move=$state("/");
  let versions=$state<Version[]>();
  let result=$state.raw<Output>();
  let start=$state(0);
  let end=$state(64);
  let confirm=$state(false);
  let upload:HTMLInputElement=$state()!;
  let manifest=$derived(lab.current!.tables.version.rows.find(r=>r.fields?.version_id===item?.version&&item?.version)?.fields?.manifest_id);
  let canWrite=$derived(space&&["Owner","Admin","Writer","Editor"].includes(space.role));
  let owns=$derived(space?.role==="Owner");
  let base=$derived({device,space:space?.id});
  function reset(id=""){
    directory=id;selected="";files="";versions=undefined;result=undefined;
    confirm=false;lab.error="";
  }
  function focus(n:NodeRecord){
    reset(directory);selected=n.id;name=n.name;text="";move=folder;
    start=0;end=Math.min(n.size??64,64);
  }
  function open(n:NodeRecord){
    trash=false;
    if(n.mount){choice=n.mount;reset()}
    else reset(n.id);
  }
  async function editDocument(node:string){
    if(await lab.one("Open document",{...base,op:"doc-open",node},false))lab.navigate("documents");
  }
  function begin(type:"new"|"folder"){
    reset(directory);files=type;name=type==="new"?"note.txt":"Projects";text="";
  }
  function pathFor(child:string){return (folder==="/"?"":folder)+"/"+child.trim()}
  async function write(title:string,fields:Command){
    return lab.mutate(title,{...base,node:item?.id,...fields});
  }
  async function create(){
    const v=await write("Create "+name,{op:files==="new"?"put":"mkdir",path:pathFor(name),text});
    if(v){const added=nodes.find(n=>n.id===v[0].node);if(added)focus(added);else reset(directory)}
  }
  async function load(){
    const f=upload.files?.[0];if(!f)return;
    upload.value="";
    if(f.size>8*1024*1024){lab.error="Choose a file up to 8 MiB.";return}
    // Reading the file takes time. Keep the folder that was open before.
    const instance=lab,title="Upload "+f.name;
    const target={...base,path:pathFor(f.name)};
    const base64=await instance.prepare(title,()=>encode(f));
    if(base64===undefined)return;
    const v=await instance.mutate(title,{...target,op:"put",base64});
    if(device!==target.device||space?.id!==target.space)return;
    const added=nodes.find(n=>n.id===v?.[0]?.node);if(added)focus(added);
  }
  async function read(range=false){
    const v=await lab.one((range?"Read range of ":"Read ")+item!.name,{...base,node:item!.id,op:"read",...(range?{start,end}:{})},false);
    if(v){
      result={...v,range};text=String(v.text);
      versions=undefined;
    }
  }
  async function get(){
    const v=await lab.one("Download "+item!.name,{...base,op:"download",node:item!.id},false);
    if(v)download(item!.name,v.base64);
  }
  async function history(){
    const v=await lab.one("Load file history",{...base,op:"versions",node:item!.id},false);
    if(v){versions=v.versions as Version[];result=undefined}
  }
  async function relocate(title:string,c:Command){
    if(await write(title,c))reset(directory)
  }
</script>

<fieldset class="dialogue stack" disabled={!!lab.busy}>
  <div class="row">
    <div class="segments">
      {#each lab.current!.devices as client,i}{#if client.id}
        <button aria-pressed={device===i} onclick={()=>{device=i;reset()}}>{client.label}</button>
      {/if}{/each}
    </div>
    <select aria-label="Browse space" value={space?.id} onchange={e=>{choice=e.currentTarget.value;reset()}}>
      {#each d.spaces as s}<option value={s.id}>{s.name??brief(s.id)} · {s.role}</option>{/each}
    </select>
    <span class={["badge",{gray:!d.online}]}>{d.online?"Online":"Offline"}</span>
    <div class="spacer"></div>
    <button class="btn compact" aria-pressed={trash} onclick={()=>{trash=!trash;reset()}}><Trash2 size={14}/>{trash?"Back to files":"Trash"}</button>
  </div>
  {#if space}
    <div class="row tight">
      {#if !trash}
        <button class="icon" aria-label="Parent folder" disabled={!parent?.parent} onclick={()=>reset(parent?.parent??"")}><ArrowUp size={14}/></button>
        <strong>{folder}</strong><div class="spacer"></div>
        {#if canWrite}
          <button class="btn" onclick={()=>begin("folder")}><FolderPlus size={15}/>New folder</button>
          <button class="btn" onclick={()=>begin("new")}><FilePlus size={15}/>New file</button>
          <button class="btn" onclick={()=>upload.click()}><Upload size={15}/>Upload</button>
          <input hidden type="file" aria-label="Select local file" bind:this={upload} onchange={load}/>
        {/if}
      {:else}
        <h3>Trash in {space.name}</h3><div class="spacer"></div>
        {#if confirm}
          <span class="hint">Permanently discard {list.length} entries?</span>
          <button class="btn" onclick={()=>confirm=false}>Cancel</button>
          <button class="btn danger" onclick={()=>relocate("Empty trash",{op:"empty-trash"})}>Discard permanently</button>
        {:else}
          {#if !owns}<span class="hint" id="trash-owner">Only the owner of this space can empty the trash.</span>{/if}
          <button class="btn danger" disabled={!list.length||!owns} aria-describedby={owns?undefined:"trash-owner"} onclick={()=>confirm=true}>Empty trash</button>
        {/if}
      {/if}
    </div>
    <div class="columns">
      <div class="tree">
        {#each list as n}
          <div class={["tree-row",{selected:n===item}]}>
            <button class="select" aria-pressed={n===item} title={n.name} onclick={()=>focus(n)} ondblclick={()=>{if(!trash&&(n.kind==="Folder"||n.mount))open(n)}}>
              {#if n.mount}<Users size={16}/>{:else if n.kind==="Folder"}<Folder size={16}/>{:else}<File size={16}/>{/if}
              <span>{n.name}</span>{#if n.pinned}<Pin size={12}/>{/if}
              <small>{n.kind==="Folder"?"":n.conflict?"Conflict":bytes(n.size)}</small>
            </button>
            {#if !trash&&(n.kind==="Folder"||n.mount)}
              <button class="icon" title="Open folder" aria-label={"Open "+n.name} onclick={()=>open(n)}><ChevronRight size={16}/></button>
            {/if}
          </div>
        {:else}<p class="hint empty">{trash?"Trash is empty.":"This folder is empty."}</p>{/each}
      </div>
      <section class="stack side">
        {#if files}
          <h3>{files==="new"?"New file":"New folder"}</h3>
          <label class="control"><span>Name</span><input bind:value={name} maxlength="180"/></label>
          {#if files==="new"}<label class="control"><span>File contents</span><textarea bind:value={text} maxlength="64000" rows={5}></textarea></label>{/if}
          <div class="row">
            <button class="btn primary" disabled={!name.trim()||name.includes("/")} onclick={create}>Create</button>
            <button class="btn" onclick={()=>files=""}>Cancel</button>
          </div>
        {:else if item}
          <div class="row small"><strong>{item.name}</strong><span class="chip">{item.kind}</span>{#if item.conflict}<span class="badge warn">Conflict</span>{/if}</div>
          <div class="identity">
            <span>{path}</span><code>{item.id}</code>
          </div>
          {#if trash}
            <button disabled={!canWrite} class="btn primary" onclick={()=>relocate("Restore from trash",{op:"untrash"})}><ArchiveRestore size={15}/>Restore from trash</button>
          {:else}
            <div class="row tight">
              {#if item.mount||item.kind==="Folder"}
                <button class="btn primary" onclick={()=>open(item!)}>Open folder<ChevronRight size={14}/></button>
              {:else if item.kind==="Document"}
                <button class="btn primary" onclick={()=>editDocument(item!.id)}>Edit document</button>
              {:else if item.kind==="File"}
                <button class="btn primary" onclick={()=>read()}><Eye size={14}/>Read file</button>
                <button class="btn" onclick={get}><ArrowDownToLine size={14}/>Download</button>
                <button class="btn" onclick={history}><History size={13}/>Versions</button>
              {/if}
              {#if !item.mount}
                <button class="btn" onclick={()=>lab.one(item!.pinned?"Unpin":"Pin for offline access",{...base,op:"pin",node:item!.id,on:!item!.pinned},false)}><Pin size={14}/>{item.pinned?"Unpin":"Pin offline"}</button>
              {/if}
              {#if manifest}
                <button class="text-btn" onclick={()=>{lab.objectKey=String(manifest);lab.show(0);lab.modal=null;lab.go("objects")}}><Box size={13}/>Object<ArrowUpRight size={12}/></button>
              {/if}
            </div>
            {#if result}
              <div class="stack">
                <p class="hint">{bytes(Number(result.bytes))} · {result.range?"Range":"Full file"} · BLAKE3 prefix <code>{result.digest}</code></p>
                {#if result.binary}<pre>{result.hex??"Binary file"}</pre>
                {:else if result.truncated||result.range||!canWrite}
                  <pre>{result.text}</pre>{#if result.truncated}<p class="hint">Preview limited to 64 KiB.</p>{/if}
                {:else}
                  <label class="control"><span>Text on {d.label}</span><textarea rows={4} bind:value={text} maxlength="65536"></textarea></label>
                  <div><button class="btn compact" onclick={async()=>{if(await write("Save "+item!.name,{op:"put",path,text}))result=undefined}}>Save edits</button></div>
                {/if}
              </div>
            {/if}
            {#if versions}<Versions {lab} {device} space={space.id} node={item.id} bind:versions/>{/if}
            {#if item.kind==="File"}
              <details class="fold"><summary>Read a byte range</summary>
                <div class="row bottom">
                  <label class="control range"><span>Start</span><input type="number" min="0" bind:value={start}/></label>
                  <label class="control range"><span>End (exclusive)</span><input type="number" min="0" bind:value={end}/></label>
                  <button class="btn" disabled={!(start>=0&&end>start&&end<=(item.size??0))} onclick={()=>read(true)}>Read range</button>
                </div>
              </details>
            {/if}
            {#if canWrite&&!item.mount}
              <details class="fold"><summary>Rename or move</summary>
                <div class="stack">
                  <div class="row bottom"><label class="control grow"><span>New name</span><input bind:value={name} maxlength="180"/></label>
                    <button class="btn" disabled={!name.trim()||name===item.name} onclick={()=>write("Rename entry",{op:"rename",text:name.trim()})}>Rename</button></div>
                  <div class="row bottom"><label class="control grow"><span>Destination</span><select bind:value={move}>
                    {#each nodes.filter(n=>n.kind==="Folder"&&!n.deleted&&n.id!==item?.id) as n}
                      <option value={fullPath(n,nodes)}>{fullPath(n,nodes)}</option>
                    {/each}
                  </select></label>
                    <button class="btn" disabled={move===folder} onclick={()=>relocate("Move entry",{op:"move",text:move})}>Move</button>
                  </div>
                </div>
              </details>
            {/if}
            <details class="fold"><summary>Metadata ({Object.keys(item.metadata).length})</summary>
              {#each Object.entries(item.metadata) as [k,v]}
                <div class="row"><code>{k} · {v}</code>{#if canWrite}<button class="text-btn danger" onclick={()=>write("Remove metadata",{op:"meta",field:k,remove:true})}>Remove</button>{/if}</div>
              {/each}
              {#if canWrite}
              <div class="row bottom"><label class="control grow"><span>Field</span><input bind:value={field}/></label>
                <label class="control grow"><span>Text value</span><input bind:value={value}/></label>
                <button class="btn" onclick={()=>write("Update metadata",{op:"meta",field,text:value})}>Set</button>
              </div>
              {/if}
            </details>
            {#if canWrite&&!item.mount}
              <div><button class="text-btn danger" onclick={()=>relocate("Move to trash",{op:"trash"})}><Trash2 size={13}/>Move to trash</button></div>
            {/if}
          {/if}
        {:else}<p class="hint">Select an item to read or edit it. Open folders with the arrow next to their name.</p>{/if}
      </section>
    </div>
  {:else}<p class="tip">This client has no followed spaces yet.</p>{/if}
  {#if lab.error}<p role="alert" class="tip invalid">{lab.error}</p>
  {:else if lab.busy}<p class="hint">{lab.busy}…</p>
  {:else if lab.last}<div class="row hint"><span>{lab.last}</span><button class="text-btn" onclick={()=>{lab.modal=null;lab.go("traffic")}}>Trace the action<ArrowUpRight size={13}/></button></div>{/if}
</fieldset>
<style>
  .dialogue{border:0;min-width:0;margin:0;padding:0;gap:15px}
  select{max-width:100%;height:34px}
  .columns{display:grid;grid-template-columns:minmax(185px,36%) minmax(0,1fr);border:1px solid var(--border);border-radius:10px;min-height:250px}
  .side{padding:17px;gap:10px;min-width:0;max-height:59vh;overflow:auto}
  .tree{border-right:1px solid var(--border);padding:8px;background:#fbfbfe;overflow:auto;max-height:59vh;border-radius:10px 0 0 10px}
  .tree-row,.select,.identity{display:flex;align-items:center;color:var(--secondary);font-size:13px}
  .tree-row{border-radius:7px}
  .tree-row:hover{background:#f1f3fa}
  .tree-row.selected{background:var(--tint);color:#6649d4}
  .select{flex:1;min-width:0;gap:8px;padding:10px;color:inherit}
  .select span{text-overflow:ellipsis;overflow:hidden;white-space:nowrap;font-weight:550}
  .select small{flex-shrink:0;margin-left:auto}
  .identity,.empty{overflow-wrap:anywhere;color:var(--secondary);font-size:12px}
  .empty{padding:10px}
  .identity{align-items:baseline;flex-direction:column;gap:4px}
  .range{flex:1 1 95px}
  @media(max-width:735px){.columns{grid-template-columns:100%}.tree{max-height:185px;border-bottom:1px solid var(--border);border-right:0}.side{padding:12px;max-height:none}}
</style>
