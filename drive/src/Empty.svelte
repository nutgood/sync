<script lang="ts">
  import { HardDriveDownload } from "@lucide/svelte";
  import { CloudUpload, FilePlus2, FolderOpen, FolderPlus, History, MailOpen, Search, Star, Trash2, UsersRound } from "@lucide/svelte";
  import type { View } from "./model";
  import Button from "./ui/Button.svelte";

  let {view, first, encrypted, canWrite, add, samples, join}: {
    view: View | "search"; first: boolean; encrypted: boolean; canWrite: boolean; add: () => void; samples: () => void; join: () => void;
  } = $props();

  const emptyViews = {
    drive: [FolderOpen,"This folder is empty","Drop files here or use the Upload button."],
    recent: [History,"No recent files","Files are listed here by their last modified date."],
    starred: [Star,"No starred items","Use the menu on a file or folder to add a star."],
    offline: [HardDriveDownload,"No offline files yet","Choose “Make available offline” on a file or folder, or “Keep database offline” in App data."],
    shared: [UsersRound,"Nothing shared yet","Open a private invitation or share an item from My drive."],
    trash: [Trash2,"Trash is empty","Items you remove from your drive appear here."],
    search: [Search,"No matches","Try a different file or folder name."],
  } as const;
  const [Icon, title, help] = $derived(emptyViews[view]);
</script>

{#if first && canWrite}
  <section class="empty welcome">
    <div class="folder-art" aria-hidden="true">
      <span class="art-back"></span><span class="art-page"></span><span class="art-photo"></span>
      <span class="art-front"><CloudUpload size={32} strokeWidth={1.8}/></span>
    </div>
    <h2>Your drive is ready</h2>
    {#if encrypted}
      <p>Drop files or folders here. Your browser encrypts<br class="wide-only"/> everything before it leaves this device.</p>
    {:else}
      <p>Drop files or folders here. The host can read<br class="wide-only"/> files, names and history in this space.</p>
    {/if}
    <div class="button-group">
      <Button class="primary" icon={CloudUpload} onclick={add}>Upload files</Button>
      <Button icon={FilePlus2} onclick={samples}>Add sample files</Button>
    </div>
  </section>
{:else}
  <section class="empty">
    <div class="symbol"><Icon size={30}/></div><h2>{title}</h2>
    {#if view !== "drive" || canWrite}<p>{help}</p>{/if}
    {#if canWrite && view === "drive"}<Button icon={FolderPlus} onclick={add}>Upload files</Button>{/if}
    {#if view === "shared"}<Button icon={MailOpen} onclick={join}>Open an invitation</Button>{/if}
  </section>
{/if}
