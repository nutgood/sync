<script lang="ts">
  import { Download, FileLock2, Play } from "@lucide/svelte";
  import Button from "../ui/Button.svelte";
  import { message } from "../bridge";
  import { saveBlob } from "../common";
  import { preview, type Client, type Draft, type Historical, type Table } from "./api";
  import DataGrid from "./DataGrid.svelte";

  let {api,handle,drafts,total,tables,busy}:{
    api:Client; handle:number; drafts:Draft[]; total:number; tables:Table[]; busy:boolean;
  }=$props();
  let selected=$state("");
  let inspecting=$state(false);
  let sql=$state("");
  let data=$state.raw<Historical>();
  let error=$state("");
  let working=$state(false);
  const locked=$derived(busy||working);
  const draft=$derived(drafts.find(d=>d.id===selected)??drafts[0]);

  function change(id:string){
    selected=id;inspecting=false;
    error="";data=undefined;
  }
  async function inspect(statement:string) {
    inspecting=true;working=true;error="";data=undefined;sql=statement;
    try {
      data=await api.send("historical",{handle,through:0,written:true,draft:draft.id,sql});
    } catch(e){error=message(e);}
    finally{working=false;}
  }
  async function download(raw=false){
    const current=draft;
    working=true;error="";
    try {
      const bytes=raw?await api.send("recover",{handle,id:current.id,index:0,private:true}):
        await api.send("export",{handle,draft:current.id});
      saveBlob(bytes,"private-draft-"+current.intent+(raw?".cbor":".sqlite"));
    }catch(e){error=message(e);}
    finally{working=false;}
  }
</script>
<section aria-label="Private drafts">
  <h3 class="inline"><FileLock2 size={18}/>Private drafts · {total}</h3>
  <p>Sharing changed while this device had unsent edits. These drafts stay on this device. Other members cannot see them.</p>
  <label>Saved edit
    <select value={draft.id} disabled={locked} onchange={e=>change(e.currentTarget.value)}>
      {#each drafts as d}
        <option value={d.id}>{new Date(d.created).toLocaleString()} · #{d.intent}</option>
      {/each}
    </select>
  </label>
  {#if total>drafts.length}<p>Showing the most recent {drafts.length} drafts. Older changes are in Sync details.</p>{/if}
  <div class="inline group">
    <Button class="small" disabled={locked} onclick={()=>inspect(preview(tables[0]))}>Inspect private draft</Button>
    <Button class="small primary" icon={Download} disabled={locked} onclick={()=>download()}>Export draft SQLite</Button>
    <Button class="small" disabled={locked} onclick={()=>download(true)}>Export raw change</Button>
  </div>
  <p>Downloads are unencrypted. Save the data you need before discarding drafts in Sync details. Later drafts can depend on earlier ones.</p>
  {#if inspecting}
    <textarea rows="3" aria-label="Private draft query" bind:value={sql} spellcheck="false" disabled={locked}></textarea>
    <div class="inline group"><Button class="small" icon={Play} disabled={locked||!sql.trim()} onclick={()=>inspect(sql)}>Run draft query</Button> Read only</div>
  {/if}
  {#if error}<div class="notice error" role="alert">{error}</div>{/if}
  {#if data}<DataGrid data={data.query}/>{/if}
</section>
<style>
  section{display:grid;gap:12px;grid-template-columns:minmax(0,1fr);background:#fffaf0;border:1px solid #f1d7a1;border-radius:14px;padding:18px;margin-bottom:18px}
  h3,.group{gap:9px;flex-wrap:wrap}h3{color:#865012}
  label,.group,p{color:var(--muted);font-size:13px;line-height:1.55}
  label{display:grid;max-width:400px;gap:5px;font-weight:600}
  select{max-width:100%;min-width:0}
  textarea{font:13px/1.6 ui-monospace,monospace}
</style>
