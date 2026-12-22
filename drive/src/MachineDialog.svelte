<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { Bot, Check, FileText, Folder, ListChecks, Plus, RefreshCw, ShieldCheck } from "@lucide/svelte";
  import { date, readable, short } from "./common";
  import type { SheetProps } from "./content";
  import { DialogTask } from "./dialogTask.svelte";
  import { target } from "./model";
  import { ROOT, type Id, type Inventory, type Item, type ServiceAccess, type ServiceAccount } from "./types";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let { bridge, close, changed, file, success }: SheetProps & { file?: Item } = $props();
  let space = $state(untrack(() => file?.mount ?? (file?.id === ROOT ? file.space : undefined)));
  const task = new DialogTask();
  let accounts = $state.raw<ServiceAccount[]>();
  let services = $state.raw<ServiceAccess[]>();
  let adding = $state(false);
  let label = $state("Folder inventory");
  let role = $state<"reader" | "writer">("reader");
  let minutes = $state(60);
  let checkpoint = $state(false);
  let limit = $state(16);
  let confirm = $state.raw<ServiceAccount>();
  let output = $state.raw<{ id: Id; data: Inventory }>();
  let signed = $state.raw<{ id: Id; seq: number }>();
  let now = $state(Date.now());

  async function load() {
    if (!file) accounts = await bridge.call("serviceAccounts");
    else services = space ? await bridge.call("services", { space }) : [];
  }

  onMount(() => {
    void task.run(load);
    const timer = setInterval(() => now = Date.now(), 5000);
    return () => clearInterval(timer);
  });

  async function grant() {
    if (!file) return;
    try {
      const request = space ? {space, node:ROOT} : target(file);
      const result = await bridge.call("grantService", {
        ...request, label:label.trim(), role, minutes, checkpoint:role === "writer" && checkpoint,
        limit:role === "writer" && limit ? limit * 1024 * 1024 : null,
      });
      space = result.space;
      adding = false;
      role = "reader";
      checkpoint = false;
      limit = 16;
      label = "Folder inventory";
      await load();
    } finally {
      // A newly shared folder may have been promoted even if a later request failed.
      changed();
    }
  }

  async function run(service: ServiceAccess, save: boolean) {
    if (!space) return;
    output = undefined;
    const data = await bridge.call("runService", {space, account:service.id, save});
    output = {id:service.id, data};
    if (save) changed();
  }

  async function sign(service: ServiceAccess) {
    if (!space) return;
    signed = undefined;
    const seq = await bridge.call("serviceCheckpoint", {space, account:service.id});
    signed = {id:service.id, seq};
    changed();
  }

  async function remove() {
    if (!confirm) return;
    const account = confirm.id;
    if (file && space) await bridge.call("removeService", {space, account});
    else if (!file) await bridge.call("revokeService", {account});
    else return;
    confirm = undefined;
    output = undefined;
    signed = undefined;
    changed();
    success(file ? "Service access removed" : "Service account revoked");
    await load();
  }
</script>

<Modal title={file ? "Service access" : "Service accounts"} class="manage-dialog" onClose={close} busy={task.busy}>
  {#if file}<div class="share-name"><Folder size={18}/><bdi>{file.name}</bdi></div>{/if}
  {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
  {#if confirm}
    <div class="identity"><Bot size={20}/><strong><bdi>{confirm.label || "Service"}</bdi></strong></div>
    <code class="verify-code">{confirm.id}</code>
    <p>{file
      ? "Remove this service from the folder and its subfolders? The service keeps any copies it already read."
      : "Revoke this service account everywhere? All its sessions will end. It keeps any copies it already read."}</p>
    <div class="modal-actions">
      <Button disabled={task.busy} onclick={() => confirm = undefined}>Cancel</Button>
      <Button disabled={task.busy} class="danger" onclick={() => task.run(remove)}>{file ? "Confirm removal" : "Revoke everywhere"}</Button>
    </div>
  {:else if !file}
    <p>Each service has its own keys and permissions. To try a service, open a folder’s menu and choose <strong>Service access</strong>.</p>
    <div class="section-line">
      <h3>Registered services</h3>
      <IconButton label="Refresh service accounts" disabled={task.busy} onclick={() => task.run(load)}><RefreshCw size={16}/></IconButton>
    </div>
    {#if accounts?.length === 0}<p>No registered services.</p>{/if}
    {#each accounts ?? [] as account (account.id)}
      <div class="activity-row">
        <Bot size={20}/>
        <div class="grow">
          <strong><bdi>{account.label}</bdi></strong>
          <p title={account.id}>{short(account.id)}{account.local ? " · Running here" : ""}</p>
        </div>
        <Button class="small red" disabled={task.busy} onclick={() => confirm = account}>Revoke account</Button>
      </div>
    {/each}
  {:else if services && (services.length === 0 || adding)}
    <div class="intro">
      <span><ListChecks size={22}/></span>
      <div>
        <h3>Folder inventory</h3>
        <p>Give a separate service account access to this folder and its contents. It can list items and, with write access, save a report.</p>
      </div>
    </div>
    {#if !space}
      <p>This creates a share with a new version history. Folders containing an existing share can’t be separated.</p>
    {/if}
    <form class="vertical" onsubmit={e => { e.preventDefault(); void task.run(grant); }}>
      <label>Service name<input bind:value={label} disabled={task.busy} required maxlength="32" autocomplete="off"/></label>
      <div class="fields">
        <label>Access
          <select bind:value={role} disabled={task.busy}>
            <option value="reader">Can view</option>
            <option value="writer">Can write</option>
          </select>
        </label>
        <label>Expires in
          <select bind:value={minutes} disabled={task.busy}>
            <option value={15}>15 minutes</option><option value={60}>1 hour</option><option value={1440}>24 hours</option>
          </select>
        </label>
      </div>
      {#if role === "writer"}
        <label>Writer limit
          <select bind:value={limit} disabled={task.busy}>
            <option value={1}>1 MB</option><option value={16}>16 MB</option><option value={64}>64 MB</option>
            <option value={0}>Use the drive quota</option>
          </select>
        </label>
        <label><input type="checkbox" bind:checked={checkpoint} disabled={task.busy}/>Allow this service to sign checkpoints</label>
      {/if}
      <p>Service keys stay in this tab until sign-out or reload. The grant lasts until expiry or removal.</p>
      <div class="modal-actions">
        <Button disabled={task.busy} onclick={() => adding ? adding = false : close()}>Cancel</Button>
        <Button class="primary" icon={Bot} type="submit" disabled={task.busy || !label.trim()}>Grant access</Button>
      </div>
    </form>
  {:else if services}
    <div class="section-line">
      <h3>Connected services</h3>
      <IconButton label="Refresh service access" disabled={task.busy} onclick={() => task.run(load)}><RefreshCw size={16}/></IconButton>
    </div>
    {#each services as service (service.id)}
      {const active = $derived(service.expires > now)}
      <section class="vertical">
        <div class="activity-row">
          <Bot size={20}/>
          <div class="grow">
            <strong><bdi>{service.label || "Service"}</bdi></strong>
            <p title={service.id}>{short(service.id)} · {service.role === "reader" ? "Can view" : "Can write"}{service.role === "writer" && service.limit !== null ? " · " + readable(service.limit) + " limit" : ""}</p>
            <p>{active ? "Expires" : "Expired"} {date(service.expires, true)}</p>
          </div>
          {#if !service.inherited}
            <Button class="small red" disabled={task.busy} onclick={() => confirm = service}>Remove access</Button>
          {/if}
        </div>
        {#if service.inherited}
          <p>Manage access on the parent folder.</p>
        {:else if service.local && active}
          <div class="button-group">
            <Button class="small primary" icon={ListChecks} disabled={task.busy} onclick={() => task.run(() => run(service,false))}>Inspect folder</Button>
            {#if service.role === "writer"}
              <Button class="small" icon={FileText} disabled={task.busy} onclick={() => task.run(() => run(service,true))}>Save report</Button>
              {#if service.checkpoint}
                <Button class="small" icon={ShieldCheck} disabled={task.busy} onclick={() => task.run(() => sign(service))}>Sign checkpoint</Button>
              {/if}
            {/if}
          </div>
          {#if output?.id === service.id}
            {const result = $derived(output.data)}
            <div class="inventory" role="status">
              <strong>{result.truncated ? "First 1,000 items" : result.count + (result.count === 1 ? " item" : " items")} in this folder</strong>
              {#if result.names.length}
                <ul>
                  {#each result.names as name}<li><bdi>{name}</bdi></li>{/each}
                  {#if result.count > result.names.length}<li>…</li>{/if}
                </ul>
              {/if}
              {#if result.report}<div class="done"><Check size={16}/>Saved {result.report}</div>{/if}
            </div>
          {/if}
          {#if signed?.id === service.id}
            <div class="done" role="status"><Check size={16}/>Signed checkpoint at revision {signed.seq}</div>
          {/if}
        {:else if active}
          <p>This service has no active session in this tab.</p>
        {/if}
      </section>
    {/each}
    <div class="modal-actions">
      <Button icon={Plus} disabled={task.busy} onclick={() => adding = true}>Add another service</Button>
      <Button class="primary" disabled={task.busy} onclick={close}>Done</Button>
    </div>
  {/if}
  {#if task.busy}<div class="inline" role="status"><Spinner/>Checking service access…</div>{/if}
</Modal>

<style>
  .intro { display:flex; align-items:flex-start; gap:14px; border-radius:14px; padding:15px; background:#f2f6ff }
  .intro span { flex:none; display:grid; place-items:center; width:42px; height:42px; border-radius:12px; background:#dfebff; color:var(--blue) }
  .intro h3 { margin:3px 0 5px }
  .fields { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:12px }
  .fields label { min-width:0 }
  .identity,.done { display:flex; align-items:center; gap:8px }
  .done { font-weight:560; font-size:13px; color:#0b7656; overflow-wrap:anywhere }
  .inventory { border-radius:11px; background:#f3f6fb; padding:15px; font-size:13px; overflow-wrap:anywhere }
  .inventory ul { list-style:none; margin:8px 0; padding:0; line-height:1.8; color:var(--muted) }
  @media(max-width:380px) { .fields { grid-template-columns:1fr } }
</style>
