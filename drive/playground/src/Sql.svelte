<script lang="ts">
  import { Database, Laptop, Smartphone, Play, ChevronRight, Check, ArrowDownToLine, Waypoints, Unplug, GitMerge, History, Terminal } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import { type Command, type Grid as Rows, brief, bytes } from "./model";
  import { download,encode } from "./save";
  import {walk,walkEdits} from "./walk";
  import Grid from "./Grid.svelte";
  let {lab,active}:{lab:Lab;active:boolean}=$props();

  interface Choice{device:string;value:unknown}
  interface Conflict{token:string;kind:string;table:string;key:unknown[];column?:string;options?:Choice[];reason?:string;values?:unknown[]}
  interface Replica{
    name:string;status:{seq:number;transactions:number;pending:number;rows:number;conflicts:number;rejected:number;blocked:number};
    tables:string[];view?:Rows;result?:Rows;viewError?:string;conflicts:Conflict[];
  }
  interface Change{seq:number;device:string;bytes:number;authored:boolean;changes?:Record<string,number>}
  interface Rule{table:string;column:string;merge:string}
  const sampleDDL="CREATE TABLE tracks (\n  id TEXT PRIMARY KEY, title TEXT NOT NULL,\n  plays INTEGER NOT NULL, tags TEXT NOT NULL, notes TEXT NOT NULL\n) STRICT;";
  const sampleSeed="INSERT INTO tracks VALUES ('mix','Low Water',8,'[\"folk\"]','Waves.');";
  const example=(side:number)=>side===0
    ? "UPDATE tracks SET plays = plays + 2,\n  tags = '[\"folk\",\"live\"]', title = 'Low Water (live)',\n  notes = 'Dawn. ' || notes WHERE id = 'mix';"
    : "UPDATE tracks SET plays = plays + 3,\n  tags = '[\"coast\",\"folk\"]', title = 'Low Water (edit)',\n  notes = notes || ' Take 2.' WHERE id = 'mix';";
  let name=$state("recordings");
  let ddl=$state(sampleDDL);
  let seed=$state(sampleSeed);
  let view=$state("SELECT title, plays, tags, notes FROM tracks ORDER BY id");
  let rules=$state<Rule[]>(["counter","set","text"].map((merge,i)=>({merge,table:"tracks",column:["plays","tags","notes"][i]})));
  let scripts=$state([example(0),example(1)]);
  let replicas=$state.raw<Replica[]>([]);
  let previous=$state.raw<Replica[]>([]);
  let history=$state.raw<Change[]>([]);
  let past=$state.raw<{seq:number;result:Rows;author:boolean}>();
  let image=$state<File>();
  let schemaOpen=$state(false);
  let initialized=$derived(replicas.length===2);
  let sample=$derived(ddl===sampleDDL&&!image);
  let conflict=$derived(replicas[0]?.conflicts??[]);
  let same=$derived(!!replicas[0]?.view&&JSON.stringify(replicas[0]?.view)===JSON.stringify(replicas[1]?.view));
  let pending=$derived(replicas.reduce((n,r)=>n+r.status.pending,0));
  let peers=$derived(lab.current!.devices.slice(0,2));
  let bird=$derived(ddl===walk.schema.ddl&&!image);
  function birdExample(){
    name=walk.name;
    ddl=walk.schema.ddl;
    rules=walk.schema.rules.map(r=>({...r}));
    view=walk.view;
    seed=walk.seed;
    scripts=walkEdits();
    image=undefined;
  }
  const fresh=()=>[0,1].map(device=>({op:"sql-refresh",device,view}));
  function show(v:unknown[]){
    previous=replicas;
    replicas=v.slice(-2) as Replica[];
    history=[];past=undefined;
  }
  async function setup(){
    if(!name.trim()){lab.error="Name your database.";return}
    if(image&&image.size>8*1024*1024){lab.error="Pick a SQLite file up to 8 MiB.";return}
    const db={name,schema:{version:1,ddl,rules:rules.map(rule=>({...rule}))}};
    const file=image,initial=seed,refresh=fresh();
    const label="Open "+db.name+" on both devices";
    const base64=file?await lab.prepare(label,()=>encode(file)):undefined;
    if(file&&base64===undefined)return;
    const v=await lab.run(label,[
      {op:"sql-open",...db,seed:initial,base64},...lab.reconcile(),{op:"sql-open",...db,device:1},...refresh
    ]);
    if(v){show(v);previous=[];schemaOpen=false}
  }
  function write(device:number):Command{return {op:"sql-run",device,sql:scripts[device],view}}
  async function edit(i:number){
    const v=await lab.one("Run SQL on "+peers[i].label,write(i),false);
    if(v){
      previous=replicas;
      replicas=replicas.with(i,v as unknown as Replica);
      history=[];past=undefined;
    }
  }
  // The Guide and other experiments hide this page without unmounting it.
  // Finish the refresh there, but save the error for the SQL page.
  let deferred=$state<{session:number;message:string}>();
  $effect(()=>{
    if(!deferred||!active)return;
    if(deferred.session===lab.session)lab.error=deferred.message;
    deferred=undefined;
  });
  // The devices commit separately. A later failure cannot undo the
  // first edit, or a choice saved just before losing the connection.
  async function apply(title:string,commands:Command[],animate=true){
    const session=lab.session;
    const v=await lab.run(title,commands,animate);
    if(v||!lab.error||session!==lab.session)return v;
    const completed=lab.activeRun.checkpoints.length;
    const failed=commands[completed];
    let help="";
    if(failed?.op==="sql-run"&&failed.device===1){
      help="The laptop saved its edit. Fix the phone’s SQL and choose “Run on Phone” to avoid repeating the laptop edit. ";
    }else if(commands.slice(0,completed).some(c=>c.op==="sql-resolve")){
      help="The laptop saved your choice. Choose “Reconnect & merge” when the server is back. ";
    }
    const error=help+lab.error;
    const local=await lab.run("Check both local databases",fresh(),false);
    if(session!==lab.session)return;
    if(local)show(local);
    const message=local?error:error+" Could not refresh the results. "+lab.error;
    lab.last="";
    if(active)lab.error=message;
    else{
      deferred={session,message};
      lab.error="";
    }
  }
  async function both(){
    const v=await apply("Edit both databases offline",[...lab.connections(false),write(0),write(1)],false);
    if(v){show(v);lab.pane="clients"}
  }
  async function merge(resolve?:Command){
    const v=await apply(resolve?"Resolve and publish":"Merge both replicas",[
      ...lab.connections(true),...(resolve?[resolve]:[]),...lab.reconcile(),...fresh()
    ]);
    if(v){show(v);lab.selectedTable="log";lab.focusKey=lab.current!.tables.log.rows.at(-1)?.key??"";lab.dbView="map";lab.pane="database"}
  }
  async function refresh(){
    const v=await lab.run("Refresh local projections",fresh(),false);
    if(v)show(v);
  }
  async function changes(){
    const v=await lab.one("Read SQLite history",{op:"sql-history"},false);
    if(v){history=v.history as Change[];past=undefined}
  }
  async function at(seq:number,author=false){
    const v=await lab.one("Query revision "+seq,{op:"sql-at",seq,author,sql:view},false);
    if(v)past={seq,author,result:v.result as Rows};
  }
  async function exportDb(device:number){
    const v=await lab.one("Export local SQLite",{op:"sql-export",device},false);
    if(v)download(replicas[device].name+".sqlite",v.base64,"application/vnd.sqlite3");
  }
  function deviceName(id:string){
    return peers.find(d=>d.id===id)?.label??brief(id);
  }
</script>

<div class="stack">
  <div class="row">
    <Database size={17}/><h3>{initialized?replicas[0].name:"Two databases, one library"}</h3>
    {#if initialized}
      {#if same&&!pending}<span class="badge"><Check size={12}/>Same query result</span>
      {:else if pending}<span class="badge warn">{pending} local {pending===1?"transaction":"transactions"} pending</span>
      {:else}<span class="badge gray">Check the local results</span>{/if}
    {/if}
    <div class="spacer"></div>
    {#if !initialized&&sample}<button class="btn compact" onclick={birdExample}>Bird count</button>{/if}
    <button class="btn compact" aria-expanded={schemaOpen} onclick={()=>schemaOpen=!schemaOpen}>{schemaOpen?"Hide schema":"Schema & merge rules"}</button>
    {#if !initialized||schemaOpen}<button class="btn primary" disabled={!lab.current?.up||peers.some(d=>!d.online)} onclick={setup}>Open on both devices<ChevronRight size={14}/></button>{/if}
  </div>
  {#if !initialized}
    <p class="captioned">{bird?"The walk starts with eight birds. Count two gulls on the laptop and three ducks on the phone.":"Open a sample database or define your own."} Each device runs SQL on its own copy. Sync sends encrypted changes to Studio.</p>
    {#if sample||bird}
    <div class="rules">
      {#each [[bird?"birds":"plays","Counter","Add both increments"],["tags","Set","Keep concurrent additions"],["notes","Text","Merge character edits"],[bird?"place":"title","Register","Preserve both choices"]] as [column,policy,help]}
        <div><code>{column}</code><strong>{policy}</strong><span>{help}</span></div>
      {/each}
    </div>
    {/if}
    {#if !lab.current?.up||peers.some(d=>!d.online)}<p class="tip warn">Switch on the server and both devices for initial setup.</p>{/if}
  {/if}

  {#if schemaOpen}
    <section class="boxed stack">
      <div class="row bottom">
        <label class="control grow"><span>Database name</span><input bind:value={name} maxlength="120"/></label>
        <button class="btn" onclick={()=>{name="custom";ddl="CREATE TABLE items (id INTEGER PRIMARY KEY, value TEXT);";rules=[];seed="INSERT INTO items VALUES (1,'Hello');";view="SELECT * FROM items";scripts=["UPDATE items SET value='Laptop' WHERE id=1;","UPDATE items SET value='Phone' WHERE id=1;"]}}>Custom template</button>
      </div>
      <div class="split">
        <label class="control"><span>Local DDL on both devices</span><textarea class="editor" spellcheck="false" rows={5} bind:value={ddl}></textarea></label>
        <label class="control"><span>Initial data for a new database</span><textarea class="editor" spellcheck="false" rows={5} disabled={!!image} bind:value={seed}></textarea></label>
      </div>
      <div class="row"><strong>Merge rules</strong><span class="hint">Unlisted non-key columns keep concurrent alternatives.</span><button class="text-btn" onclick={()=>rules.push({table:"",column:"",merge:"counter"})}>Add rule</button></div>
      {#each rules as rule,i}
        <div class="row small">
          <input class="grow" placeholder="Table" aria-label={"Rule "+(i+1)+" table"} bind:value={rule.table}/>
          <input class="grow" placeholder="Column" aria-label={"Rule "+(i+1)+" column"} bind:value={rule.column}/>
          <select aria-label={"Rule "+(i+1)+" type"} bind:value={rule.merge}>{#each ["counter","set","text","register"] as m}<option value={m}>{m}</option>{/each}</select>
          <button class="text-btn" onclick={()=>rules.splice(i,1)}>Remove</button>
        </div>
      {/each}
      <label class="control"><span>Optional SQLite image matching the schema, up to 8 MiB</span><input type="file" accept=".sqlite,.db,.sqlite3" onchange={e=>image=e.currentTarget.files?.[0]}/></label>
      <label class="control"><span>Result query</span><input bind:value={view}/></label>
      <p class="hint">Use a new name for a different schema. Opening an existing database leaves its data in place. Files and queries stay in this tab.</p>
    </section>
  {/if}

  {#if initialized}
    <div class="row">
      <button class="btn" onclick={both}><Unplug size={15}/>Run both offline</button>
      <button class="btn primary" onclick={()=>merge()} disabled={!lab.current?.up}><GitMerge size={15}/>Reconnect & merge</button>
      <button class="btn quiet" onclick={changes}><History size={15}/>History</button>
      {#if bird}<p class="hint">Both counts start at eight. The app keeps the two place names until you choose one.</p>{:else if sample}<p class="hint">The sample adds 2 and 3 plays. Sync keeps both title edits until you choose one.</p>{/if}
    </div>
    <div class="split">
      {#each replicas as r,i}
        <section class="boxed stack">
          <div class="row">{#if i===0}<Laptop size={16}/>{:else}<Smartphone size={16}/>{/if}<h3>{peers[i].label}</h3>
            <span class="muted">Through #{r.status.seq} · {r.status.transactions} tx</span>
            <div class="spacer"></div>
            <button class="icon" aria-label={"Export "+peers[i].label+" database"} title="Download a plaintext SQLite image" onclick={()=>exportDb(i)}><ArrowDownToLine size={16}/></button>
          </div>
          {#if r.view}<Grid data={r.view} previous={previous[i]?.view}/>{:else if r.viewError}<div class="tip invalid">{r.viewError}</div>{/if}
          <textarea class="editor" rows="4" spellcheck="false" aria-label={peers[i].label+" SQL"} bind:value={scripts[i]}></textarea>
          <div class="row">
            <button class="btn compact" onclick={()=>edit(i)}><Play size={13}/>Run on {peers[i].label}</button>
            <span class="muted">{r.status.rows} {r.status.rows===1?"row":"rows"} · {r.status.pending} pending · {r.status.conflicts} {r.status.conflicts===1?"conflict":"conflicts"}</span>
          </div>
          {#if r.result?.columns.length}<Grid data={r.result}/>{/if}
          {#if r.status.blocked||r.status.rejected}<p class="tip warn">{r.status.blocked} blocked · {r.status.rejected} rejected</p>{/if}
        </section>
      {/each}
    </div>
    <div class="row bottom">
      <label class="control grow"><span>Compare the same SELECT on both local replicas</span><input aria-label="Compare query" bind:value={view}/></label>
      <button class="btn" onclick={refresh}><Terminal size={15}/>Refresh results</button>
    </div>
    {#each conflict as c (c.token)}
      <div class="tip warn stack">
        <div class="row"><Waypoints size={15}/><strong>{c.table}{c.column?"."+c.column:""} · {c.kind} conflict</strong><code>{JSON.stringify(c.key)}</code>
          {#if c.reason}<span>{c.reason}</span>{/if}
        </div>
        <div class="row">
          {#each c.options??[] as item,j}
            <button class="btn choice" disabled={!lab.current?.up} onclick={()=>merge({op:"sql-resolve",token:c.token,choice:j})}>Keep {deviceName(item.device)} · {typeof item.value==="string"?item.value:JSON.stringify(item.value)}</button>
          {/each}
          {#if c.kind==="insert"}<button class="btn" disabled={!lab.current?.up} onclick={()=>merge({op:"sql-resolve",token:c.token,combine:true})}>Combine inserts</button>{/if}
          {#if c.kind==="constraint"}<button class="btn danger" disabled={!lab.current?.up} onclick={()=>merge({op:"sql-resolve",token:c.token,discard:true})}>Discard suppressed row</button>{/if}
        </div>
      </div>
    {/each}
    {#if history.length}
      <div class="stack boxed">
        <h3>Signed SQL history</h3>
        <div class="scroll">
          {#each history as h}
            <div class="row event">
              <strong>#{h.seq}</strong>{deviceName(h.device)} · {bytes(h.bytes)}
              <span>{h.changes?Object.entries(h.changes).filter(([,n])=>n).map(([k,n])=>n+" "+k).join(", "):"Different schema"}</span>
              <div class="spacer"></div>
              <button class="text-btn" onclick={()=>at(h.seq)}>As merged</button>
              {#if h.authored}<button class="text-btn" onclick={()=>at(h.seq,true)}>As written</button>{/if}
            </div>
          {/each}
        </div>
        {#if past}
          <strong>#{past.seq} · {past.author?"Author’s snapshot":"Merged at this sequence"}</strong><Grid data={past.result}/>
        {/if}
      </div>
    {/if}
  {/if}
</div>

<style>
  .rules{display:grid;grid-template-columns:repeat(auto-fit,minmax(160px,1fr));gap:9px}
  .rules div{border:1px solid var(--border);border-radius:8px;padding:10px 12px;background:#fcfcff;font-size:12px;display:grid;grid-template-columns:1fr auto;gap:6px}
  .rules code{color:var(--primary)}
  .rules span{grid-column:1/-1;color:var(--secondary)}
  .scroll{max-height:205px;overflow:auto}
  .event{padding:7px 0;border-bottom:1px solid var(--border);font-size:12px;color:#4f5473}
  .choice{max-width:100%;white-space:normal;overflow-wrap:anywhere;padding-block:6px;height:auto}
  input[type=file]{max-width:100%}
  .control.grow>input{font-family:var(--mono)}
</style>
