<script lang="ts">
  import { onMount } from "svelte";
  import { Download } from "@lucide/svelte";
  import { date, readable, short } from "./common";
  import { download, type SheetProps } from "./content";
  import { DialogTask } from "./dialogTask.svelte";
  import { target } from "./model";
  import type { Item, Version } from "./types";
  import Button from "./ui/Button.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let {bridge,file,canEdit,close,changed,success}: SheetProps & {file:Item; canEdit:boolean} = $props();
  let versions = $state.raw<Version[]>();
  let chosen = $state.raw<Version>();
  const task = new DialogTask();

  onMount(() => {
    void task.run(async () => { versions = await bridge.call("versions",target(file)); });
  });
  function reveal(panel: HTMLDivElement) {
    panel.scrollIntoView({block:"nearest"});
  }
  async function restore() {
    if (!chosen) return;
    await bridge.call("restore",{...target(file),version:chosen.id});
    changed(); success(chosen.seq == null ? "Local copy saved for sync" : "Version restored"); close();
  }
</script>

<Modal title="Version history" onClose={close} busy={task.busy}>
  <p class="single-line">{file.name}</p>
  {#if file.conflict}
    <p class="notice">There are conflicting versions of this file. Download a copy of each to compare them, then choose which version to keep. Earlier versions stay in history while retained.</p>
  {/if}
  {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
  {#if !versions && !task.error}<Spinner/>{/if}
  {#if versions && !versions.length}<p>No retained versions.</p>{/if}
  {#each versions ?? [] as v (v.id)}
    <div class="activity-row">
      <div>
        <strong>{v.current ? "Current version" : v.head ? "Conflicting version" : v.seq ? "Revision " + v.seq : "Local copy"}</strong>
        <p>{date(v.modified,true)} · {readable(v.size)}</p>
        {#if v.service !== null}<p title={v.author}>Service · <bdi>{v.service}</bdi> · {short(v.author)}</p>{/if}
      </div>
      <div class="button-group">
        <Button class="small" icon={Download} disabled={task.busy} onclick={() => task.run(() => download(bridge,file,v))}>Download</Button>
        {#if canEdit && (!v.current || file.conflict)}
          <Button class="small" disabled={task.busy} onclick={() => chosen = v}>{file.conflict ? "Keep" : "Restore"}</Button>
        {/if}
      </div>
    </div>
    {#if chosen === v}
      <div class="notice vertical" role="group" aria-label="Restore this version" {@attach reveal}>
        <span>Make the {readable(v.size)} version from {date(v.modified,true)} current?</span>
        {#if v.seq == null}
          <span>Drive will sync a new copy. You can still review the original in Sync details.</span>
        {/if}
        <div class="button-group">
          <Button class="small" disabled={task.busy} onclick={() => chosen = undefined}>Cancel</Button>
          <Button class="small primary" disabled={task.busy} onclick={() => task.run(restore)}>Confirm restore</Button>
        </div>
      </div>
    {/if}
  {/each}
  {#if versions?.some(v => v.checkpoint)}<p>History on this browser starts with the last recovered checkpoint.</p>{/if}
</Modal>
