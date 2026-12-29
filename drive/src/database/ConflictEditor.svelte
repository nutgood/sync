<script lang="ts">
  import { untrack } from "svelte";
  import { Save } from "@lucide/svelte";
  import { message } from "../bridge";
  import Button from "../ui/Button.svelte";
  import type { Changes, Conflict, Table } from "./api";
  import { field, parameter } from "./cells";
  import CellEdit from "./CellEdit.svelte";

  let {item,table,busy,cancel,save}:{
    item: Extract<Conflict,{kind:"constraint"|"insert"}>; table:Table; busy:boolean; cancel:()=>void;
    save:(changes:Changes)=>void;
  }=$props();

  const moving=untrack(()=>item.kind==="insert");
  const original=untrack(()=>item.kind==="insert"?item.options.at(-1)!.values:item.values);
  const fields=untrack(()=>table.columns.flatMap((c,i)=>{
    if(moving !== !!c.key) return [];
    const value=field(original[i],c);
    // A suppressed counter may be larger than i64. The worker exports
    // that diagnostic as decimal text, but a repair must supply an integer.
    if(c.merge==="counter")value.kind="INTEGER";
    return [{column:c,original:original[i],value}];
  }));
  let input=$state(fields.map(f=>({...f.value})));
  let error=$state("");

  function submit() {
    if(busy) return;
    try {
      const changes:Changes=[];
      for(const [i,value] of input.entries()){
        const {column,value:before}=fields[i];
        if(!value.locked && (value.raw!==before.raw || value.kind!==before.kind)) {
          changes.push([column.name,parameter(value,column.name)]);
        }
      }
      if(!changes.length)throw new Error(moving?"Choose a different primary key.":"Change at least one value.");
      error="";
      save(changes);
    }catch(e){error=message(e);}
  }
</script>
<form onsubmit={e=>{e.preventDefault();submit();}}>
  <h4>{moving?"Keep both rows":"Repair hidden row"}</h4>
  <p>{moving?"Give the current choice a new key. The other inserts keep their original key. Update triggers and foreign key actions will run.":
    "Change the values that failed validation. The row must pass every constraint before it can return to the table."}</p>
  {#each fields as f,i}
    <CellEdit column={f.column} bind:value={input[i]} original={f.original} disabled={busy}/>
  {/each}
  {#if error}<div class="notice error" role="alert">{error}</div>{/if}
  <div class="inline group">
    <Button class="small" onclick={cancel} disabled={busy}>Cancel</Button>
    <Button type="submit" class="small primary" icon={Save} disabled={busy}>{moving?"Move current row":"Save repair"}</Button>
  </div>
</form>

<style>
  form{background:#f5f8fd;border:1px solid #dbe6f7;border-radius:12px;padding:16px;min-width:0}
  p{font-size:13px;color:var(--muted);margin:5px 0 12px;line-height:1.5}
  .group{gap:10px;justify-content:flex-end;flex-wrap:wrap;margin-top:8px}
</style>
