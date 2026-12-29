<script lang="ts">
  import { ChevronLeft, ChevronRight, Plus, Save, SquareTerminal, Trash2 } from "@lucide/svelte";
  import { message } from "../bridge";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import { preview, quote, type Cell, type Client, type Param, type Query, type Table } from "./api";
  import DataGrid from "./DataGrid.svelte";
  import CellEdit from "./CellEdit.svelte";
  import { field, parameter, type Field } from "./cells";

  let {api,handle,revision,run,reader,busy,tables,sqlFor,edited=$bindable()}:{
    api:Client; handle:number; revision:number; run:(sql:string,params?:Param[])=>Promise<Query|undefined>;
    busy:boolean; reader:boolean; tables:Table[]; sqlFor:(sql:string)=>void; edited:boolean;
  }=$props();

  let current=$state(0), offset=$state(0);
  const table=$derived(tables[current]);
  const columns=$derived(table.columns);
  const keys=$derived(columns.flatMap((c,i)=>c.key?[i]:[]).sort((a,b)=>columns[a].key-columns[b].key));
  const size=50;
  let data=$state.raw<Query>();
  let count=$state(0);
  let failure=$state("");
  let values=$state<Field[]>([]);
  let original=$state.raw<Cell[]>();
  let deleting=$state(false);

  $effect(()=>{
    void revision;
    let live=true;
    const name=quote(table.name);
    const select=columns.map(c=>quote(c.name)).join(", ");
    const order=keys.map(i=>quote(columns[i].name)).join(", ");
    const page=offset;
    const read=async()=>{
      const total=await api.read(handle,"SELECT count(*) FROM "+name);
      if(!live)return;
      count=Number(total.rows[0][0]);
      if(page && page>=count) {offset=Math.max(0,Math.ceil(count/size)-1)*size;return;}
      const output=await api.read(handle,"SELECT "+select+" FROM "+name+" ORDER BY "+order+" LIMIT ? OFFSET ?",[size,page]);
      if(live) {data=output;failure="";}
    };
    data=undefined;
    void read().catch(e=>{if(live)failure=message(e);});
    return ()=>{live=false;};
  });

  function select(row?:Cell[]) {
    failure="";
    if(row && keys.some(i=>field(row[i],columns[i]).locked)) {
      failure="This row has a key that cannot be edited in the grid. Use the SQL console.";
      return;
    }
    original=row;
    values=columns.map((c,i)=>field(row?.[i],c));
    deleting=false;
    edited=true;
  }
  function cancel(){
    edited=false;values=[];original=undefined;deleting=false;failure="";
  }
  async function save() {
    failure="";
    try {
      const name=quote(table.name);
      const fields=values.flatMap((f,i)=>{
        const before=field(original?.[i],columns[i]);
        if(f.locked || f.kind==="DEFAULT" || (original && columns[i].key) ||
          (f.kind===before.kind && f.raw===before.raw)) return [];
        return [i];
      });
      const col=(i:number)=>quote(columns[i].name);
      const marker=(i:number)=>values[i].kind==="REAL"?"CAST(? AS REAL)":"?";
      const params=deleting?[]:fields.map(i=>parameter(values[i],columns[i].name));
      let sql:string;
      if(original) {
        if(!deleting && !fields.length){cancel();return;}
        sql=(deleting?"DELETE FROM "+name:"UPDATE "+name+" SET "+fields.map(i=>col(i)+"="+marker(i)).join(", "))+
          " WHERE "+keys.map(i=>col(i)+" IS ?").join(" AND ");
        for(const i of keys)params.push(parameter(field(original[i],columns[i]),columns[i].name));
      } else {
        const names=fields.map(col);
        const markers:string[]=fields.map(marker);
        if(table.integer_key && !table.autoincrement && values[keys[0]].kind==="DEFAULT"){
          names.push(col(keys[0]));
          markers.push("fsync_id()");
        }
        sql="INSERT INTO "+name+(names.length?
          " ("+names.join(", ")+") VALUES ("+markers.join(", ")+")":" DEFAULT VALUES");
      }
      if(await run(sql,params))cancel();
    } catch(e) {failure=message(e);}
  }
</script>

<div class="tools inline">
  <select aria-label="Table" value={current} disabled={busy||edited} onchange={e=>{offset=0;current=Number(e.currentTarget.value);}}>
    {#each tables as t,i}<option value={i}>{t.name}</option>{/each}
  </select>
  <small>{count.toLocaleString()} {count===1?"row":"rows"}</small>
  {#if !edited}
    <div class="inline actions">
      <Button class="small" icon={SquareTerminal} disabled={busy} onclick={()=>sqlFor(preview(table))}>Open in SQL</Button>
      {#if !reader}<Button class="primary small" icon={Plus} disabled={busy} onclick={()=>select()}>Insert row</Button>{/if}
    </div>
  {/if}
</div>

{#if failure}<div class="notice error" role="alert">{failure}</div>{/if}
{#if edited}
  <form onsubmit={e=>{e.preventDefault();void save();}}>
    <h3>{deleting?"Delete this row for everyone?":original?"Edit row":"Insert row"}</h3>
    {#each columns as c,i}
      <CellEdit column={c} bind:value={values[i]} original={original?.[i]} defaults={!original}
        disabled={!!(original && c.key) || deleting || busy}/>
    {/each}
    <div class="inline footer">
      {#if original && !deleting}<Button class="small danger" icon={Trash2} disabled={busy} onclick={()=>deleting=true}>Delete row</Button>{/if}
      <div class="inline actions">
        <Button class="small" onclick={()=>{if(deleting)deleting=false;else cancel();}} disabled={busy}>Cancel</Button>
        <Button class={deleting?"small danger":"small primary"} type="submit" icon={deleting?Trash2:Save} disabled={busy}>{deleting?"Confirm delete":"Save row"}</Button>
      </div>
    </div>
  </form>
{:else if data}
  <DataGrid {data} edit={reader?undefined:select} {busy}/>
  {#if count>size}
    <div class="pager inline">
      <IconButton label="Previous rows" disabled={busy||!offset} onclick={()=>offset-=size}><ChevronLeft size={17}/></IconButton>
      {offset+1}–{offset+data.rows.length} of {count}
      <IconButton label="Next rows" disabled={busy||offset+size>=count} onclick={()=>offset+=size}><ChevronRight size={17}/></IconButton>
    </div>
  {/if}
{/if}

<style>
  .tools,.footer,.actions{gap:8px;flex-wrap:wrap}
  .tools,.footer{width:100%;margin-bottom:12px}
  .tools select{max-width:55%;min-width:145px;font-weight:600;width:auto}
  .actions{margin-left:auto}
  small,.pager{color:var(--muted);font-size:12px;overflow-wrap:anywhere}
  .pager{display:flex;justify-content:flex-end}
  h3{margin-bottom:12px}.footer{margin:8px 0 0}
  .notice{margin-bottom:9px}
  @media(max-width:590px){
    .tools .actions{width:100%}
    .tools :global(.button){flex:1}
  }
</style>
