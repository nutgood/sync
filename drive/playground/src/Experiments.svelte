
<script lang="ts">
  import type { Lab } from "./lab.svelte";
  import Offline from "./Offline.svelte";
  import Conflict from "./Conflict.svelte";
  import Sql from "./Sql.svelte";
  let {lab}:{lab:Lab}=$props();
  const experiments=[["offline",Offline],["history",Conflict],["sql",Sql]] as const;
</script>

{#each experiments as [name,Experiment]}
  <fieldset class="exercises" hidden={lab.scene!==name} disabled={!!lab.busy}>
    <Experiment {lab}/>
  </fieldset>
{/each}
