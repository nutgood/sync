
<script lang="ts">
  import { Laptop, Smartphone, GitFork, RefreshCw } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import { type Version,type Command,fullPath,space } from "./model";
  import Versions from "./Versions.svelte";
  let {lab}:{lab:Lab}=$props();
  let file=$state("");
  let node=$state("");
  let a=$state("Change the meeting to 11.");
  let b=$state("Meet at the studio at noon.");
  let versions=$state<Version[]>([]);
  let stages=$derived(space(lab.current?.devices[0],lab.current!.home)?.nodes??[]);
  let files=$derived(stages.filter(n=>n.kind==="File"&&!n.deleted));
  let selected=$derived(files.find(n=>n.id===file)??files.find(n=>n.name==="welcome.txt")??files[0]);
  let path=$derived(selected?fullPath(selected,stages):"");
  let fresh=$derived(selected?.version&&versions.some(v=>v.id===selected?.version&&v.head));
  async function review(fork=false){
    if(!selected)return;
    const commands:Command[]=[];
    if(fork)commands.push(
      ...lab.connections(true),...lab.reconcile(),
      ...lab.connections(false),
      {op:"put",path,text:a},{op:"put",path,device:1,text:b},
      ...lab.connections(true),...lab.reconcile()
    );
    commands.push({op:"versions",node:selected.id});
    const id=selected.id;
    const values=await lab.run(fork?"Create two offline revisions":"Load revision history",commands,fork);
    if(values){
      node=id;versions=values.at(-1)!.versions as Version[];
      lab.pane="database";lab.selectedTable="version";lab.queryMode=false;
      lab.focusKey=lab.current!.tables.version.rows.find(r=>r.fields?.version_id===versions[0]?.id)?.key??"";
    }
  }
</script>
<div class="stack">
  <div class="row bottom">
    <label class="control grow"><span>Studio file</span>
      <select value={selected?.id} onchange={e=>{file=e.currentTarget.value;versions=[]}}>
        {#each files as n}<option value={n.id}>{fullPath(n,stages)}</option>{/each}
      </select>
    </label>
    <button class="btn" onclick={()=>review()} disabled={!selected}><RefreshCw size={14}/>Load versions</button>
    <button class="btn primary" onclick={()=>review(true)} disabled={!selected||!lab.current?.up}><GitFork size={15}/>Create conflicting edits</button>
  </div>
  <div class="split">
    <label class="control"><span class="row"><Laptop size={14}/>Laptop revision</span><textarea maxlength="12000" rows="2" bind:value={a}></textarea></label>
    <label class="control"><span class="row"><Smartphone size={14}/>Phone revision</span><textarea maxlength="12000" rows="2" bind:value={b}></textarea></label>
  </div>
  {#if selected}
    <p class="hint">Both devices sync first, save different copies of <strong>{path}</strong> offline, then reconnect. Read each version before deciding which to keep.</p>
    {#if node===selected.id&&versions.length}
      {#if !fresh}<p class="tip warn">The current file changed. Load versions again to review the latest heads.</p>
      {:else}<Versions {lab} device={0} space={lab.current!.home} {node} bind:versions/>{/if}
    {/if}
  {:else}<p class="tip">Create a file in Studio to begin this experiment.</p>{/if}
</div>
