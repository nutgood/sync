<script lang="ts">
  import { ArrowUp, Check, MapPin, Pencil, Plus, Trash2, X } from "@lucide/svelte";
  import { message } from "../bridge";
  import boat from "../art/rowboat.jpg";
  import flight from "../art/flight.webp";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import type { Client, Query, Param } from "./api";

  let {api,handle,revision,run,reader,busy,edited=$bindable()}:{
    api:Client; handle:number; revision:number; run:(sql:string,params?:Param[])=>Promise<Query|undefined>;
    busy:boolean; reader:boolean; edited:boolean;
  }=$props();
  type Stop={id:string; name:string; day:number; votes:number; tags:string[]; notes:string};
  type Gear={stop:string; name:string; ready:boolean};
  let stops=$state.raw<Stop[]>([]);
  let gear=$state.raw<Gear[]>([]);
  let selected=$state("");
  let error=$state("");
  let packing=$state("");
  let name=$state(""), notes=$state(""), tags=$state(""),day=$state(1);
  let mode=$state<"add"|"edit"|"delete">();
  const place=$derived(stops.find(s=>s.id===selected)??stops[0]);
  const items=$derived(gear.filter(i=>place && i.stop===place.id));
  $effect(()=>{
    void revision;
    let live=true;
    async function load(){
      const s=await api.read(handle,"SELECT id,name,day,votes,tags,notes FROM stops ORDER BY day,name,id LIMIT 250");
      const p=await api.read(handle,"SELECT stop_id,item,packed FROM packing ORDER BY item LIMIT 250");
      if (!live) return;
      stops=s.rows.map(([id,n,d,v,t,body])=>({
        id:String(id), name:String(n), day:Number(d), votes:Number(v), tags:JSON.parse(String(t)), notes:String(body)
      }));
      gear=p.rows.map(([id,n,r])=>({stop:String(id),name:String(n),ready:r===1}));
      error="";
    }
    void load().catch(e=>{if(live)error=message(e);});
    return ()=>{live=false;};
  });
  function edit(action:"add"|"edit"|"delete") {
    mode=action;
    edited=true;
    name=action==="add"?"":place.name;
    notes=action==="add"?"":place.notes;
    tags=action==="add"?"":place.tags.join(", ");
    day=action==="add"?Math.max(0,...stops.map(s=>s.day))+1:place.day;
  }
  function cancel() {mode=undefined;edited=false;}
  async function save() {
    const list=JSON.stringify(tags.split(",").map(s=>s.trim()).filter(Boolean));
    const id=mode==="add"?crypto.randomUUID():place.id;
    const result=mode==="add"
      ?await run("INSERT INTO stops (name,day,tags,notes,id) VALUES(?,?,?,?,?)",[name.trim(),day,list,notes,id])
      :mode==="edit"
        ?await run("UPDATE stops SET name=?,day=?,tags=?,notes=? WHERE id=?",[name.trim(),day,list,notes,id])
        :await run("DELETE FROM stops WHERE id=?",[id]);
    if(result){selected=id;cancel();}
  }
  async function pack() {
    if(!place || !packing.trim()) return;
    const item=packing.trim();
    if(await run("INSERT INTO packing (stop_id,item) VALUES(?,?)",[place.id,item]) && item===packing.trim()) packing="";
  }
</script>

{#if error}<div class="notice error" role="alert">{error}</div>{/if}
<div class="planner">
  <section class="rail">
    <div class="rail-top inline">
      <h3>Itinerary</h3>
      {#if !reader}<Button class="small" icon={Plus} disabled={busy||edited} onclick={()=>edit("add")}>Add stop</Button>{/if}
    </div>
    <div class="places">
      {#each stops as stop (stop.id)}
        <button class="stop" aria-pressed={place?.id===stop.id && mode!=="add"} disabled={busy||edited} onclick={()=>{selected=stop.id;packing="";}}>
          <span>Day {stop.day}</span><strong><bdi>{stop.name}</bdi></strong>
          <small><ArrowUp size={13}/> {stop.votes}</small>
        </button>
      {:else}
        <p>No stops yet.</p>
      {/each}
    </div>
    <p class="hint">Votes add up. Tags combine. Notes keep edits from both devices.</p>
  </section>

  {#if mode==="add" || mode==="edit"}
    <form onsubmit={e=>{e.preventDefault();void save();}}>
      <h3>{mode==="add"?"New stop":"Edit stop"}</h3>
      <div class="identity">
        <label>Stop name<input bind:value={name} required maxlength="200" disabled={busy}/></label>
        <label>Day<input type="number" min="1" step="1" required bind:value={day} disabled={busy}/></label>
      </div>
      <label>Tags, separated by commas<input bind:value={tags} placeholder="lake, morning" disabled={busy}/></label>
      <label>Notes<textarea rows="5" bind:value={notes} disabled={busy}></textarea></label>
      <div class="modal-actions">
        <Button disabled={busy} onclick={cancel}>Cancel</Button>
        <Button class="primary" type="submit" icon={Check} disabled={busy||!name.trim()}>Save stop</Button>
      </div>
    </form>
  {:else if mode==="delete" && place}
    <section class="confirm">
      <h3>Remove <bdi>{place.name}</bdi>?</h3>
      <p>This also deletes its packing list for everyone in this space.</p>
      <div class="button-group"><Button onclick={cancel} disabled={busy}>Cancel</Button>
      <Button class="danger" onclick={save} disabled={busy}>Remove stop</Button></div>
    </section>
  {:else if place}
    <section class="focus">
      <div class="hero">
        <img src={place.id==="lake"?boat:flight} alt=""/>
        <div class="caption">
          <div><span class="inline"><MapPin size={14}/>Day {place.day}</span><h3><bdi>{place.name}</bdi></h3></div>
          <button class="vote inline" aria-label={"Vote for "+place.name} disabled={reader||busy}
            onclick={()=>run("UPDATE stops SET votes=votes+1 WHERE id=?",[place.id])}>
            <ArrowUp size={16}/>{place.votes} {place.votes===1?"vote":"votes"}
          </button>
        </div>
      </div>
      <div class="stop-tools inline">
        <div class="tags inline">{#each place.tags as t}<span>{t}</span>{/each}</div>
        {#if !reader}
          <Button class="small" icon={Pencil} onclick={()=>edit("edit")} disabled={busy}>Edit stop</Button>
          <IconButton label="Remove stop" onclick={()=>edit("delete")} disabled={busy}><Trash2 size={15}/></IconButton>
        {/if}
      </div>
      <p class="notes">{place.notes || "No notes yet."}</p>
      <div class="packing">
        <div class="inline pack-head"><h4>Packing list</h4><span>{items.filter(i=>i.ready).length} of {items.length} packed</span></div>
        {#each items as i (i.name)}
          <div class="pack-row inline">
            <label class={{packed:i.ready}}>
              <input type="checkbox" checked={i.ready} disabled={reader||busy}
                onchange={(e)=>{e.currentTarget.checked=i.ready; void run("UPDATE packing SET packed=1-packed WHERE stop_id=? AND item=?",[i.stop,i.name]);}}/>
              <bdi>{i.name}</bdi>
            </label>
            {#if !reader}<IconButton label={"Remove "+i.name} disabled={busy}
              onclick={()=>run("DELETE FROM packing WHERE stop_id=? AND item=?",[i.stop,i.name])}><X size={14}/></IconButton>{/if}
          </div>
        {/each}
        {#if !reader}
          <form class="pack-form" onsubmit={e=>{e.preventDefault();void pack();}}>
            <input aria-label="New packing item" placeholder="Add a packing item" bind:value={packing} maxlength="180"/>
            <Button icon={Plus} class="small" type="submit" disabled={!packing.trim()||busy}>Add</Button>
          </form>
        {/if}
      </div>
    </section>
  {/if}
</div>
<style>
  .planner{display:grid;grid-template-columns:minmax(235px,32%) minmax(0,1fr);gap:24px;align-items:start}
  .rail,.focus,.confirm{border-top:none;padding-top:0}
  .rail-top,.pack-head{justify-content:space-between}
  .rail-top{margin-bottom:11px}
  .places{display:grid;gap:7px;max-height:42dvh;overflow:auto}
  .stop{display:grid;grid-template-columns:minmax(0,1fr) auto;gap:2px 7px;padding:14px;border:1px solid var(--line);border-radius:12px;background:#fff}
  .stop:hover{background:var(--hover)}
  .stop span{color:var(--muted);font-size:12px}
  .stop strong{grid-column:1;overflow-wrap:anywhere}
  .stop small{grid-column:2;grid-row:1/3;align-self:center;color:#6e7990;font-weight:620}
  .stop[aria-pressed=true]{background:#edf3ff;border-color:#b8d0ff;box-shadow:inset 3px 0 0 #3671f5}
  .stop[aria-pressed=true] strong,.stop[aria-pressed=true] small{color:var(--blue)}
  p.hint{border-left:2px solid #c7d8ff;padding-left:12px;margin:18px 6px;font-size:12px}
  .hero{height:178px;position:relative;border-radius:14px;overflow:hidden;background:#254665}
  .hero img,.caption{width:100%;height:100%;position:absolute;inset:0}
  .hero img{object-fit:cover;object-position:50% 60%}
  .caption{background:linear-gradient(transparent 15%,#0a193898);display:flex;align-items:end;justify-content:space-between;color:white;padding:20px;gap:10px}
  .caption>div{min-width:0}
  .caption h3{font-size:25px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
  .caption span{font-weight:600;font-size:13px;margin-bottom:6px;gap:5px}
  .vote{background:#fff;color:var(--blue);font-size:13px;gap:5px;flex:none;padding:9px 12px;font-weight:650;border-radius:10px}
  .vote:hover{background:#e9f3ff}
  .stop-tools{margin:11px 0 6px;gap:5px}
  .tags{flex:1;gap:5px;flex-wrap:wrap;min-width:0}
  .tags span{color:#16654d;background:#e5f6ed;font-size:12px;font-weight:560;padding:3px 9px;border-radius:7px;overflow-wrap:anywhere}
  .notes{color:#37475f;white-space:pre-wrap;overflow-wrap:anywhere;font-size:14px;max-height:170px;overflow:auto}
  .packing{border-top:1px solid var(--line);margin-top:16px;padding-top:14px}
  .pack-head{font-size:12px;color:var(--muted);margin-bottom:6px}
  h4{margin:0;font-family:var(--title);font-weight:730;color:var(--ink);font-size:15px}
  .pack-row{justify-content:space-between}
  .pack-row label{cursor:pointer;gap:9px;min-height:30px;font-weight:470}
  .packed{color:var(--muted);text-decoration:line-through}
  .pack-form{display:flex;flex-direction:row;gap:8px;margin-top:7px}
  .pack-form input{font-size:13px;padding:8px 11px}
  .identity{display:grid;grid-template-columns:minmax(0,1fr) 94px;gap:12px}
  .confirm{display:grid;gap:12px}
  bdi{overflow-wrap:anywhere}
  @media(max-width:700px){
    .planner{grid-template-columns:minmax(0,1fr);gap:14px}
    .places{display:flex;overflow-x:auto;padding-bottom:4px}
    .stop{min-width:150px;flex:0 0 45%;padding:9px 11px}
    .stop strong{font-size:13px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
    .stop small{grid-row:1}
    .stop strong{grid-column:1/-1}
    .hero{height:145px}.caption{padding:14px}.caption h3{font-size:20px}.vote{padding:8px}
    p.hint{display:none}
    .tags span{font-size:11px}
  }
</style>
