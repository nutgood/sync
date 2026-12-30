<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { ArrowLeft, Braces, CheckCheck, CircleAlert, CloudAlert, CloudOff, Download, GitMerge, HardDriveDownload, History, LockKeyhole, RefreshCw, Route, SquareTerminal, Table2 } from "@lucide/svelte";
  import { message } from "../bridge";
  import { saveBlob } from "../common";
  import type { SyncStatus } from "../types";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { type Active, type Changes, type Client, type Descriptor, type Opened, type Snapshot, type Param, type Query, preview } from "./api";
  import { isTrip, tripQuery } from "./sample";
  import SchemaView from "./SchemaView.svelte";
  import OfflineStatus from "./OfflineStatus.svelte";
  import DataGrid from "./DataGrid.svelte";
  import Conflicts from "./Conflicts.svelte";
  import PrivateDrafts from "./PrivateDrafts.svelte";
  import Planner from "./Planner.svelte";
  import Tables from "./Tables.svelte";
  import Migration from "./Migration.svelte";
  import MergeLab from "./MergeLab.svelte";
  import Timeline from "./Timeline.svelte";

  let { api, descriptor, opened, status, reader, busy=$bindable(), edited=$bindable(), back, changed, migrated }: {
    api:Client; descriptor: Descriptor; opened: Opened; status: SyncStatus|null; reader:boolean;
    busy:boolean; edited:boolean; back:()=>void; changed:()=>void; migrated:(next:Active)=>void;
  } = $props();

  const start=untrack(()=>opened);
  const handle=start.handle;
  const trip=untrack(()=>isTrip(descriptor.schema));
  const tabs=[
    ...(trip?[{name:"Planner", icon:Route}] as const:[]),
    {name:"Tables", icon:Table2}, {name:"SQL",icon:SquareTerminal},
    {name:"Schema",icon:Braces}, ...(trip&&!untrack(()=>reader)?[{name:"Try a merge",icon:GitMerge}] as const:[]),
    {name:"History",icon:History}, {name:"Conflicts",icon:CircleAlert},
  ] as const;
  type Page=typeof tabs[number]["name"];
  let tab=$state<Page>(trip?"Planner":"Tables");
  let snapshot=$state.raw<Snapshot>(start);
  let revision=$state(0);
  let historyRevision=$state(0);
  let historyNeedsRetry=$state(false);
  let error=$state("");
  let recent=$state(start.recovered?"This database already had data. Opened the existing copy without importing or overwriting anything.":"");
  let listed=$state(start.listed??true);
  let confirming=$state(false);
  const updateRequired=$derived(status?.updateRequired.includes(api.space));
  const readOnly=$derived(reader||!!updateRequired||snapshot.needsPublication);
  let migrating=$state(false);
  let query=$state(trip?tripQuery:preview(start.tables[0]));
  let result=$state.raw<Query>();
  let waiting=$state(false);
  let leaving=$state<Page>();
  let refreshNeeded=false;
  let refreshing=$state(false);
  let savingOffline=$state("");
  let showOffline=$state(false);
  const pin=$derived(snapshot.pin);
  const pinIssue=$derived(!!pin && pin.state!=="ready" && pin.state!=="refreshing");
  const offline=$derived(status?.online===false);
  const issues=$derived(snapshot.conflictCount+snapshot.rejectedCount+snapshot.blockedCount);

  function update(s:Snapshot,manual=false) {
    // A status refresh replaces the snapshot even when the verified log
    // hasn't changed. Retry failed reads, but leave a healthy list alone.
    if(manual || historyNeedsRetry || s.historyCount!==snapshot.historyCount || s.rejectedCount!==snapshot.rejectedCount ||
        s.generation!==snapshot.generation || s.floor!==snapshot.floor) historyRevision++;
    if(s.transactions!==snapshot.transactions || s.through!==snapshot.through || s.conflictCount!==snapshot.conflictCount) revision++;
    if(s.generation!==snapshot.generation || s.needsPublication!==snapshot.needsPublication) {
      confirming=false;
      revision++;
    }
    if (s.listed!==undefined) listed=s.listed;
    snapshot=s;
  }
  async function act<T>(f:()=>Promise<T>):Promise<T|undefined> {
    if(busy) return;
    busy=true;
    error="";
    recent="";
    showOffline=false;
    try { return await f(); } catch(e) {error=message(e); return;}
    finally {busy=false;}
  }
  function keepOffline(offline:boolean) {
    void act(async()=>{
      savingOffline=offline?"Saving database for offline use…":"Removing offline copy…";
      try {
        update(await api.send("pin",{handle,offline}));
        showOffline=offline;
        if(!offline) recent="Offline copy removed. Your database stays in App data.";
        changed();
        refreshNeeded=true;
      } finally {savingOffline="";}
    });
  }
  async function refresh(manual=false) {
    if(edited || busy || refreshing) {refreshNeeded=true;return;}
    refreshing=true;
    if(manual) error="";
    // The worker orders SQL commands. Keep pin actions clickable while a
    // refresh is pending, and never replace a newer command's snapshot
    // with a delayed reply to that earlier refresh.
    const before=snapshot;
    try{
      const s=await api.send("refresh",{handle});
      if(snapshot!==before) {refreshNeeded=true;return;}
      if(edited || busy){waiting=true;return;}
      update(s,manual);
      waiting=false;
    }catch(e){if(snapshot===before) error=message(e);}
    finally {refreshing=false;}
  }
  onMount(()=>{
    const unsubscribe=api.bridge.on(e=>{
      if(e.type==="changed" || (e.type==="status" && e.status.pending===0 && snapshot.pending)) refreshNeeded=true;
    });
    const id=setInterval(()=>{
      if(edited){ if(refreshNeeded)waiting=true; return; }
      if(!busy && !refreshing && (refreshNeeded || waiting || snapshot.pending && !offline)){
        refreshNeeded=false;
        void refresh();
      }
    },650);
    refreshNeeded=true;
    return ()=>{unsubscribe();clearInterval(id);};
  });

  async function run(sql:string,params?:Param[]) {
    return act(async()=>{
      const response=await api.send("run",{handle,sql,params});
      update(response.state);
      if(response.query.writable){changed();refreshNeeded=true;}
      return response.query;
    });
  }
  async function execute() {
    result=undefined;
    const before=snapshot.transactions;
    const output=await run(query);
    if(output) {
      result=output;
      if(output.writable) recent=snapshot.transactions!==before?"Transaction saved on this device.":"No rows changed.";
    }
  }
  function sqlFor(sql:string) {
    tab="SQL"; query=sql; error=""; recent="";result=undefined;
  }
  function switchTo(page:Page,discard=false) {
    if(page===tab || busy) return;
    if(edited && !discard) {leaving=page;return;}
    migrating=false;edited=false;leaving=undefined;tab=page;error="";recent="";
    showOffline=false;
  }
  function resolve(index:number,revision?:string) {
    void act(async()=>{
      const updated=await api.send("resolve",{handle,index,revision,guard:snapshot.conflicts[index].guard});
      update(updated);
      recent="Saved your resolution.";
      changed();
    });
  }
  function adjust(index:number,values:Changes) {
    void act(async()=>{
      const item=snapshot.conflicts[index];
      const updated=await api.send("adjust",{handle,index,values,guard:item.guard});
      edited=false;
      update(updated);
      recent=item.kind==="insert"?"Moved the current row to its new key.":"Row repaired and returned to the table.";
      changed();
      refreshNeeded=true;
    });
  }
  function recover(index:number){
    const rejected=snapshot.rejected[index];
    void act(async()=>{
      const bytes=await api.send("recover",{handle,index,id:rejected.id});
      saveBlob(bytes,"sqlite-change-"+rejected.seq+".cbor");
      recent="Exported the unencrypted change for local recovery.";
    });
  }
  function publish() {
    void act(async()=>{
      const s=await api.send("publish",{handle,rows:snapshot.needsPublication,generation:snapshot.generation});
      update(s);
      recent=s.needsPublication?"Rows shared. Review the next earlier copy before sharing it.":"Current members can now find this database.";
      confirming=false;
      changed();
      refreshNeeded=true;
    });
  }
  function download(through?:number,written=false) {
    void act(async()=>{
      const body=await api.send("export",{handle,through,written});
      const file=descriptor.name.replace(/[^\p{Letter}\p{Number}_. -]+/gu,"_").slice(0,100);
      saveBlob(body,file+(through===undefined?"":"-"+through+(written?"-device":""))+".sqlite");
      recent="Exported the visible data as a local, unencrypted SQLite file.";
    });
  }
</script>
<div class="bar">
  <IconButton label="All databases" onclick={back} disabled={busy}><ArrowLeft size={20}/></IconButton>
  <div class="db-name">
    <h3><bdi>{descriptor.name}</bdi></h3>
    <span>{snapshot.rows.toLocaleString()} {snapshot.rows===1?"row":"rows"} · {snapshot.transactions.toLocaleString()} {snapshot.transactions===1?"transaction":"transactions"} · v{descriptor.schema.version}</span>
  </div>
  <div class="actions inline">
    <span class={["status inline",{offline:updateRequired||offline||snapshot.blockedCount>0}]}>
      {#if updateRequired}<CircleAlert size={15}/>Update Drive to resume sync
      {:else if offline}<CloudOff size={15}/>Offline
      {:else if snapshot.blockedCount}<CircleAlert size={15}/>Private drafts
      {:else if snapshot.pending}<LockKeyhole size={14}/>{snapshot.pending} pending
      {:else if reader}<LockKeyhole size={14}/>View only
      {:else}<CheckCheck size={17}/>Synced{/if}
    </span>
    <IconButton label={pin?"Remove offline database":"Keep database offline"}
      class={["keep",{saved:!!pin,issue:pinIssue}]} disabled={busy||edited} onclick={()=>keepOffline(!pin)}>
      {#if savingOffline || pin?.state==="refreshing"}<Spinner size={17}/>
      {:else if pinIssue}<CloudAlert size={18}/>
      {:else}<HardDriveDownload size={18}/>{/if}
    </IconButton>
    <IconButton label="Refresh database" disabled={busy||edited||refreshing} onclick={()=>refresh(true)}><RefreshCw size={16} class={refreshing?"spin":""}/></IconButton>
    <Button icon={Download} class="small" title="Save visible rows as an unencrypted SQLite file" disabled={busy||edited} onclick={()=>download()}>Export SQLite</Button>
  </div>
</div>
<div class="tabs" role="group" aria-label="Database views">
  {#each tabs as item}
    <button class={["inline",{warning:item.name==="Conflicts" && issues>0}]} aria-pressed={tab===item.name}
      disabled={busy||(readOnly&&item.name==="Try a merge")} onclick={()=>switchTo(item.name)}>
      <item.icon size={16}/>{item.name}{#if item.name==="Conflicts" && issues}<b>{issues}</b>{/if}
    </button>
  {/each}
</div>
{#if leaving}
  <div class="notice inline">Leave without saving your edit?
    <Button class="small" onclick={()=>leaving=undefined}>Keep editing</Button>
    <Button class="small danger" onclick={()=>switchTo(leaving!,true)}>Discard</Button>
  </div>
{/if}
{#if snapshot.mayAwaitPublication}
  <div class="notice">This database has no visible transactions. If it existed before sharing changed, an earlier member can publish their copy. Any new rows you add will merge with it.</div>
{/if}
{#if snapshot.needsPublication || (!listed && !reader)}
  <div class="notice publication">
    {#if snapshot.needsPublication}
      <div>
        <strong>New members joined without history</strong>
        <p>This earlier copy is read-only. {reader?"An editor can share the current rows.":"Share the visible rows and schema with everyone in this space to keep editing. Deleted data and other conflict choices stay in the earlier copy."}</p>
        {#if snapshot.newerCopies}
          <p><strong>Newer edits are waiting.</strong> Sharing these rows will merge them with the newer data. Different rows with the same key will appear in Conflicts.</p>
        {/if}
      </div>
    {:else}
      <div><strong>This database isn’t listed for current members</strong>
        <p>Publish its schema and merge rules so everyone in this space can find it.</p></div>
    {/if}
    {#if !reader}
      <div class="inline">
        {#if confirming}
          <Button class="small" disabled={busy} onclick={()=>confirming=false}>Cancel</Button>
          <Button class="small primary" disabled={busy||edited} onclick={publish}>Confirm sharing</Button>
        {:else}
          <Button class="small" disabled={busy||edited} onclick={()=>confirming=true}>{snapshot.needsPublication?"Share current rows":"Publish schema"}</Button>
        {/if}
      </div>
    {/if}
  </div>
{/if}
{#if snapshot.blockedCount && tab!=="Conflicts"}
  <div class="notice inline">Sharing changed. {snapshot.blockedCount} {snapshot.blockedCount===1?"private draft is":"private drafts are"} saved only on this device.
    <Button class="small" onclick={()=>switchTo("Conflicts")}>Review drafts</Button>
  </div>
{/if}
{#if snapshot.rejectedCount && tab!=="Conflicts"}
  <div class="notice inline">Skipped {snapshot.rejectedCount} {snapshot.rejectedCount===1?"transaction":"transactions"} during sync.
    <Button class="small" onclick={()=>switchTo("Conflicts")}>Review changes</Button>
  </div>
{/if}
{#if error}<div class="notice error" role="alert">{error}</div>{/if}
{#if recent}<div class="notice success" role="status">{recent}</div>{/if}
{#if savingOffline}
  <div class="notice inline" role="status"><Spinner size={16}/>{savingOffline}</div>
{:else if pin && tab!=="Schema" && (showOffline || pin.state!=="ready")}
  <div class={["notice","tools","pin-state",{issue:pinIssue}]} role="status">
    <OfflineStatus {pin}/>
    {#if pinIssue}
      <Button class="small" disabled={busy||edited} onclick={()=>keepOffline(true)}>Retry offline copy</Button>
    {/if}
  </div>
{/if}
{#if edited}
  <!-- Size the note for either message, including wrapped text on small screens.
       A refresh can arrive between pressing a row action and releasing it. -->
  <p class="edit-status" role="status">
    <span aria-hidden={waiting}>Updates pause in this view while you edit.</span>
    <span aria-hidden={!waiting}>A refresh is waiting. Save or cancel to update this view.</span>
  </p>
{/if}
<div class="surface">
  {#if tab==="Planner"}
    <Planner {api} {handle} {revision} {run} {busy} reader={readOnly} bind:edited/>
  {:else if tab==="Tables"}
    <Tables {api} {handle} {revision} {run} {busy} reader={readOnly} tables={start.tables} {sqlFor} bind:edited/>
  {:else if tab==="Schema" && migrating}
    <Migration {api} {descriptor} opened={start} bind:busy cancel={()=>{edited=false;migrating=false;}} done={migrated}/>
  {:else if tab==="Schema"}
    <section class="tools offline-copy" aria-label="Offline copy">
      <div>
        <h3>Offline copy</h3>
        <p>Keep this version and its schema in this browser. Files and databases share the storage limit in Offline files.</p>
      </div>
      {#if pin}<OfflineStatus {pin}/>{/if}
      <div class="inline">
        {#if pinIssue}<Button class="small" disabled={busy} onclick={()=>keepOffline(true)}>Retry offline copy</Button>{/if}
        <Button class="small" disabled={busy} onclick={()=>keepOffline(!pin)}>{pin?"Remove copy":"Keep offline"}</Button>
      </div>
    </section>
    {#if !readOnly}
      <div class="tools migrate">
        <div><h3>Schema v{descriptor.schema.version}</h3><p>Copy these rows to a new schema while keeping this version available.</p></div>
        <!-- Opening a draft is local. A refresh that starts during the click
             must leave the button enabled. Its reply will see edited above. -->
        <Button class="small" icon={Braces} disabled={busy} onclick={()=>{edited=true;migrating=true;}}>New schema version</Button>
      </div>
    {/if}
    <SchemaView schema={descriptor.schema} tables={start.tables}/>
    {#if snapshot.floor>0}
      <div class="tools previous">
        <div><h3>Earlier history</h3><p>Export the rows this device can read at the last sharing boundary.</p></div>
        <Button class="small" disabled={busy} icon={Download} onclick={()=>download(snapshot.floor)}>Export earlier copy</Button>
      </div>
    {/if}
  {:else if tab==="History"}
    <Timeline {api} {handle} {busy} {download} revision={historyRevision}
      bind:retryNeeded={historyNeedsRetry} retry={()=>historyRevision++}
      initial={trip?tripQuery:preview(start.tables[0])} tables={start.tables} count={snapshot.historyCount} pending={snapshot.pending}/>
  {:else if tab==="Conflicts"}
    {#if snapshot.blockedCount}
      {#key snapshot.blocked[0].id}
        <PrivateDrafts {api} {handle} {busy} drafts={snapshot.blocked} total={snapshot.blockedCount} tables={start.tables}/>
      {/key}
    {/if}
    <Conflicts {snapshot} {resolve} {adjust} {recover} reader={readOnly} {busy} tables={start.tables} bind:edited/>
  {:else if tab==="Try a merge"}
    <MergeLab {api} {descriptor} {handle} {busy} {act} onMerge={(s)=>{update(s);changed();refreshNeeded=true;}} onResolve={()=>switchTo("Conflicts")}/>
  {:else}
    <div class="console">
      <div class="tools">
        <div>
          <h3>SQL console</h3>
          <p>{readOnly?"Run a read-only query on this device.":"Run one or more statements in a single local transaction."}</p>
        </div>
        <Button icon={SquareTerminal} class="primary" disabled={busy||!query.trim()} onclick={execute}>Run SQL</Button>
      </div>
      <textarea spellcheck="false" autocapitalize="none" aria-label="SQL editor" bind:value={query} rows="6"
        onkeydown={e=>{if((e.ctrlKey||e.metaKey)&&e.key==="Enter"){e.preventDefault();void execute();}}}></textarea>
      <div class="shortcuts">
        {#each start.tables as t}<button onclick={()=>sqlFor(preview(t))}><Table2 size={14}/> {t.name}</button>{/each}
        <span>Ctrl / ⌘ + Enter to run</span>
      </div>
      {#if result?.columns.length}
        <DataGrid data={result}/>
      {:else if !result}
        <p class="query-help">Results appear here. Table definitions and merge rules are under Schema.</p>
      {/if}
    </div>
  {/if}
</div>
<style>
  .bar,.tools,.shortcuts{display:flex;align-items:center;gap:10px}
  .bar{margin-top:-5px;flex-wrap:wrap}
  .bar>:global(.icon-button){margin-left:-5px}
  .db-name{flex:1;min-width:120px}
  .db-name h3{font-size:23px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}
  .db-name span,.shortcuts span{font-size:12px;color:var(--muted)}
  .actions{gap:6px;flex-wrap:wrap;margin-left:auto}
  .actions :global(.keep.saved){color:var(--green);background:#edf9f3}
  .actions :global(.keep.issue),.pin-state.issue{background:#fff5e5;color:#865012}
  .offline-copy,.pin-state{flex-wrap:wrap;gap:12px 20px}
  .offline-copy{padding:15px 17px;border:1px solid var(--line);background:#f6f8fd;border-radius:12px;margin-bottom:18px}
  .offline-copy>div:first-child{flex:1 1 245px}
  .offline-copy .inline{flex-wrap:wrap}
  .status{gap:5px;color:var(--green);font-size:12px;font-weight:600;padding:5px 10px;border-radius:12px;background:#edf9f3}
  .status.offline{background:#fff3e1;color:#875207}
  .tabs{display:flex;gap:9px;overflow-x:auto;border-bottom:1px solid var(--line);min-width:0;scrollbar-width:thin}
  .tabs button{color:var(--muted);padding:9px 9px 12px;gap:6px;font-weight:570;font-size:13px;border-radius:0;border-bottom:2px solid transparent;white-space:nowrap;flex:none}
  .tabs button:hover,.tabs button[aria-pressed=true]{color:var(--blue);border-color:var(--blue)}
  .tabs button.warning{color:#ac5c00}
  .tabs b{padding:0 6px;border-radius:9px;background:#fff0d6}
  .notice.inline{flex-wrap:wrap}
  .publication,.previous{display:flex;align-items:center;gap:12px;flex-wrap:wrap}
  .publication div:first-child{flex:1;min-width:min(290px,100%)}
  .publication p{font-size:13px;margin-top:4px}
  .publication .inline{gap:6px;flex-wrap:wrap}
  .previous{margin:18px 0 4px}
  .migrate{margin-bottom:16px;flex-wrap:wrap}
  .edit-status{display:grid;color:var(--muted);font-size:12px}
  .edit-status span{grid-area:1/1}
  .edit-status span:last-child{color:#8a6329}
  .edit-status [aria-hidden=true]{visibility:hidden}
  .surface{min-width:0;min-height:290px}
  .console{display:grid;gap:12px;min-width:0;grid-template-columns:1fr}
  .tools{justify-content:space-between}
  .tools p{font-size:12px;margin-top:4px}
  .console textarea{background:#16233b;border:1px solid #172740;color:#ecf4ff;padding:17px 20px;line-height:1.65;font:14px/1.7 ui-monospace,monospace;tab-size:2;min-height:130px;max-height:43dvh}
  .shortcuts{flex-wrap:wrap;gap:6px;min-width:0}
  .shortcuts button{font-size:12px;padding:5px 9px;background:var(--hover);color:var(--blue);overflow-wrap:anywhere}
  .shortcuts span{margin-left:auto}
  .query-help{padding:24px 10px;text-align:center;background:#fafbfd;border-radius:10px}
  @media(max-width:670px){
    .db-name h3{font-size:20px}.db-name{flex-basis:calc(100% - 60px)}
    .bar{gap:6px}.bar .actions{margin:0;width:100%}.status{margin-right:auto}
    .tabs{gap:3px;flex-wrap:wrap}.tabs button{font-size:12px;padding:6px 7px}
    .shortcuts span{display:none}.tools:not(.offline-copy) p{display:none}
  }
  @media(max-width:390px){
    .actions{gap:3px}
    .status{padding:5px 7px}
    .actions :global(.button svg){display:none}
  }
</style>
