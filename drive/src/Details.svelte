<script lang="ts">
  import Modal from "./ui/Modal.svelte";
  import FileIcon from "./ui/FileIcon.svelte";
  import Privacy from "./ui/Privacy.svelte";
  import { date, readable, short } from "./common";
  import { target } from "./model";
  import type { Item, Space } from "./types";

  let { file, spaces, close }: { file: Item; spaces: Map<string, Space>; close: () => void } = $props();
  const at = $derived(target(file));
  const space = $derived(spaces.get(at.space));
</script>

<Modal title="Details" onClose={close}>
  <div class="inline"><FileIcon entry={file}/><strong><bdi>{file.name}</bdi></strong></div>
  {#if file.hiddenByParent}<p>This share is inside a folder in Trash. Restore the folder to see it in your drive, or use Manage access to revoke access.</p>{/if}
  {#if file.discarded && file.mount}<p>This shortcut was removed from Trash. You can still manage access here or restore the shortcut to your drive.</p>{/if}
  {#if space?.unavailable}<p class="notice">{space.unavailable}</p>{/if}
  <dl class="properties">
    <dt>Type</dt><dd>{file.kind === "document" ? "Collaborative document" : file.media || file.kind}</dd>
    {#if file.kind === "file"}
      <dt>Size</dt><dd>{readable(file.size)}</dd>
      <dt>Modified</dt><dd>{date(file.modified, true)}</dd>
    {/if}
    <dt>Your access</dt><dd>{space?.role || "Unavailable"}</dd>
    {#if space?.confidentiality}<dt>Storage</dt><dd><Privacy profile={space.confidentiality}/></dd>{/if}
    <dt>Space</dt><dd>{short(at.space)}</dd>
    <dt>Item ID</dt><dd>{short(at.node)}</dd>
    {#if file.version}<dt>Version</dt><dd>{short(file.version)}</dd>{/if}
  </dl>
</Modal>
