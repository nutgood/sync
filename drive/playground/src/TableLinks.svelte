<script lang="ts">
  import { Database } from "@lucide/svelte";
  import type {Lab} from "./lab.svelte";
  let {lab,tables}:{lab:Lab;tables:(string|[string,string?])[]}=$props();
</script>

<div class="row small db-links" aria-label="Related tables">
  <span class="muted"><Database size={13}/> Inspect</span>
  {#each tables as t}
    {const table=$derived(typeof t==="string"?t:t[0])}
    <button class="chip" onclick={()=>lab.reveal(table,typeof t==="string"?"":t[1],true)}>
      {table}<span>{lab.current?.tables[table]?.rows.length??0}</span>
    </button>
  {/each}
</div>
<style>
  .db-links .muted{display:flex;gap:6px;align-items:center;margin-right:2px}
  .chip{font:11.5px/1.5 var(--mono);display:inline-flex;align-items:center;gap:8px}
  .chip span{opacity:.7;font-size:10px}
</style>
