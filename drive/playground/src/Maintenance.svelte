<script lang="ts">
  import { Activity, Database, ArrowRight, ArrowUpRight, Clock3, RefreshCw, TimerReset, ShieldCheck } from "@lucide/svelte";
  import {brief,total,writes,type Run, type Entry} from "./model";
  import TableLinks from "./TableLinks.svelte";
  import type {Lab} from "./lab.svelte";
  let {lab}:{lab:Lab}=$props();
  let view=$state("Workers");
  let unit=$state(86400);
  let amount=$state(91);
  let scratch=$state("");
  let policy=$state("default");
  let days=$state(30);
  let rules=$state<{trash_days:number;versions:{keep:string;for_days:number|null}[]|"none"}>();
  let checkpoints=$state<{seq:number;keyring:number;signed:number;objections:number}[]>();
  let result=$state<{name:string;count:number}[]>([]);
  let job=$state("all");
  let action=$state(0);
  let run=$derived(lab.history.find(r=>r.events[0]?.id===action));
  let ops=$derived.by(()=>{
    const tasks=new Map<string,Entry[]>();
    let key="";
    for(const e of run?.events??[]){
      if(e.kind==="action"&&e.op){key=e.op;tasks.set(key,[])}
      else tasks.get(key)?.push(e);
    }
    return tasks;
  });
  let current=$derived(lab.current!);
  let valid=$derived(Number.isInteger(amount)&&amount>0&&amount*unit<=31536000);
  let queued=$derived(scratch&&current.tables.space.rows.find(r=>r.key===scratch));
  let selected=$derived(lab.current!.devices[0].spaces.find(s=>s.id===current.home));
  async function workers(){
    const r=await lab.one(job==="all"?"Run server maintenance":"Run "+job,{op:"admin-workers",job});
    if(!r)return;
    action=lab.activeRun.events[0].id;
    result=r.jobs as typeof result;
    const hit=lab.activeRun.events.find(e=>e.kind==="tx"&&e.write&&e.ops?.some(c=>writes.has(c.op)));
    lab.reveal(hit?.ops?.find(c=>writes.has(c.op))?.table??"due");
  }
  function focus(row:string){
    const events=ops.get(row);
    const event=events?.find(e=>e.write&&e.ops?.some(c=>writes.has(c.op)))??events?.[0];
    if(!run||!event)return;
    lab.show(lab.history.indexOf(run));
    lab.locate(event.id);
    lab.go("traffic");
  }
  async function advance(){
    if(!valid)return;
    await lab.one("Advance server and client clocks",{op:"advance",seconds:amount*unit},false);
    lab.reveal("due");
  }
  async function stage(){
    const value=await lab.one("Create and delete a temporary space",{op:"admin-scratch"});
    if(!value)return;
    scratch=String(value.space);
    lab.reveal("space",scratch);
  }
  async function retention(update:boolean){
    const value=await lab.one(update?"Install namespace retention policy":"Read namespace policy",{op:update?"admin-retention":"namespace",keep:policy,days});
    if(!value)return;
    rules=value.retention as typeof rules;
    lab.reveal("ns_manifest");
  }
  async function sign(write:boolean){
    const out=await lab.run(write?"Sign Studio checkpoint":"Read Studio checkpoints",write?[{op:"checkpoint"},{op:"checkpoints"}]:[{op:"checkpoints"}]);
    if(!out)return;
    checkpoints=out.at(-1)!.checkpoints as typeof checkpoints;
    lab.reveal("checkpoint",current.home);
  }
</script>

<div class="stack">
  <div class="row between">
    <div class="segments">{#each ["Workers","Retention","Checkpoints"] as mode}<button aria-pressed={view===mode} onclick={()=>view=mode}>{mode}</button>{/each}</div>
    <span class="row small muted"><Clock3 size={14}/>Latest server time · {new Date(current.now).toLocaleString()}</span>
  </div>
  {#if view==="Workers"}
    <div class="split">
      <div class="boxed stack">
        <h3>1 · Schedule a purge</h3>
        <p class="hint">Create a temporary space and delete it. Advance the clock by 91 days, then run the workers to see what remains.</p>
        <div class="row">
          <button class="btn" onclick={stage}>Stage deletion</button>
          {#if scratch}<span class="chip">{brief(scratch)} · {queued?"Marked deleted":"Purged"}</span>{/if}
        </div>
      </div>
      <div class="boxed stack">
        <h3>2 · Advance time</h3>
        <div class="row bottom">
          <label class="control grow">Amount<input type="number" min="1" max={31536000/unit} bind:value={amount}/></label>
          <label class="control grow">Unit<select bind:value={unit}><option value={60}>Minutes</option><option value={3600}>Hours</option><option value={86400}>Days</option></select></label>
          <button disabled={!valid} class="btn" onclick={advance}>Advance <TimerReset size={15}/></button>
        </div>
        <p class="hint">{valid?"This affects every account in this tab, including pending resets, grants and sessions.":"Choose a whole number between one minute and 365 days."}</p>
      </div>
    </div>
    <div class="row bottom">
      <label class="control grow">3 · Server task<select bind:value={job}>
        <option value="all">All {current.workers.length} workers in order</option>
        {#each current.workers as name}<option value={name}>{name.replaceAll("_"," ")}</option>{/each}
      </select></label>
      <button class="btn primary" onclick={workers}><RefreshCw size={15}/>{job==="all"?"Run all workers":"Run worker"}</button>
    </div>
    {#if run}
      <div class="report">
        <div class="row"><Database size={15}/>Metadata rows <strong>{total(run.start.tables)}</strong><ArrowRight size={13}/><strong>{total(run.state.tables)}</strong></div>
        <div class="row">Stored objects <strong>{run.start.objects.length}</strong><ArrowRight size={13}/><strong>{run.state.objects.length}</strong></div>
      </div>
      <div class="tasks">
        {#each result as item}
          {const events=$derived(ops.get(item.name)??[])}
          {const commits=$derived(events.filter(e=>e.kind==="tx"&&e.ok&&e.ops?.some(c=>writes.has(c.op))).length)}
          <button disabled={!events.length} class={{worked:item.count>0}} onclick={()=>focus(item.name)} title="Inspect worker operations">
            <strong>{item.name.replaceAll("_"," ")}</strong><b>{item.count}</b>
            <small>{commits} write transaction{commits===1?"":"s"}</small>
            {#if events.length}<ArrowUpRight size={13}/>{/if}
          </button>
        {/each}
      </div>
      <p class="hint">Counts come from the last worker pass. Select a worker to open its operations. A later pass may collect more data once references have been released.</p>
    {:else}
      <p class="hint">The background schedule is paused. Run a pass on demand. Workers that require an external storage backend have no work in this tab.</p>
    {/if}
    <TableLinks {lab} tables={["due","blob_delete","manifest_drop","retention_cursor",["space",scratch]]}/>
  {:else if view==="Retention"}
    <div class="split">
      <div class="boxed stack">
        <h3>Namespace policy</h3>
        <div class="row bottom">
          <label class="control grow">Prior versions<select bind:value={policy}><option value="default">Tiered</option><option value="all">Keep all</option><option value="none">Keep none</option></select></label>
          <label class="control grow">Days in trash<input type="number" min="0" max="3650" bind:value={days}/></label>
        </div>
        <div class="row">
          <button class="btn primary" disabled={!Number.isInteger(days)||days<0||days>3650} onclick={()=>retention(true)}>Apply policy</button>
          <button class="btn" onclick={()=>retention(false)}>Read policy</button>
        </div>
      </div>
      <div class="boxed stack">
        <h3>org.example.playground</h3>
        {#if rules}
          {#if rules.versions==="none"}<p class="hint">Prior versions can expire immediately.</p>
          {:else}
            {#each rules.versions as r}<div class="row"><strong>{r.for_days==null?"Remaining history":r.for_days+" days"}</strong><ArrowRight size={12}/> {r.keep}</div>{/each}
          {/if}
          <p class="hint">Deleted items remain in the trash for {rules.trash_days} days.</p>
          <button class="text-btn" onclick={()=>{view="Workers";job="retention"}}>Choose retention worker <ArrowRight size={14}/></button>
        {:else}<p class="hint">Read the current rules or install a new manifest in the embedded server. Run retention to apply it to old versions.</p>{/if}
      </div>
    </div>
    <TableLinks {lab} tables={["ns_manifest","retention_cursor","version","manifest_drop"]}/>
  {:else}
    <div class="row between">
      <div class="stack"><h3>Studio · sequence {selected?.seq} · keyring #{selected?.keyring}</h3>
      <p class="hint">Sign the current state, then inspect the server’s checkpoint history for this space.</p></div>
      <div class="row">
        <button class="btn" onclick={()=>sign(false)}>Read checkpoints</button>
        <button class="btn primary" onclick={()=>sign(true)}><ShieldCheck size={16}/> Sign checkpoint</button>
      </div>
    </div>
    {#if checkpoints}
      {#each checkpoints as c}
        <div class="boxed row"><strong>Sequence {c.seq}</strong><span class="chip">Keyring #{c.keyring}</span><span class="muted grow">{new Date(c.signed).toLocaleString()}</span><span>{c.objections} objections</span></div>
      {:else}<div class="tip">No checkpoints have been written yet.</div>{/each}
    {/if}
    <TableLinks {lab} tables={[["checkpoint",current.home],["objection",current.home],["space_head",current.home]]}/>
  {/if}
</div>
<style>
  .tasks{display:grid;grid-template-columns:repeat(5,minmax(0,1fr));gap:7px}
  .tasks button{min-width:0;display:grid;grid-template-columns:minmax(0,1fr) auto;align-items:center;gap:3px 6px;border-radius:8px;padding:10px 11px;border:1px solid var(--border);font-size:12px;overflow-wrap:anywhere}
  .tasks button:hover:enabled{background:#f8f7ff;border-color:#ad9df4}
  .tasks strong{font-weight:570;text-transform:capitalize}
  .tasks small{font-size:11px;color:var(--secondary)}
  .tasks b{font-variant-numeric:tabular-nums}
  .tasks button.worked{background:#ecfaf5;border-color:#bce8db;color:#08745f}
  .report{background:#f1f0ff;color:#593ec0;display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;padding:12px;border-radius:8px;font-size:13px}
  @container workspace (max-width:940px){.tasks{grid-template-columns:repeat(3,minmax(0,1fr))}}
  @container workspace (max-width:560px){.tasks{grid-template-columns:repeat(2,minmax(0,1fr))}}
</style>
