<script lang="ts">
  import {onDestroy,untrack} from "svelte";
  import {ArrowLeft,ArrowRight,Check,Database,ScanEye} from "@lucide/svelte";
  import {message} from "../bridge";
  import Button from "../ui/Button.svelte";
  import {type Active,type Client,type Descriptor,type Merge,type MigrationPreview,type Opened,type Rule,type Schema,type Table,quote} from "./api";
  import DataGrid from "./DataGrid.svelte";
  import SchemaView from "./SchemaView.svelte";

  let {api,descriptor,opened,busy=$bindable(),cancel,done}:{
    api:Client; descriptor:Descriptor; opened:Opened; busy:boolean; cancel:()=>void; done:(next:Active)=>void;
  }=$props();

  const initial=untrack(()=>descriptor.schema);
  const handle=untrack(()=>opened.handle);
  const defaults=untrack(()=>opened.tables.map(t=>{
    const cols=t.columns.map(c=>quote(c.name)).join(", ");
    return "INSERT INTO "+quote(t.name)+" ("+cols+")\nSELECT "+cols+" FROM previous."+quote(t.name)+";";
  }).join("\n\n"));
  let version=$state(initial.version+1);
  let ddl=$state(initial.ddl);
  let sql=$state(defaults);
  let rules=$state.raw<Rule[]>(initial.rules);
  let tables=$state.raw<Table[]>();
  let preview=$state.raw<MigrationPreview>();
  let error=$state("");
  const target=$derived<Schema>({version,ddl,rules});
  const valid=$derived(Number.isInteger(version) && version>initial.version && version<=4294967295 && ddl.trim() && sql.trim());

  function change(table:string,column:string,merge:Merge) {
    rules=rules.filter(r=>r.table!==table || r.column!==column);
    if(merge!=="register")rules=[...rules,{table,column,merge}];
  }
  function previous(){
    error="";
    if(preview)preview=undefined;
    else if(tables)tables=undefined;
    else cancel();
  }
  async function next() {
    if(!valid || busy)return;
    busy=true;
    error="";
    try {
      if(preview) {
        done(await api.send("commitMigration",{handle,token:preview.token}));
      } else if(tables) {
        preview=await api.send("prepareMigration",{handle,schema:target,sql});
      } else {
        const inspected=await api.send("inspect",{schema:{...target,rules:[]}});
        rules=rules.filter(r=>inspected.tables.some(t=>r.table===t.name && t.columns.some(c=>!c.key && c.name===r.column)));
        tables=inspected.tables;
      }
    }catch(e){error=message(e);}
    finally{busy=false;}
  }
  onDestroy(()=>{void api.send("cancelMigration",{handle}).catch(()=>{});});
</script>

<section aria-label="Database migration">
  <div class="row">
    <div class="intro">
      <h3>{preview?"Migration preview":tables?"Review merge rules":"New schema version"}</h3>
      <p><bdi>{descriptor.name}</bdi> · v{initial.version} → v{version??"…"}</p>
    </div>
    <Button class="small" disabled={busy} onclick={cancel}>Cancel migration</Button>
  </div>
  {#if preview}
    <div class="stats">
      <span class="icon"><Database size={24}/></span>
      <div>
        <strong>{preview.rows.toLocaleString()} {preview.rows===1?"row":"rows"} in {preview.tables.length} {preview.tables.length===1?"table":"tables"}</strong>
        <p>{(preview.bytes/1024).toLocaleString(undefined,{maximumFractionDigits:1})} KiB of changes before encryption</p>
      </div>
    </div>
    <div class="chips">
      {#each preview.tables as t}
        <span><bdi>{t.name}</bdi> · {t.rows.toLocaleString()}</span>
      {/each}
    </div>
    {#if preview.example}
      <h4>Sample from <bdi>{preview.example.table}</bdi></h4>
      <DataGrid data={preview.example.query}/>
    {/if}
    {#if preview.rejected || preview.conflicts}
      <div class="notice warning" role="alert">
        <strong>Only visible rows will be copied.</strong>
        <p>Version {initial.version} has {preview.conflicts} unresolved {preview.conflicts===1?"conflict":"conflicts"} and {preview.rejected} skipped {preview.rejected===1?"transaction":"transactions"}. Hidden rows, other choices and skipped changes stay in version {initial.version}.</p>
      </div>
    {/if}
    <p>Saving will share this new schema and the previewed data with this space. Version {initial.version} stays available. Later edits to either version stay separate.</p>
  {:else if tables}
    <p>Unchanged columns keep their earlier rules. New columns start as registers. Select how simultaneous edits will merge in v{version}.</p>
    <SchemaView schema={target} {tables} {change} showSql={false}/>
  {:else}
    <p>Define a new schema, then copy visible data from the read-only <code>previous</code> database. The copy runs locally with triggers disabled. Nothing syncs until you approve the preview.</p>
    <label class="version">New version
      <input type="number" min={initial.version+1} max="4294967295" bind:value={version} />
    </label>
    <div class="scripts">
      <label>New schema SQL
        <textarea rows="11" spellcheck="false" autocapitalize="none" bind:value={ddl}></textarea>
      </label>
      <label>Copy SQL
        <textarea rows="11" spellcheck="false" autocapitalize="none" bind:value={sql}></textarea>
      </label>
    </div>
  {/if}
  {#if error}<div class="notice error" role="alert">{error}</div>{/if}
  <div class="row">
    <Button icon={ArrowLeft} disabled={busy} onclick={previous}>Back</Button>
    <Button class="primary" icon={preview?Check:tables?ScanEye:ArrowRight} disabled={!valid||busy} onclick={next}>
      {preview?"Save version "+version:tables?"Preview migration":"Check new schema"}
    </Button>
  </div>
</section>
<style>
  section{display:grid;gap:16px;min-width:0;grid-template-columns:minmax(0,1fr)}
  h3,h4{margin:0}
  .intro{min-width:0}.intro p{margin-top:4px;color:var(--muted)}
  .row,.stats,.chips{display:flex;align-items:center;flex-wrap:wrap;gap:12px}
  .row{justify-content:space-between}
  .version{display:flex;align-items:center;gap:12px}.version input{width:104px}
  .scripts{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:14px}
  textarea{font:13px/1.6 ui-monospace,monospace;background:#f7f9fd;color:#16233b;padding:12px;min-height:176px;max-height:45dvh}
  bdi{overflow-wrap:anywhere}
  .stats{background:#eef8f5;border-radius:12px;padding:16px;color:#116249}
  .icon{display:grid;place-items:center;border-radius:12px;padding:12px;background:#d6eee5}
  .stats p{margin-top:4px;font-size:12px}
  .chips span{padding:6px 11px;background:var(--hover);border-radius:7px;font-size:13px}
  @media(max-width:690px){.scripts{grid-template-columns:minmax(0,1fr)}textarea{max-height:24dvh}}
</style>
