<script lang="ts">
  import { ArrowDown, CircleCheck, GitMerge, Layers, Play } from "@lucide/svelte";
  import Button from "../ui/Button.svelte";
  import type { Cell, Client, Descriptor, Snapshot } from "./api";

  let {api,descriptor,handle,busy,act,onMerge,onResolve}:{
    api:Client; descriptor:Descriptor; handle:number; busy:boolean;
    act:<T>(f:()=>Promise<T>)=>Promise<T|undefined>; onMerge:(s:Snapshot)=>void; onResolve:()=>void;
  }=$props();

  const plans=[
    {name:"Dawn walk",votes:2,tag:"lake",notes:"Early start. Meet by the trail."},
    {name:"Sunset hike",votes:3,tag:"hike",notes:"Meet by the trail. Pack water."}
  ];
  let merged=$state.raw<Cell[]>();
  let conflict=$state(false);

  async function demo() {
    merged=undefined;
    await act(async()=>{
      const id=crypto.randomUUID();
      const copies:number[]=[];
      try {
        await api.send("run",{handle,sql:"INSERT INTO stops (id,name,day,notes) VALUES (?, 'Lake walk', 4, 'Meet by the trail.')",params:[id]});
        // Both readers see the initial row, then edit it without refreshing.
        // Each handle has its own text peer even on a single signed device.
        for (const _ of plans) {
          const copy=await api.send("open",{name:descriptor.name,schema:descriptor.schema,create:false});
          copies.push(copy.handle);
        }
        for(const [i,plan] of plans.entries()){
          await api.send("run",{handle:copies[i],
            sql:"UPDATE stops SET name=?,votes=votes+?,tags=?,notes=? WHERE id=?",
            params:[plan.name,plan.votes,JSON.stringify([plan.tag]),plan.notes,id]});
        }
      } finally {
        await Promise.all(copies.map(h=>api.send("close",{handle:h})));
        const current=await api.send("refresh",{handle});
        onMerge(current);
        conflict=current.conflicts.some(c=>c.table==="stops" && c.kind==="cell" && c.column==="name" && c.key[0]===id);
      }
      const q=await api.read(handle,"SELECT name,votes,tags,notes FROM stops WHERE id=?",[id]);
      merged=q.rows[0];
    });
  }
</script>

<div class="demo">
  <div class="intro">
    <div>
      <h3>Two edits to the same stop</h3>
      <p>Start from “Lake walk” with zero votes. Two copies of the row change independently on this device. Each run adds one real stop to your trip.</p>
    </div>
    <Button class="primary" icon={Play} disabled={busy} onclick={demo}>{busy?"Merging…":merged?"Run again":"Run merge"}</Button>
  </div>
  <div class="branches">
    {#each plans as plan,i}
      <div class="branch">
        <span class="inline"><Layers size={15}/>Copy {i===0?"A":"B"}</span>
        <h4>{plan.name}</h4>
        <p>{plan.notes}</p>
        <div class="labels inline"><b>+{plan.votes} votes</b><b>{plan.tag}</b></div>
      </div>
    {/each}
  </div>
  <div class="arrow"><ArrowDown size={20}/></div>
  {#if merged}
    <div class="result">
      <h4 class="inline"><CircleCheck size={17}/>Merged row</h4>
      <p>{merged[3]}</p>
      <div class="labels inline"><b>{merged[1]} votes</b>{#each JSON.parse(String(merged[2])) as value}<b>{value}</b>{/each}</div>
      <div class="resolution inline">
        {#if conflict}
          <p>Both names are still available. Pick the one to keep.</p>
          <Button class="small" onclick={onResolve}>Review names</Button>
        {:else}
          <p>Visible name · {merged[0]}</p>
          <Button class="small" onclick={onResolve}>View conflicts</Button>
        {/if}
      </div>
    </div>
  {:else}
    <div class="explain">
      <GitMerge size={21}/>
      <p>The counter adds both votes. The set combines tags. The text CRDT merges notes. The name is a register, so you can choose between competing edits.</p>
    </div>
  {/if}
</div>

<style>
  .intro,.resolution{display:flex;align-items:center;justify-content:space-between;gap:16px}
  p{line-height:1.55}
  .intro p{max-width:700px;margin-top:5px}
  .branches{display:grid;grid-template-columns:1fr 1fr;gap:14px;margin-top:17px}
  .branch,.result,.explain{background:#f3f7ff;padding:16px 20px;border-radius:14px;border:1px solid #dfe9fc}
  .branch:last-child{background:#f8f6ff;border-color:#e8e3fa}
  .branch>span{font-size:12px;font-weight:630;color:var(--blue)}
  .branch:last-child>span{color:#7750b8}
  h4{font-size:17px;margin:9px 0 4px}
  .labels{margin-top:11px;gap:5px}
  .labels b{background:white;border:1px solid var(--line);border-radius:18px;padding:4px 10px;font-size:12px;font-weight:570;color:#37486b}
  .arrow{display:grid;place-items:center;padding:6px;color:var(--quiet)}
  .result{background:#effaf5;border-color:#ceebdc}
  .result h4{color:var(--green);margin:0 0 7px}
  .resolution{border-top:1px solid #cbe5d9;padding-top:12px;margin-top:12px;flex-wrap:wrap}
  .resolution p{color:#295749}
  .explain{display:flex;align-items:center;gap:14px;background:#f9fafc;color:var(--blue);border:1px dashed #d2dced}
  @media(max-width:650px){
    .intro{flex-direction:column;align-items:flex-start;gap:10px}.branches{gap:7px}
    .branch,.result,.explain{padding:12px}.branch h4{font-size:15px}.labels{flex-wrap:wrap}
    .labels b{padding:3px 6px}.resolution{gap:7px}
  }
</style>
