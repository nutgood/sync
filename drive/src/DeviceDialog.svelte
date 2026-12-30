<script lang="ts">
  import { onMount } from "svelte";
  import { Laptop, RefreshCw } from "@lucide/svelte";
  import Modal from "./ui/Modal.svelte";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import CopyButton from "./ui/CopyButton.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import Pairing from "./Pairing.svelte";
  import { DialogTask } from "./dialogTask.svelte";
  import { date, short } from "./common";
  import { message } from "./bridge";
  import type { Devices, PairKey, PairRequest } from "./types";
  import type { SheetProps } from "./content";

  let { bridge, account, close, success, changed, resetAt }: SheetProps & { account: string; resetAt?: number | null } = $props();
  let devices = $state.raw<Devices>();
  let revoke = $state.raw<Devices["known"][number]>();
  const task = new DialogTask();
  let generation = 0;

  async function load() {
    const current = ++generation;
    const result = await bridge.call("devices");
    if (current === generation) devices = result;
  }

  onMount(() => {
    void task.run(load);
    return bridge.on(e => {
      if (e.type === "enrollment") void load().catch(err => task.error = message(err));
    });
  });

  function approve(request: PairRequest, key?: PairKey) {
    void task.run(async () => {
      if (key) await bridge.call("approve", {request, key});
      else await bridge.call("decline", {request: request.enrollmentId});
      success(key ? "Device approved" : "Request declined");
      changed();
      await load();
    });
  }

  async function cancelReset() {
    await bridge.call("cancelReset");
    success("Account reset cancelled");
    changed();
    close();
  }

  async function remove() {
    if (!revoke) return;
    try {
      const {unrotated, withoutHolder = 0, incomplete, unrecoverable} = await bridge.call("revoke", {device:revoke.id});
      const warnings: string[] = [];
      if (unrecoverable) warnings.push("Your recovery key could not open some app data. Keep any device that can still open it.");
      if (withoutHolder && !unrecoverable) warnings.push("No active device can update some app keys. Use account recovery to restore write access.");
      if (unrotated > withoutHolder) warnings.push("Some app keys will update when a device with access syncs.");
      if (incomplete) warnings.push("Some spaces still need to update. Drive will try again on the next sync.");
      if (warnings.length) task.error = "Device removed. " + warnings.join(" ");
      else success("Device removed");
    } finally {
      revoke = undefined;
      changed();
      await load();
    }
  }
</script>

<Modal title="Devices" onClose={close} busy={task.busy} class="manage-dialog">
  {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
  {#if revoke}
    <p>Remove <strong><bdi>{revoke.label}</bdi></strong> from your account? This device loses access to future updates. It may keep local copies and will need approval to rejoin.</p>
    {#if revoke.recoveryUnavailable}
      <p role="alert" class="notice error">This device may be the only one that can open some app data. Your recovery key could not open it. Save a copy of that data before you remove this device.</p>
    {/if}
    <div class="modal-actions">
      <Button disabled={task.busy} onclick={() => revoke = undefined}>Cancel</Button>
      <Button class="danger" disabled={task.busy} onclick={() => task.run(remove)}>Remove device</Button>
    </div>
  {:else}
    {#if resetAt}
      <div class="notice error" role="alert">
        <strong>Account reset scheduled for {date(resetAt, true)}</strong>
        <p>You’ll lose access to your files on that date. Cancel the reset to keep your account and files.</p>
        {#if devices?.canRemove}
          <Button disabled={task.busy} onclick={() => task.run(cancelReset)}>Cancel account reset</Button>
        {:else if devices}
          <p>Open Drive on a device with the primary account key to cancel the reset.</p>
        {/if}
      </div>
    {/if}
    <div class="section-line"><h3>Pairing requests</h3>
      <IconButton label="Refresh devices" disabled={task.busy} onclick={() => task.run(load)}><RefreshCw size={16}/></IconButton>
    </div>
    {#if !devices && task.busy}<Spinner/>{/if}
    {#if devices?.canRemove === false}
      <p>To approve or remove devices, open Drive on a device with the primary account key.</p>
    {:else if devices?.canApprove === false}
      <p>Devices can sign in to server-readable spaces without pairing.</p>
    {:else if devices?.pending.length === 0}
      <p>Sign in on another device, then choose “Pair with another device”.</p>
    {/if}
    {#each devices?.pending ?? [] as d (JSON.stringify(d))}
      <Pairing req={d} disabled={task.busy} act={approve}/>
    {/each}
    {#if devices?.revoking}
      <div role="alert" class="notice error">
        Some device removal steps are still pending. Sync will retry key updates. Check here again before relying on removal.
      </div>
    {/if}
    <h3>Connected devices</h3>
    {#each devices?.known ?? [] as d (d.id)}
      <div class="activity-row">
        <Laptop size={20}/><div class="grow"><strong><bdi>{d.label || d.clientId}</bdi></strong>
          <p>{#if d.clientId !== "drive-web"}<bdi>{d.clientId}</bdi> · {/if}{short(d.id)}</p>
        </div>
        {#if d.current}
          <span class="muted">This device</span>
        {:else if devices?.canRemove !== false}
          <Button class="small red" disabled={task.busy} onclick={() => revoke = d}>Remove</Button>
        {/if}
      </div>
    {/each}
    {#if devices?.enrollmentService}
      <h3>Server enrollment</h3>
      <p>Your server can give new devices access to server-readable spaces when you sign in. It cannot unlock encrypted spaces.</p>
    {/if}
    <div class="vertical">
      <h3>Account ID</h3><code class="verify-code">{account}</code>
      <CopyButton text={account} label="Copy account ID"/>
    </div>
  {/if}
</Modal>
