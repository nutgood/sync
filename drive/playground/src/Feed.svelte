<script lang="ts">
  import {ArrowRight,ArrowUpRight,Check,ChevronDown,FileText,ListChecks,Inbox,RefreshCw,ShieldCheck} from "@lucide/svelte";
  import {captionCommands} from "./tour";
  import {brief,bytes,quantity} from "./model";
  import type {Lab} from "./lab.svelte";
  import type {Graph} from "./references";
  import Source from "./Source.svelte";
  let {lab,graph,index,block,received}:{lab:Lab;graph:Graph;index:number;block:boolean;received:(g:Graph)=>void}=$props();
  let size=$state(4),count=$state(3);
  let feed=$derived(graph.feed);
  let local=$derived(feed?.catalog);
  let album=$derived(graph.albums[index]);
  let ready=$derived(!block&&!lab.busy);
  let stored=$derived(feed?.pages??0);
  let last=$derived(feed?.cut??0);
  let behind=$derived(graph.published>last);
  let stateLabel=$derived(!feed?"No subscription":feed.needsSnapshot?"Needs a new copy":!stored?"Ready for the first page":!feed.complete?"More pages to read":behind?"New changes available":"All pages received");
  async function run(op:string,title:string){
    const commands=op==="compact"?captionCommands(index):[{
      op:op==="checkpoint"?"ref-checkpoint":"ref-feed-"+op,
      index,budget:size*1024,count
    }];
    const values=await lab.run(title,commands,false);
    if(!values)return;
    const next=values.at(-1) as unknown as Graph;
    received({...next,note:op==="compact"?"Sam followed 64 caption changes. The app asked for a fresh copy to shorten the saved list of pages.":next.note});
    const event=lab.activeRun.events.findLast(e=>e.kind==="request"&&e.path?.startsWith("/v1/references/"));
    if(event)lab.locate(event.id);
  }
</script>

<details class="delivery">
  <summary>
    <Inbox size={17}/>
    <strong>Sam’s copy of the library</strong>
    <span class="muted">{stateLabel}</span>
    <ChevronDown size={16}/>
  </summary>
  <div class="stack content">
    <p>Sam can get a list of shared items a page at a time. The app remembers where to start again. You can still open a photo above while Sam catches up.</p>
    <div class="path">
      <div>
        <span>Owner’s library</span>
        <strong>Event {graph.published}</strong>
        <small>{quantity(graph.imported,"sample note")} added</small>
      </div>
      <ArrowRight size={16}/>
      <div>
        <span>Sam’s last request</span>
        <strong>{stored?"Through event "+last:"No pages yet"}</strong>
        <small>{stored?"Part "+(feed!.part+1)+" · "+bytes(feed!.bytes):"Pick a page size below"}</small>
      </div>
      <ArrowRight size={16}/>
      <div>
        <span>Sam’s saved list</span>
        <strong>{local?quantity(local.objects.length,"item"):"No complete list"}</strong>
        <small>{quantity(stored,"saved page")}</small>
      </div>
    </div>
    <div class="row">
      <label class="row small">Page limit
        <select bind:value={size}>
          {#each [4,16,64,256,1024] as k}<option value={k}>{k} KiB</option>{/each}
        </select>
      </label>
      <button class="btn" disabled={!ready} onclick={()=>run("next","Read one library page")}><FileText size={14}/>Read one page</button>
      <button class="btn primary" disabled={!ready} onclick={()=>run("sync","Catch up Sam’s library")}><RefreshCw size={14}/>Catch up</button>
      <button class="btn" disabled={!ready} onclick={()=>run("open","Open Sam’s subscription")}>{feed?"Reopen subscription":"Start subscription"}</button>
    </div>
    {#if feed}
      <div class="checks">
        <div class={{passed:feed.complete}}>
          <ListChecks size={17}/>
          <div><strong>{feed.complete?"All parts of this update arrived":"The update is incomplete"}</strong>
            <p>
              {#if feed.needsSnapshot}Sam needs a fresh copy. Choose “Catch up” to request one.
              {:else if !feed.complete && !stored && !local}Sam has no list yet. Choose “Read one page” to start or “Catch up” to get all the pages.
              {:else if !feed.complete && !local}Sam can see the list once the app checks which items the owner shared. Choose “Catch up” to get the rest of the pages.
              {:else if !feed.complete}Sam can use the last complete list while the new pages arrive.
              {:else if behind}The owner saved newer changes. Choose “Catch up” to get them.
              {:else}Sam got {quantity(feed.items,"item")} and {quantity(feed.paths,"way")} to read on the last page.
              {/if}
            </p>
          </div>
        </div>
        <div class={{passed:feed.verified}}>
          <ShieldCheck size={17}/>
          <div><strong>{feed.verified?"The list matches the owner’s signed record":"The list still needs a check"}</strong>
            <p>{feed.verified?"The app checked the list for the groups it expected at event "+last+".":"Make a checkpoint on the owner’s device. Then choose “Catch up” to compare Sam’s list with it."}</p>
          </div>
        </div>
      </div>
    {/if}
    {#if local}
      <div class="row">
        <span class="chip">{quantity(local.collections,"collection")}</span>
        <span class="chip">{quantity(local.links,"link")}</span>
        <span class="chip">{quantity(local.direct,"direct grant")}</span>
        <span class="chip">{local.verified} groups checked</span>
      </div>
      <div class="items" role="list" aria-label="Sam’s saved items">
        {#each local.objects as item}
          <div role="listitem"><Check size={13}/><span>{item.title??"Waiting for the key"}</span><code title={item.id}>{brief(item.id,10)}</code></div>
        {:else}<p>No items in this list.</p>{/each}
      </div>
      <p class="hint">A saved row tells Sam what was in the list. The server checks access again when Sam asks for a file.</p>
    {/if}
    {#if graph.note}<div role="status" class="tip">{graph.note}</div>{/if}
    <div class="row">
      <button class="btn" disabled={!ready} onclick={()=>run("checkpoint","Sign the state of the library")}>Make a library checkpoint</button>
      <button class="btn" disabled={!ready||!feed?.complete} onclick={()=>run("ack","Confirm the last page again")}>Repeat the receipt</button>
      <Source topic="feed" title="How a device checks a list"/>
    </div>
    <details class="more">
      <summary>Import, cancel and recover</summary>
      <div class="stack">
        <p>These actions use the test library in this tab. They add sample data to the album you chose above.</p>
        <div class="row">
          <label class="row small">Notes
            <select bind:value={count}>{#each [2,3,5,10] as n}<option value={n}>{n}</option>{/each}</select>
          </label>
          <button class="btn" disabled={!ready} onclick={()=>run("import","Add sample notes to "+album.name)}>Import into {album.name}</button>
          <button class="btn" disabled={!ready} onclick={()=>run("cancel","Cancel a link before it opens")}>Cancel a draft link</button>
        </div>
        <p>Watch the number of saved pages. After 64 changes the client can ask for a fresh copy. This replaces the older pages on Sam’s device.</p>
        <div class="row">
          <button class="btn" disabled={!ready||!album.member||!album.active} onclick={()=>run("compact","Send 64 caption changes to Sam")}>Send 64 captions</button>
          <button class="text-btn" onclick={()=>lab.reveal("reference","",true)}>See the records<ArrowUpRight size={14}/></button>
        </div>
        <p>Use the owner’s phone to find the library from its signed record. The second test creates and deletes an empty group first. It leaves the albums alone.</p>
        <div class="row">
          <button class="btn" disabled={!ready||!lab.current?.devices[1].online} onclick={()=>run("recover","Recover the library on the phone")}>Recover on phone</button>
          <button class="btn" disabled={!ready||!lab.current?.devices[1].online} onclick={()=>run("archive","Recover after removing an empty group")}>Test a removed group</button>
        </div>
      </div>
    </details>
  </div>
</details>
<style>
  .delivery{border:1px solid var(--border);border-radius:10px;background:white;min-width:0}
  summary{cursor:pointer;list-style:none;font-weight:570}
  .delivery>summary{padding:14px 15px;display:flex;gap:10px;align-items:center;font-size:13px}
  .delivery>summary strong{margin-right:auto}
  .delivery>summary span{font-size:12px}
  .delivery[open]>summary{border-bottom:1px solid var(--border)}
  .delivery[open]>summary :global(svg:last-child){transform:rotate(180deg)}
  .content{padding:16px}
  .path{display:grid;grid-template-columns:minmax(0,1fr) 16px minmax(0,1fr) 16px minmax(0,1fr);align-items:center;gap:9px;color:#898eaf}
  .path div{display:grid;gap:6px;border-radius:9px;padding:14px;background:var(--dim);align-self:stretch}
  .path span,.path small{font-size:12px;line-height:1.45;color:#626d88}
  .path strong{font-size:15px;color:var(--ink)}
  p{font-size:13px;line-height:1.55;color:var(--secondary)}
  .checks{display:grid;grid-template-columns:1fr 1fr;gap:10px}
  .checks>div{display:flex;gap:10px;border-radius:7px;padding:12px;background:#fff8e8;color:#835721}
  .checks>.passed{background:#ecfaf5;color:#086449}
  .checks p{font-size:12px;color:inherit;margin-top:4px}
  .items{max-height:176px;overflow:auto}
  .items div{display:flex;align-items:center;gap:8px;padding:7px 1px;border-bottom:1px solid var(--border);font-size:13px}
  .items span{flex:1;overflow-wrap:anywhere}
  .items code{font-size:11px;color:var(--secondary)}
  .more summary{font-size:12px;color:#573fcb;list-style:revert}
  .more .stack{margin-top:12px}
  @media(max-width:740px){
    .path,.checks{grid-template-columns:1fr}
    .path :global(svg){transform:rotate(90deg);justify-self:center}
    .path div{padding:9px;gap:2px}
    .content{padding:12px}
    .delivery>summary{flex-wrap:wrap}
    .delivery>summary span{order:3;width:100%}
  }
</style>
