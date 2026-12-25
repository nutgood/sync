<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { ArrowRight, ChevronRight, Database, FileUp, LockKeyhole, Plus, RefreshCw, Route, ShieldCheck } from "@lucide/svelte";
  import boat from "../art/rowboat.jpg";
  import { message } from "../bridge";
  import type { SheetProps } from "../content";
  import type { OfflineDatabase, Space, SyncStatus } from "../types";
  import Modal from "../ui/Modal.svelte";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { Client, type Descriptor, type Opened } from "./api";
  import { blank, travel, isTrip, seed } from "./sample";
  import Setup from "./Setup.svelte";
  import Workspace from "./Workspace.svelte";

  let { bridge, space, status, selection, close, changed }: SheetProps & {
    space: Space; status:SyncStatus|null; selection?: Pick<OfflineDatabase,"name"|"version">;
  } = $props();
  const api = untrack(() => new Client(bridge,space.id));
  const reader = $derived(space.role==="reader");
  let list = $state.raw<Descriptor[]>([]);
  let busy = $state(false);
  let loaded = $state(false);
  let catalogueRead: Promise<void> = Promise.resolve();
  let error = $state("");
  let setup = $state.raw<{descriptor:Descriptor; file?:File; review?:boolean}>();
  let active = $state.raw<{descriptor:Descriptor; db:Opened}>();
  let upload = $state<HTMLInputElement>();
  let edited = $state(false);
  let discard = $state<"leave"|"close">();
  let creating = $state(false);

  async function run(f:()=>Promise<void>) {
    if (busy) return;
    busy=true;
    error="";
    try { await f(); } catch (e) { error=message(e); } finally { busy=false; }
  }
  function load() {
    catalogueRead=run(async()=>{list=await api.send("catalogue",{}); loaded=true;});
    return catalogueRead;
  }
  async function initialLoad() {
    await load();
    if (!selection || !loaded) return;
    const {name,version}=selection;
    const matches=list.filter(d=>d.name===name && d.schema.version===version);
    // A local selection names a stream. It never approves a peer's schema.
    if (matches.length===1) open(matches[0]);
    else error=matches.length
      ? "Several schemas have this name and version. Check the fingerprint before opening one."
      : "This database isn’t listed in this space. Reconnect and refresh the list.";
  }
  onMount(()=>{
    void initialLoad();
    const off=bridge.on(e=>{
      if(e.type==="changed" && !active && !setup && !busy) void load();
    });
    return ()=>{off(); if(active) void api.send("close",{handle:active.db.handle}).catch(()=>{});};
  });

  function create() {
    setup={descriptor:{name:"",schema:{ddl:blank,version:1,rules:[]}}};
    creating=true;
    error="";
  }

  async function selectFile() {
    const file=upload?.files?.[0];
    if (!file || !upload) return;
    upload.value="";
    // A sync notification can refresh the catalogue while the native picker
    // is open. Wait until that read releases busy before starting inspection.
    await catalogueRead;
    if (!upload) return;
    await run(async()=>{
      const {schema}=await api.send("inspect",{},file);
      setup={descriptor:{name:file.name.replace(/\.(sqlite3?|db)$/i,""),schema},file};
      creating=true;
    });
  }

  function start(descriptor:Descriptor, create=false, file?:File, sample?:string) {
    return run(async()=>{
      const db=await api.send("open",{name:descriptor.name,schema:descriptor.schema,create,seed:sample,import:!!file},file);
      setup=undefined;
      active={descriptor,db};
      edited=false;
      if (create) changed();
    });
  }
  function open(d:Descriptor) {
    if (isTrip(d.schema)) void start(d);
    else {
      setup={descriptor:d,review:true};
      creating=false;
      error="";
    }
  }
  function sample() {
    const d=list.find(d=>isTrip(d.schema));
    if(d) return open(d);
    let name="Trip planner", n=1;
    while(list.some(d=>d.name===name)) name="Trip planner "+ ++n;
    void start({name,schema:travel},true,undefined,seed);
  }
  function navigate(where:"leave"|"close",confirmed=false) {
    if (busy) return;
    if (edited && !confirmed) { discard=where; return; }
    discard=undefined;
    if (where==="close") { close(); return; }
    if (active) void api.send("close",{handle:active.db.handle}).catch(()=>{});
    active=undefined;
    setup=undefined;
    edited=false;
    error="";
    void load();
  }
</script>

<Modal title="App data" class={active?"studio open-studio":"studio"} {busy} onClose={()=>navigate("close")}>
  {#if discard}
    <div class="notice warning" role="alert">
      <p>Leave without saving this edit?</p>
      <div class="button-group">
        <Button class="small" onclick={()=>discard=undefined}>Keep editing</Button>
        <Button class="small danger" onclick={()=>navigate(discard!,true)}>Discard edit</Button>
      </div>
    </div>
  {/if}
  {#if error}<div class="notice error" role="alert">{error}</div>{/if}
  {#if active}
    {#key active.db.handle}
      <Workspace {api} descriptor={active.descriptor} opened={active.db} {status} {changed} {reader}
        bind:busy bind:edited back={()=>navigate("leave")} migrated={(next)=>{
          if(active) void api.send("close",{handle:active.db.handle}).catch(()=>{});
          edited=false;
          active=next;
          changed();
        }}/>
    {/key}
  {:else if setup}
    <Setup {api} {...setup} {busy} create={creating} bind:edited cancel={()=>navigate("leave")}
      submit={(d,file)=>start(d,creating,file)}/>
  {:else}
    <div class="scope inline"><LockKeyhole size={15}/><span>{space.confidentiality==="plaintext"?"Server-readable":"End-to-end encrypted"} in <bdi>{space.root?.name ?? "this space"}</bdi></span>{#if reader}<b>View only</b>{/if}</div>
    {#if !loaded && busy}<Spinner/>
    {:else}
      {#if !reader || list.some(d=>isTrip(d.schema))}
        <div class="feature">
          <img src={boat} alt=""/>
          <div>
            <span class="eyebrow inline"><Route size={15}/>SQLite example</span>
            <h3>Plan a trip together</h3>
            <p>Vote on stops, edit shared notes and see how two offline changes merge into one itinerary.</p>
            <Button class="primary" disabled={busy} onclick={sample}>
              {list.some(d=>isTrip(d.schema))?"Open trip planner":"Try trip planner"} <ArrowRight size={16}/>
            </Button>
          </div>
        </div>
      {/if}
      <div class="list-title inline">
        <h3>Databases</h3>
        <IconButton label="Refresh databases" onclick={load} disabled={busy}><RefreshCw size={15}/></IconButton>
        {#if !reader}
          <div class="inline">
            <input hidden type="file" bind:this={upload} onchange={selectFile} accept=".sqlite,.db,.sqlite3,application/vnd.sqlite3" aria-label="SQLite file"/>
            <Button class="small" disabled={busy} icon={FileUp} onclick={()=>upload?.click()}>Import SQLite</Button>
            <Button class="small" disabled={busy} icon={Plus} onclick={create}>New database</Button>
          </div>
        {/if}
      </div>
      {#if list.length}
        <div class="db-list">
          {#each list as d}
            <button class="inline db-row" onclick={()=>open(d)} disabled={busy}>
              <span class="db-icon"><Database size={18}/></span>
              <span><bdi>{d.name}</bdi><small>Schema v{d.schema.version} · {isTrip(d.schema)?"Trip planner":"Custom SQLite"}{#if list.some(other=>other!==d && other.name===d.name && other.schema.version===d.schema.version)} · {d.fingerprint}{/if}</small></span>
              <ChevronRight size={18}/>
            </button>
          {/each}
        </div>
      {:else}
        <p class="empty-state">{reader?"No databases have been shared here.":"Create your own tables and merge rules, or bring a local SQLite file."}</p>
      {/if}
      <div class="privacy-foot inline"><ShieldCheck size={16}/>SQL runs in this browser. {space.confidentiality==="plaintext"?"Your host can read synced changes and the schema you approve.":"Changes and the schema you approve are encrypted before syncing."}</div>
    {/if}
  {/if}
</Modal>

<style>
  :global(.modal.studio){width:min(760px,calc(100vw - 26px));max-width:100%;max-height:92dvh;scrollbar-gutter:stable}
  :global(.modal.open-studio){width:min(1080px,calc(100vw - 32px))}
  :global(.modal.studio .modal-inner){gap:16px}
  :global(.modal.open-studio .modal-head h2){font-size:16px;color:var(--muted);font-weight:620}
  .scope,.privacy-foot{color:var(--muted);line-height:1.5;gap:7px;font-size:12.5px;overflow-wrap:anywhere}
  .scope{margin-top:-10px}
  .scope bdi{font-weight:600;color:var(--ink)}
  .scope b{margin-left:auto}
  .privacy-foot{font-size:12px;padding-top:2px}
  .privacy-foot :global(svg),.scope :global(svg){color:var(--green)}
  .feature{display:grid;grid-template-columns:40% 1fr;border:1px solid var(--line);border-radius:16px;overflow:hidden;background:#f5f8fd}
  .feature img{object-fit:cover;object-position:50% 58%;height:100%;width:100%;min-height:0;max-height:250px}
  .feature>div{padding:24px;align-self:center}
  .feature h3{font-size:24px;margin:9px 0}
  .feature p{margin-bottom:16px;line-height:1.5}
  .eyebrow{font-size:12px;color:var(--blue);font-weight:630}
  .list-title{margin-top:3px;gap:4px;flex-wrap:wrap}
  .list-title>div{margin-left:auto;gap:6px}
  .list-title input[hidden]{display:none}
  .db-list{border:1px solid var(--line);border-radius:12px;overflow:hidden;max-height:270px;overflow-y:auto}
  .db-row{padding:12px 14px;gap:12px;width:100%;border-radius:0}
  .db-row+.db-row{border-top:1px solid var(--line)}
  .db-row:hover{background:#f7f9fd}
  .db-row span:nth-child(2){min-width:0;flex:1}
  .db-row bdi,.db-row small{display:block;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}
  .db-row bdi{font-weight:600}
  .db-row small{color:var(--muted)}
  .db-icon{color:var(--blue);background:var(--selected);padding:8px;border-radius:10px}
  .empty-state{padding:20px;border:1px dashed #ccd6e6;border-radius:12px;text-align:center}
  .notice.warning{display:grid;gap:8px;background:#fff7e2}
  @media(max-width:600px){
    :global(.modal.studio){width:100%;max-height:100dvh;max-width:100%;height:100dvh;border-radius:0;scrollbar-gutter:auto}
    :global(.modal.studio .modal-inner){padding:15px;gap:14px}
    .feature{grid-template-columns:1fr}
    .feature img{height:126px;object-position:50% 61%}
    .feature>div{padding:16px}
    .feature h3{font-size:21px}
    .list-title>div{width:100%;margin-left:0}
    .list-title :global(.small){flex:1}
  }
</style>
