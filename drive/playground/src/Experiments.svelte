
<script lang="ts">
  import type { Lab } from "./lab.svelte";
  import Offline from "./Offline.svelte";
  import Conflict from "./Conflict.svelte";
  import Devices from "./Devices.svelte";
  import Sharing from "./Sharing.svelte";
  import Spaces from "./Spaces.svelte";
  import Maintenance from "./Maintenance.svelte";
  import Documents from "./Documents.svelte";
  import References from "./References.svelte";
  import Streams from "./Streams.svelte";
  import Transfers from "./Transfers.svelte";
  import Sql from "./Sql.svelte";
  let {lab,visible}:{lab:Lab;visible:boolean}=$props();
  const experiments=[["files",Transfers],["streams",Streams],["references",References],["documents",Documents],["maintenance",Maintenance],["spaces",Spaces],["sharing",Sharing],["devices",Devices],["offline",Offline],["history",Conflict],["sql",Sql]] as const;
</script>

{#each experiments as [name,Experiment]}
  <fieldset class="exercises" hidden={lab.scene!==name} disabled={!!lab.busy}>
    <Experiment {lab} active={visible&&lab.scene===name}/>
  </fieldset>
{/each}
