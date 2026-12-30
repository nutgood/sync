<script lang="ts">
  import { untrack } from "svelte";
  import { ArrowLeft, ArrowRight, Check, FileCheck2, TableProperties } from "@lucide/svelte";
  import { message } from "../bridge";
  import Button from "../ui/Button.svelte";
  import { mergeInfo, type Client, type Descriptor, type Merge, type Rule, type Table } from "./api";
  import SchemaView from "./SchemaView.svelte";

  let { api, descriptor, file, create, busy, edited=$bindable(), cancel, submit }: {
    api:Client; descriptor:Descriptor; file?:File; review?:boolean; create:boolean; busy:boolean; edited:boolean;
    cancel:()=>void; submit:(d:Descriptor,file?:File)=>Promise<void>;
  }=$props();
  let name=$state(untrack(()=>descriptor.name));
  let version=$state(untrack(()=>descriptor.schema.version));
  let ddl=$state(untrack(()=>descriptor.schema.ddl));
  let rules=$state.raw<Rule[]>(untrack(()=>descriptor.schema.rules));
  let tables=$state.raw<Table[]>();
  let error=$state("");
  let warning=$state("");
  let checking=$state(false);
  const schema=$derived({ddl,version,rules});

  async function inspect() {
    checking=true;
    error="";
    try {
      const valid=await api.send("inspect",{schema,existing:!create});
      warning=valid.warning ?? "";
      tables=valid.tables;
    }catch(e){error=message(e);}finally{checking=false;}
  }
  function change(table:string,column:string,merge:Merge) {
    rules=rules.filter(r=>r.table!==table || r.column!==column);
    if(merge!=="register") rules=[...rules,{table,column,merge}];
    edited=true;
  }
  function updateSchema() {
    edited=true;
    rules=[];
    error="";
  }
</script>

<div class="inline heading">
  <Button class="small" disabled={busy||checking} icon={ArrowLeft} onclick={()=>{if(tables) tables=undefined; else cancel();}}>Back</Button>
  <h3>{!create?"Review shared schema":tables?"Choose merge rules":file?"Import SQLite":"New database"}</h3>
</div>
{#if !tables}
  {#if create}
    <div class="identity">
      <label>Database name<input placeholder="Project tracker" data-focus bind:value={name} oninput={()=>edited=true} maxlength="120"/></label>
      <label>Version<input type="number" min="1" max="4294967295" bind:value={version} oninput={()=>edited=true}/></label>
    </div>
  {:else}
    <strong><bdi>{name}</bdi> · v{version}</strong>
  {/if}
  {#if file || !create}
    <p class="notice"><FileCheck2 size={16}/> Review this SQL before opening it. Only continue if you trust its source. The schema will run in this browser.</p>
  {:else}
    <p>Write the tables, views, indexes and triggers for your app. Add data after creating the database. New versions have separate histories.</p>
  {/if}
  <label>Schema SQL
    <textarea class="code" rows="10" spellcheck="false" autocapitalize="none" readonly={!create || !!file}
      bind:value={ddl} oninput={updateSchema}></textarea>
  </label>
  {#if !create && rules.length}
    <div class="rules">
      {#each rules as rule}<div><code>{rule.table}.{rule.column}</code><b>{mergeInfo[rule.merge].label}</b></div>{/each}
    </div>
  {/if}
{:else}
  <p>{create?"Every column starts as a register. Choose how simultaneous changes should combine.":"Review how concurrent edits combine. These rules must match on every device."}</p>
  <SchemaView {schema} {tables} change={create?change:undefined} showSql={false}/>
{/if}
{#if tables && warning}
  <div class="notice warning" role="status">
    <strong>Some changes won’t work in this version.</strong>
    <p>{warning}</p>
    <p>You can still open the database. Anyone who can edit it can correct the trigger under <b>Schema → New schema version</b>.</p>
  </div>
{/if}
{#if error}<div class="notice error" role="alert">{error}</div>{/if}
<div class="footer">
  <small>{file?"Only the table data and approved schema sync.":create?"The schema and merge rules will sync with this space.":"Shared with this space"}</small>
  {#if tables}
    <Button icon={Check} class="primary" disabled={busy} onclick={()=>submit({name:name.trim(),schema},file)}>{!create?"Open database":file?"Import database":"Create database"}</Button>
  {:else}
    <Button class="primary" icon={TableProperties} disabled={!name.trim()||!ddl.trim()||!Number.isInteger(version)||version<1||busy||checking} onclick={inspect}>
      {checking?"Checking…":create?"Check schema":"Review merge rules"}<ArrowRight size={15}/>
    </Button>
  {/if}
</div>

<style>
  .heading{gap:12px}.identity{display:grid;grid-template-columns:1fr 105px;gap:12px}
  .identity label{min-width:0}.notice :global(svg){margin-right:5px}
  .notice.warning{display:grid;gap:8px;background:#fff7e2}.notice p{margin:0}
  textarea.code{font:13px/1.65 ui-monospace,monospace;min-height:180px;max-height:45dvh;tab-size:2;background:#f8faff;color:#20395e}
  .footer{display:flex;align-items:center;justify-content:space-between;gap:12px}
  .footer small{max-width:390px;color:var(--muted)}
  .rules{display:grid;grid-template-columns:repeat(auto-fit,minmax(160px,1fr));gap:7px}
  .rules div{padding:8px 11px;border-radius:10px;background:#f6f8fd;display:grid;font-size:12px}
  code,bdi{overflow-wrap:anywhere}.rules b{color:var(--blue)}
  @media(max-width:520px){.identity{grid-template-columns:1fr 82px;gap:8px}.footer{flex-direction:column;align-items:stretch}.heading h3{font-size:15px}}
</style>
