
<script lang="ts">
  import type { Lab } from "./lab.svelte";
  import Sql from "./Sql.svelte";
  let {lab}:{lab:Lab}=$props();
  const experiments=[["sql",Sql]] as const;
</script>

{#each experiments as [name,Experiment]}
  <fieldset class="exercises" hidden={lab.scene!==name} disabled={!!lab.busy}>
    <Experiment {lab}/>
  </fieldset>
{/each}
