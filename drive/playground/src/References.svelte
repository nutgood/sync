<script lang="ts">
  import { Aperture, ArrowRight, ArrowUpRight, Database, FolderOpen, FileImage, Link2, Link2Off, ImagePlus, Eye, ShieldCheck, UserRoundMinus, Upload, X, Check, HardDrive } from "@lucide/svelte";
  import {brief,bytes} from "./model";
  import {postcard} from "./postcard";
  import {download,encode} from "./save";
  import type {Lab} from "./lab.svelte";
  interface CheckResult{state:"available"|"preparing"|"unavailable";title?:string;manifest?:string;reason?:string;}
  interface Album{name:string;id:string;link:string;space:string;member:boolean;active:boolean;links:number;caption?:string;reader:CheckResult}
  interface Graph{library:string;revision:string;id:string;incarnation:number;title?:string;bytes?:number;manifest?:string;
    trashed:boolean;albums:Album[];direct?:{id:string;active:boolean;reader:CheckResult};}
  let {lab}:{lab:Lab}=$props();
  let file:HTMLInputElement;
  let data=$state.raw<Graph>();
  let choice=$state(0);
  let active=$derived(data?.albums[choice]);
  let title=$state("Morning light");
  let caption=$state("");
  let dusk=$state(false);
  let media=$state("");
  let mime=$state("image/png");
  let start=$state(0),end=$state(128);
  type ReadResult={bytes:number;digest:string;base64:string;hex:string;start:number;end:number;path:string;full:boolean};
  let loaded=$state<ReadResult>();
  let oldManifest=$state("");
  let initial=$state(true);
  let graph=$derived(initial?undefined:data);
  let readable=$derived(graph?.albums.filter(a=>a.reader.state==="available").length??0);
  let block=$derived(!lab.current!.up||!lab.current!.devices[0].online||!lab.current!.devices[2].online);
  let indexes=$derived.by(()=>{
    const rows=lab.current!.tables.reference.rows.filter(r=>r.fields?.library_id===data?.library);
    return ["object","album","link","by_object","by_album","event","direct"].map(name=>{
      const hits=rows.filter(row=>row.fields?.record===name);
      return {name,key:hits.at(-1)?.key,count:hits.length};
    }).filter(k=>k.count>0);
  });
  $effect(()=>{
    if(lab.scene==="references"&&!media)media=postcard();
  });
  function select(i:number){
    choice=i;
    caption=data?.albums[i].caption??"";
    loaded=undefined;
  }
  function inspect(kind:string,id:string){
    const row=lab.current!.tables.reference.rows.find(r=>r.fields?.entity_id===id&&r.fields?.record===kind);
    if(row)lab.reveal("reference",row.key,true);
  }
  async function change(op:string,label:string,body?:string,type=mime){
    const v=await lab.one(label,{op:"ref-"+op,index:choice,title:title.trim(),text:op==="caption"?caption:title.trim(),base64:body,mime:type});
    if(!v)return;
    const previous=op==="open"?undefined:data;
    oldManifest=previous?.manifest??"";
    data=v as unknown as Graph;
    if(body){media=body;mime=type;}
    initial=false;
    if(data.title)title=data.title;
    select(previous?choice:0);
    const album=data.albums[choice];
    lab.reveal("reference",["link","caption","unlink"].includes(op)?"08"+data.library+album.link:"05"+data.library+data.id);
  }
  function another(){
    initial=true;choice=0;dusk=false;media=postcard();mime="image/png";title="Morning light";loaded=undefined;
  }
  async function swap(){
    const next=!dusk;
    await change("replace","Replace the shared photo",postcard(next),"image/png");
    if(!lab.error)dusk=next;
  }
  async function upload(){
    const photo=file.files?.[0];
    if(!photo)return;
    file.value="";
    if(!["image/jpeg","image/png","image/webp"].includes(photo.type)||photo.size>4*1024*1024){
      lab.error="Choose a PNG, JPEG or WebP image up to 4 MiB.";return;
    }
    const raw=await encode(photo);
    if(initial){media=raw;mime=photo.type;title=photo.name}
    else await change("replace","Upload a new edition",raw,photo.type);
  }
  async function read(index:number,full:boolean){
    const path=index===2?"direct grant":data!.albums[index].name;
    loaded=undefined;
    const result=await lab.one("Read "+(full?"photo":"range")+" via "+path,{op:"ref-read",index,...full?{}:{start,end}});
    if(!result)return;
    loaded={...result,path,full} as ReadResult;
    lab.pane="traffic";
  }
</script>
<div class="stack">
  <input hidden aria-label="Local photo" type="file" accept="image/jpeg,image/png,image/webp" bind:this={file} onchange={upload}/>
  {#if block}
    <div class="tip warn">The owner and guest need a connection to verify each access path.
      <button class="text-btn" onclick={()=>lab.run("Connect owner and reader",[{op:"server",on:true},{op:"online",on:true},{op:"online",device:2,on:true}])}>Reconnect</button>
    </div>
  {/if}
  {#if !graph}
    <div class="intro">
      {#if media}<img src={"data:"+mime+";base64,"+media} alt={title}/>{/if}
      <div class="stack">
        <h3>One photo in two albums</h3>
        <p class="hint">Publish once from a private library. Give Sam read access through Family and Vacation. Each album has a separate caption. Current and future album members can read the latest version.</p>
        <div class="row bottom">
          <label class="control grow">Photo title<input bind:value={title} maxlength={120}/></label>
          <button class="btn" onclick={()=>file.click()}><Upload size={14}/>Choose photo</button>
          <button class="btn primary" disabled={block||!media||!title.trim()} onclick={()=>change("open","Publish to Family and Vacation",media)}>Create albums <ArrowRight size={15}/></button>
        </div>
        <p class="hint">The server sees which albums overlap. The clients encrypt the file, title and captions.</p>
      </div>
    </div>
  {:else if active}
    <div class="row between">
      <div class="row small">
        <h3>Private library</h3>
        <span class="chip">{readable} of 2 album paths open to Sam</span>
      </div>
      <div class="row">
        <button class="text-btn" onclick={()=>change("probe","Check both reader paths")}>Check access</button>
        <button class="btn compact" onclick={another}>New library</button>
      </div>
    </div>
    <div class="graph">
      <section class="origin">
        <div class="thumb">
          <img class={{removed:graph.trashed}} src={"data:"+mime+";base64,"+media} alt={graph.title??"Deleted source"}/>
          <span>{graph.trashed?"In trash":bytes(graph.bytes)}</span>
        </div>
        <div class="stack">
          <button class="text-btn" onclick={()=>inspect("object",graph!.id)} title={graph.id}>Object {brief(graph.id)} · generation {graph.incarnation}<ArrowUpRight size={12}/></button>
          {#if graph.trashed}
            <p class="hint">Restore a private copy. Its previous shares stay closed.</p>
            <button class="btn" onclick={()=>change("restore","Restore as owner only")}>Restore source</button>
          {:else}
            <div class="row small">
              <label class="grow"><input aria-label="Photo title" bind:value={title} maxlength={120}/></label>
              <button class="btn compact" disabled={!title.trim()||title.trim()===graph.title} onclick={()=>change("title","Revise photo title")}>Rename</button>
            </div>
            <button class="text-btn" onclick={()=>{lab.objectKey=graph!.manifest!;lab.show(0);lab.go("objects")}} title={graph.manifest}>
              <HardDrive size={14}/>Manifest {brief(graph.manifest!,10)} <ArrowUpRight size={12}/>
            </button>
            <span class="muted">Revision {brief(graph.revision,10)}{#if oldManifest} · {oldManifest===graph.manifest?"bytes reused":"new file"}{/if}</span>
            <div class="row small">
              <button class="btn compact" onclick={swap}><ImagePlus size={14}/> Replace photo</button>
              <button class="icon" title="Choose a replacement photo" aria-label="Upload replacement" onclick={()=>file.click()}><Upload size={15}/></button>
              <button class="text-btn danger" onclick={()=>change("trash","Trash shared source")}>Trash source</button>
            </div>
          {/if}
        </div>
      </section>
      <svg viewBox="0 0 100 200" preserveAspectRatio="none" aria-hidden="true">
        {#each graph.albums as album,i}
          <path d={i?"M0 100 C50 100 50 151 100 151":"M0 100 C50 100 50 49 100 49"} class={{closed:!album.active}}/>
        {/each}
      </svg>
      <div class="albums">
        {#each graph.albums as album,i}
          <button aria-pressed={choice===i} class={{selected:choice===i}} onclick={()=>select(i)}>
            <div class="row small"><FolderOpen size={16}/><strong class="grow">{album.name}</strong>
              <span class={["badge",{gray:album.reader.state!=="available"}]}>{album.reader.state==="available"?"Sam can open":album.reader.state==="preparing"?"Preparing":"No access"}</span>
            </div>
            <div class="row small">
              {#if album.active}<Link2 size={14}/>{album.caption}{:else}<Link2Off size={14}/> Unlinked{/if}
            </div>
            <div class="row small"><small>{album.links} {album.links===1?"link":"links"} · {album.reader.title??(album.member?"No visible photo":"Sam removed")}</small></div>
          </button>
        {/each}
      </div>
    </div>
    {#if !graph.trashed}
      <div class="stack boxed">
        <div class="row between">
          <div class="row"><h3>{active.name}</h3>
            <button class="text-btn" onclick={()=>inspect("album",active!.id)}>Collection <ArrowUpRight size={12}/></button>
            <button class="text-btn" onclick={()=>inspect("link",active!.link)}>Link record <ArrowUpRight size={12}/></button>
          </div>
          <div class="row">
            {#if active.member}<button class="text-btn danger" onclick={()=>change("remove-member","Remove Sam from "+active!.name)}>Remove Sam from {active.name}</button>{/if}
            {#if active.active}<button class="btn compact" onclick={()=>change("unlink","Unlink from "+active!.name)}><Link2Off size={14}/>Unlink photo</button>
            {:else}<button class="btn compact" onclick={()=>change("link","Link into "+active!.name)}><Link2 size={14}/>Link photo</button>{/if}
          </div>
        </div>
        <div class="row bottom">
          {#if active.active}
            <label class="control grow">Album caption<input bind:value={caption} maxlength={192}/></label>
            <button class="btn" disabled={caption===active.caption} onclick={()=>change("caption","Change album caption")}>Save caption</button>
          {/if}
          <button class="btn primary" disabled={block} onclick={()=>read(choice,true)}><Eye size={15}/>Open via {active.name}</button>
          {#if active.reader.reason}<span class="muted">{active.reader.reason}</span>{/if}
        </div>
        <details class="fold">
          <summary>Byte ranges, direct grants & checkpoints</summary>
          <div class="stack">
            <div class="row bottom">
              <label class="control grow">Start byte<input type="number" min="0" max={graph.bytes} bind:value={start}/></label>
              <label class="control grow">End byte · exclusive<input type="number" min={start} max={graph.bytes} bind:value={end}/></label>
              <button class="btn" disabled={!(Number.isInteger(start)&&Number.isInteger(end)&&start>=0&&end>start&&end<=graph.bytes!)} onclick={()=>read(choice,false)}>Read range</button>
            </div>
            <p class="hint">A direct grant to Family members works independently of the album link. Unlink the photo to try it.</p>
            <div class="row tight">
              {#if graph.direct?.active}
                <button class="btn" onclick={()=>change("revoke","Revoke direct grant")}>Revoke direct grant</button>
              {:else}<button class="btn" onclick={()=>change("grant","Direct grant to Family")}>Grant directly</button>{/if}
              {#if graph.direct}<button class="btn" onclick={()=>read(2,true)}>Open via grant</button><span class="muted">{graph.direct.reader.state}</span>{/if}
              <button class="text-btn" onclick={()=>change("checkpoint","Checkpoint reference library")}>Checkpoint library</button>
            </div>
          </div>
        </details>
      </div>
      {#if loaded}
        <div class="tip ok row">
          {#if loaded.full}<img class="receipt" src={"data:"+mime+";base64,"+loaded.base64} alt={"Sam’s copy of "+graph.title}/>{/if}
          <div class="grow"><strong>Sam received {bytes(loaded.bytes)} via {loaded.path}</strong>
            <div>Bytes {loaded.start}–{loaded.end-1} · BLAKE3 prefix {loaded.digest}</div>
            {#if !loaded.full}<code>{loaded.hex}</code>{/if}
          </div>
          <button class="text-btn" onclick={()=>download(loaded!.full?"photo."+mime.split("/")[1]:"range.bin",loaded!.base64,loaded!.full?mime:undefined)}>Download</button>
          <button class="icon" aria-label="Dismiss file" onclick={()=>loaded=undefined}><X size={14}/></button>
        </div>
      {/if}
    {/if}
    <div class="row small">
      <Database size={14}/><span class="muted">Reference records</span>
      {#each indexes as k}<button class="chip" onclick={()=>lab.reveal("reference",k.key,true)}>{k.name} · {k.count}</button>{/each}
    </div>
  {/if}
</div>
<style>
  .intro,.origin,.graph{display:grid;align-items:center;margin:0;min-width:0;gap:17px}
  .intro{grid-template-columns:minmax(180px,26%) minmax(0,1fr)}
  .intro img,.thumb img{width:100%;display:block;aspect-ratio:5/3;object-fit:cover;border-radius:9px}
  .receipt{object-fit:cover;max-width:100%;width:116px;height:74px;border-radius:5px}
  .graph{grid-template-columns:1.5fr .16fr 1fr;gap:0}
  .origin{border-radius:10px;border:1px solid #dbddf0;padding:12px;grid-template-columns:minmax(90px,37%) minmax(0,1fr);background:#fbfbff}
  .origin>.stack{gap:9px;align-items:flex-start}
  .origin .row{width:100%}
  .thumb{position:relative}
  .thumb span{position:absolute;bottom:7px;right:7px;background:#11223fcc;color:white;font-size:11px;border-radius:5px;padding:3px 6px}
  .removed{filter:grayscale(1);opacity:.5}
  .graph>svg{width:100%;height:100%;max-height:212px;justify-self:stretch;overflow:visible}
  path{fill:none;stroke:#9583fa;stroke-width:2;vector-effect:non-scaling-stroke}
  path.closed{stroke:#bec4d6;stroke-dasharray:4 5}
  .albums{display:grid;gap:10px;min-width:0}
  .albums button{display:grid;gap:7px;border:1px solid var(--border);border-radius:10px;padding:11px 14px;font-size:13px;min-width:0;overflow-wrap:anywhere}
  .albums button:hover{border-color:#afa1fe}
  .albums .selected{background:#f6f4ff;border-color:#a79afa}
  .albums small{color:var(--secondary);font-size:12px;word-break:break-word}
  code{word-break:break-all}
  @container workspace (max-width:900px){
    .origin{grid-template-columns:1fr}.thumb img{height:112px;aspect-ratio:unset}
  }
  @container workspace (max-width:700px){
    .graph,.intro,.origin{grid-template-columns:100%;gap:12px}.graph>svg{display:none}
    .intro img,.thumb img{max-height:154px;aspect-ratio:unset}
  }
</style>
