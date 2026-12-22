<script lang="ts">
  import type { Bridge } from "./bridge";
  import { saveBlob } from "./common";
  import type { DialogTask } from "./dialogTask.svelte";
  import type { Pending } from "./types";
  import Button from "./ui/Button.svelte";

  let {bridge,p,task}: {bridge:Bridge; p:Pending; task:DialogTask} = $props();
  let files = $state.raw<{name:string; data:Blob}[]>([]);

  async function recover() {
    const batch = await bridge.call("exportPending",{space:p.space,intent:p.intent});
    // A browser may block multiple downloads from a single click.
    if (batch.length === 1) saveBlob(batch[0].data,batch[0].name);
    else files = batch;
  }
</script>

{#if files.length}
  {#each files as file}
    <Button class="small" disabled={task.busy} onclick={() => saveBlob(file.data,file.name)}>Save <bdi>{file.name}</bdi></Button>
  {/each}
{:else if p.staged}
  <Button class="small" disabled={task.busy} onclick={() => task.run(recover)}>Export</Button>
{/if}
