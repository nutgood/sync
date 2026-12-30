<script lang="ts">
  import { onMount } from "svelte";
  import { Check, RotateCw, ShieldCheck } from "@lucide/svelte";
  import Modal from "./ui/Modal.svelte";
  import SyncActivity from "./SyncActivity.svelte";
  import { writeStage, type Transfers } from "./transfers";
  import Button from "./ui/Button.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import { DialogTask } from "./dialogTask.svelte";
  import { date, readable } from "./common";
  import PendingExport from "./PendingExport.svelte";
  import { message } from "./bridge";
  import { writable } from "./model";
  import { reloadAnyway } from "./release";
  import type { Checkpoint, Pending, Space, SyncStatus } from "./types";
  import type { SheetProps } from "./content";

  let { bridge, close, space, spaces, status, changed, success, paused, summary, traffic }: SheetProps & {
    space: Space; spaces: Map<string,Space>; status: SyncStatus | null; paused: boolean; summary: string; traffic: Transfers;
  } = $props();
  let queue = $state.raw<Pending[]>();
  let cancel = $state.raw<Pending>();
  let snapshots = $state.raw<Checkpoint[]>();
  let checkpointError = $state("");
  let loadNumber = 0;
  let persistence = $state("Checking…");
  const task = new DialogTask();
  const tabs = $derived(bridge.tabs);
  const updates = $derived(status?.updateRequired.length ?? 0);
  const incomplete = $derived(status?.historyIncomplete ?? []);
  const needsHistory = $derived(incomplete.includes(space.id));
  const needsUpdate = $derived(status?.updateRequired.includes(space.id));

  function pendingReason(p: Pending) {
    switch (p.blocked) {
      case "not_member": return "You no longer have access";
      case "not_writer": return "You now have view-only access";
      case "not_admin": return "Only an admin can make this change";
      case "quota_exceeded": return "The owner’s storage is full";
      case "destination_unreachable": case "not_found": return "Destination moved or deleted";
      case "destination_discarded": return "This file or its folder was permanently deleted";
      case "confirmation_expired": return "Older sync history expired before this change could be verified. Check the current file before applying it again";
      case "document_conflict": return "The document or its base revision is unavailable";
      case "restore_expired": return "This item was permanently deleted before the restore could sync";
      case "dependency_unavailable": return "This change needs an earlier file or folder that could not sync";
      case "write_conflict": return "The server received this change, but it could not be verified in the current version";
      case "history_changed": return "Membership changed without sharing history. Export this change before discarding it";
      case "key_not_held": case "stale_keyring": return "Waiting for a new encryption key";
      case "batch_too_large": return "Change exceeds the server’s size limit";
      case "signin_required": case "unauthorized": return "Sign in again to continue";
      case "rate_limited": return "Waiting for the server";
      case null: {
        const previous = queue?.find(other => !other.recoveryOnly && other.space === p.space && other.intent < p.intent);
        return writeStage(p, previous, status, paused, traffic, spaces.get(p.space)?.confidentiality==="e2ee");
      }
      default: return "Couldn’t sync this change";
    }
  }

  async function checkStorage() {
    try {
      const granted = await navigator.storage?.persisted?.();
      persistence = granted === undefined ? "Unknown" : granted ? "Granted" : "Not granted";
    } catch { persistence = "Unknown"; }
  }

  let queueRequest = 0;
  async function loadQueue() {
    const request = ++queueRequest;
    const items = await bridge.call("pending");
    if (request !== queueRequest) return;
    queue = items;
    if (cancel) {
      const selected = cancel;
      cancel = items.find(p => p.space === selected.space && p.intent === selected.intent && p.state !== "sent");
    }
  }

  async function load() {
    const id = ++loadNumber;
    await loadQueue();
    // Reading local writes must work even if the checkpoint server is offline.
    void bridge.call("checkpoints", {space:space.id}).then(list => {
      if (id === loadNumber) { snapshots = list; checkpointError = ""; }
    }).catch(e => { if (id === loadNumber) checkpointError = message(e); });
  }

  onMount(() => {
    void checkStorage();
    void task.run(load);
    // An upload can finish or lose permission while this dialog is open.
    // Refresh local writes independently of the network checkpoint list.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const off = bridge.on(e => {
      if (e.type !== "changed" && e.type !== "status" && e.type !== "alert") return;
      timer ??= setTimeout(() => {
        timer = undefined;
        void loadQueue().catch(err => task.error = message(err));
      }, 150);
    });
    return () => { off(); clearTimeout(timer); };
  });

  async function discard() {
    if (!cancel) return;
    await bridge.call("cancel", {space:cancel.space, intent:cancel.intent});
    cancel = undefined;
    changed();
    await load();
  }

  async function retry() {
    try {
      await bridge.call("retry");
      await bridge.call("sync");
    } finally {
      changed();
      await load();
    }
  }

  async function checkpoint() {
    const seq = await bridge.call("checkpoint", {space:space.id});
    success("Created checkpoint at revision " + seq);
    changed();
    await load();
  }
</script>

<Modal title="Sync details" onClose={close} busy={task.busy} class="manage-dialog">
  {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
  {#if cancel}
    {#if cancel.staged>1}
      <p>Discard all {cancel.staged} files in this upload? You may lose the only local copies.</p>
    {:else}
      <p>Discard the unsynced change “<bdi>{cancel.label}</bdi>”? Its local data may be lost.</p>
    {/if}
    <div class="modal-actions">
      <Button disabled={task.busy} onclick={() => cancel = undefined}>Keep</Button>
      <Button class="danger" disabled={task.busy} onclick={() => task.run(discard)}>Discard change</Button>
    </div>
  {:else}
    <SyncActivity {summary} {traffic} {status} {paused}/>
    {#if status?.storageFull}
      <div class="notice" role="alert">
        Browser storage is full, so sync is paused. Remove offline copies you don’t need, or free space on this device.
        Don’t clear this site’s data: your unsynced changes are only here. Sync will retry on its own.
      </div>
    {/if}
    {#if status?.documentErrors?.length}
      <div class="notice" role="alert">
        Sync could not read a document in {status.documentErrors.includes(space.id) ? "this space" : "another space"} on this device.
        Your local changes are still here. Sync will retry in a minute.
      </div>
    {/if}
    {#if status?.waitingForMemory?.length}
      <div class="notice" role="alert">
        Sync needs more memory to read a document in {status.waitingForMemory.includes(space.id) ? "this space" : "another space"}.
        Close other tabs or apps to free memory. Sync will retry in a minute.
      </div>
    {/if}
    {#if incomplete.length}
      <div class="notice" role="alert">
        {#if incomplete.length === 1}
          This browser can’t verify all earlier changes in {needsHistory ? "this space" : "another space"}.
        {:else}
          This browser can’t verify all earlier changes in {incomplete.length} spaces{needsHistory ? ", including this one" : ""}.
        {/if}
        This prevents the browser from checking or creating checkpoints there. It does not block file transfers. Drive will retry.
        If this continues, save unsent changes and check your files on another device before pairing a fresh browser.
      </div>
    {/if}
    {#if updates}
      <div class="notice" role="alert">
        {#if updates === 1}
          {needsUpdate ? "This space" : "Another space"} needs a newer version of Drive.
        {:else}
          {updates} spaces need a newer version of Drive{needsUpdate ? ", including this one" : ""}.
        {/if}
        {#if $tabs > 1}
          Save your work and close the other Drive {$tabs === 2 ? "tab" : "tabs"} before reloading this one.
        {:else}
          Save your work and reload this tab.
        {/if}
        Keep your browser data.
        If the warning remains, ask your host to update Drive.
      </div>
    {/if}
    <div class="section-line"><h3>On this device</h3>
      {#if updates && $tabs === 1}
        <Button icon={RotateCw} class="small" disabled={task.busy} onclick={() => reloadAnyway(null)}>Reload Drive</Button>
      {:else if updates}
        <span>{$tabs} tabs open</span>
      {:else}
        <Button icon={RotateCw} class="small" disabled={task.busy || paused || !!traffic.checking} onclick={() => task.run(retry)}>Retry sync</Button>
      {/if}
    </div>
    <p>Persistent storage · {persistence}</p>
    {#if persistence === "Unknown" || persistence === "Not granted"}
      <p class="notice">Your browser may delete unsynced changes when storage runs low. Keep a separate copy until sync finishes.</p>
    {/if}
    {#if status?.faults}<div class="notice error">Sync is paused in {status.faults} spaces after a verification problem.</div>{/if}
    {#if queue?.length === 0}<p class="inline"><Check size={17}/>No pending changes</p>{/if}
    {#each queue ?? [] as p (p.space + p.intent)}
      <div class="activity-row">
        <div>
          <strong><bdi>{p.label.replace(/^write /,"Save ").replace(/^upload /,"Upload ").replace(/^mkdir /,"Create folder ")}</bdi></strong>
          <p>{pendingReason(p)}{p.bytes && !p.recoveryOnly ? " · " + readable(p.bytes) + " remaining" : ""}</p>
          {#if p.recoveryOnly}<p>Other changes can still sync.</p>{/if}
          {#if p.staged && (p.blocked || status?.updateRequired.includes(p.space))}<p>Export a copy before discarding this change.</p>{/if}
        </div>
        <div class="button-group">
          <PendingExport {bridge} {task} {p}/>
          <Button class="small red" disabled={task.busy || p.state === "sent"} onclick={() => cancel = p}>Discard</Button>
        </div>
      </div>
    {/each}
    <section class="vertical">
      <h3>Checkpoints for {space.root?.name || "this drive"}</h3>
      <p>A signed snapshot helps new devices open this drive after older sync records expire. A checkpoint covers this space only. Shared items have separate checkpoints.</p>
      <p>Last verified revision {space.seq} · Keyring {space.keyring}</p>
      {#if checkpointError}<p class="notice">Could not refresh checkpoints. {checkpointError}</p>{/if}
      {#if snapshots?.length === 0}<p>No checkpoints yet.</p>{/if}
      {#each snapshots ?? [] as c (c.seq)}
        <div class="activity-row">
          <div><strong>Revision {c.seq}</strong><p>{date(c.signed, true)}</p></div>
          {#if c.objections}<span class="red">{c.objections} objections</span>{:else}<ShieldCheck size={18}/>{/if}
        </div>
      {/each}
      {#if writable(space)}
        <Button icon={ShieldCheck} disabled={task.busy || needsHistory} onclick={() => task.run(checkpoint)}>Create checkpoint</Button>
      {/if}
    </section>
    {#if task.busy}<div class="inline"><Spinner/>Checking sync…</div>{/if}
  {/if}
</Modal>
