<script lang="ts">
  import Modal from "./ui/Modal.svelte";
  import Button from "./ui/Button.svelte";
  import { DialogTask } from "./dialogTask.svelte";
  import { reference } from "./model";
  import type { Item } from "./types";
  import type { SheetProps } from "./content";

  let { bridge, close, changed, success, files }: SheetProps & { files: Item[] } = $props();
  const task = new DialogTask();

  async function trash() {
    try {
      for (const file of files) await bridge.call("trash", {...reference(file), deleted:true});
      close();
      success("Moved to trash");
    } finally { changed(); }
  }
</script>

<Modal title="Move to trash?" onClose={close} busy={task.busy}>
  <p>{#if files.length > 1}{files.length} items{:else}<strong><bdi>{files[0].name}</bdi></strong>{/if} will move to Trash on all devices. You can restore files while their contents are still retained.</p>
  {#if files.some(f => f.mount || f.kind === "folder")}
    <p class="notice">Moving a share to Trash won’t revoke other people’s access. To revoke a link, choose Manage access on the shared item in Trash.</p>
  {/if}
  {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
  <div class="modal-actions">
    <Button disabled={task.busy} onclick={close}>Cancel</Button>
    <Button class="danger" disabled={task.busy} onclick={() => task.run(trash)}>Move to trash</Button>
  </div>
</Modal>
