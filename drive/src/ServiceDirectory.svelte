<script lang="ts">
  import { ArrowLeft, Bot, ChevronRight, Clipboard, Folder, FolderPlus, HardDrive, KeyRound, Link2, RefreshCw, ShieldCheck } from "@lucide/svelte";
  import { date, grantHistory, laterAccess, readable, short } from "./common";
  import { materialize, target } from "./model";
  import type { SheetProps } from "./content";
  import type { DialogTask } from "./dialogTask.svelte";
  import { ROOT, type Id, type Item, type ServiceAccount, type ServiceDirectory, type ServiceGrant, type ServiceScope, type Space } from "./types";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import ServiceConnect from "./ServiceConnect.svelte";
  import ServiceGrantForm from "./ServiceGrantForm.svelte";

  let {bridge, changed, success, registry, task, refresh, revoke, now}: Omit<SheetProps,"close"> & {
    registry: ServiceDirectory; task:DialogTask; refresh:()=>Promise<void>; revoke:(item:ServiceAccount)=>void; now:number;
  } = $props();
  type Panel = "list" | "connect" | "detail" | "choose" | "grant" | "drive" | "stop" | "remove";
  let panel = $state<Panel>("list");
  let selected = $state<Id>();
  let removed = $state.raw<ServiceScope>();
  const service = $derived(registry.accounts.find(account => account.id === selected));
  let path = $state.raw<Item[]>([]);
  let folders = $state.raw<Item[]>([]);
  let spaces = new Map<Id,Space>();
  const current = $derived(path.at(-1));
  // A renewal extends a narrower grant without adding rights to it.
  const direct = $derived(new Map(service?.grants.filter(g => !g.inherited).map(g => [g.space,g])));
  function missingHistory(space: Id) {
    return service?.policy?.history && direct.get(space)?.history === false;
  }
  function narrower(space: Id) {
    const rule = service?.policy, grant = direct.get(space);
    if (!rule || !grant) return false;
    if (missingHistory(space) || rule.checkpoint && !grant.checkpoint) return true;
    return rule.role === "writer" && (grant.role === "reader" ||
      grant.limit !== null && (rule.limit === null || grant.limit < rule.limit));
  }
  const exceptions = $derived(service?.policy?.roots.filter(root => root.state !== "current" || narrower(root.space)) ?? []);
  const title = $derived(panel === "connect" ? "Connect a service" : panel === "choose" ? "Choose a folder" :
    panel === "drive" ? (service?.policy ? "Renew Drive-wide access" : "Drive-wide access") : panel === "grant" ? "Folder access" : panel === "stop" ? "Stop future access" :
    panel === "remove" ? "Remove access" : service?.label || "Service details");

  function show(next: Panel) { task.error=""; panel=next; }
  function goBack() {
    if (panel==="choose" && path.length) { void task.run(() => browse(path.slice(0,-1))); return; }
    show(panel==="detail" || panel==="connect" ? "list" : panel==="grant" ? "choose" : "detail");
  }
  async function copy(value: string) {
    await navigator.clipboard.writeText(value);
    success("Copied to clipboard");
  }
  async function browse(next:Item[]) {
    const parent = next.at(-1);
    if (!parent) {
      spaces = new Map((await bridge.call("spaces")).spaces.map(s => [s.id,s]));
      folders = [...spaces.values()].flatMap(s => s.owned && !s.parent && !s.fault && s.root?.kind === "folder"
        ? [{ ...s.root, space:s.id }] : []);
    } else {
      const {space,node} = target(parent);
      const entries = await bridge.call("list",{space,parent:node});
      folders = entries.map(e => materialize(e,space,spaces)).filter(e => !e.deleted && !e.moved &&
        e.kind === "folder" && (!e.mount || spaces.get(e.mount)?.owned));
    }
    path=next;
    show("choose");
  }
  async function granted(account:Id | null, label:string, grant:ServiceGrant) {
    if (!service || account !== service.id) return;
    try {
      if (panel==="drive") {
        const renewed = !!service.policy;
        const {error} = await bridge.call("grantDriveService",{account,...grant});
        show("detail");
        await refresh();
        if (error) task.error=error;
        success(exceptions.length ? "Drive rule saved. Some drives have different access" : error ? "Drive rule saved" : renewed ? "Drive access renewed" : "Drive access granted");
        return;
      } else if (current && panel==="grant") {
        await bridge.call("grantService",{...target(current),account,label,...grant});
      } else return;
      success("Service access granted");
      show("detail");
      await refresh();
    } finally { changed(); }
  }
  async function remove() {
    if (!service) return;
    if (panel==="stop") {
      await bridge.call("stopDriveService",{account:service.id});
      success("Future grants stopped on this browser");
    } else if (removed) {
      await bridge.call("removeService",{account:service.id,space:removed.space});
      success("Folder access removed");
    } else return;
    changed();
    show("detail");
    await refresh();
  }
</script>

{#if panel === "list"}
  <div class="lead">
    <div class="badge"><Bot size={24}/></div>
    <div><h3>Connect your automation</h3><p>Give a backup job, integration or script its own keys and access to selected folders.</p></div>
  </div>
  <div class="section-line">
    <h3>Registered services</h3>
    <IconButton label="Refresh service accounts" disabled={task.busy} onclick={() => task.run(refresh)}><RefreshCw size={16}/></IconButton>
  </div>
  {#if registry.accounts.length === 0}
    <div class="empty-services"><KeyRound size={23}/><strong>No registered services.</strong><p>Use the command-line client to connect one, or try a temporary inventory from a folder’s Service access menu.</p></div>
  {/if}
  {#each registry.accounts as account (account.id)}
    {const count = $derived(account.grants.filter(g => !g.inherited && g.expires>now).length)}
    <div class="account">
      <button class="open-service" disabled={task.busy} onclick={() => { selected=account.id; show("detail"); }}>
        <div class="icon"><Bot size={20}/></div>
        <div class="grow">
          <strong><bdi>{account.label}</bdi></strong>
          <p>{account.local ? "Running here · " : ""}{count ? count + (count===1 ? " folder" : " folders") : "No active folders"} · {short(account.id)}</p>
        </div>
        <ChevronRight size={17}/>
      </button>
      <Button class="small red" disabled={task.busy} onclick={() => revoke(account)}>Revoke account</Button>
    </div>
  {/each}
  <div class="modal-actions">
    <Button class="primary" icon={Link2} disabled={task.busy} onclick={() => show("connect")}>Connect service</Button>
  </div>
{:else}
  <div class="subhead">
    <IconButton label="Go back" disabled={task.busy} onclick={goBack}><ArrowLeft size={17}/></IconButton>
    <h3><bdi>{title}</bdi></h3>
    {#if panel==="detail"}<IconButton label="Refresh service access" disabled={task.busy} onclick={() => task.run(refresh)}><RefreshCw size={16}/></IconButton>{/if}
  </div>
  {#if panel === "connect"}
    <ServiceConnect {bridge} {task} owner={registry.owner} back={goBack} connected={async id => {
      selected=id;
      await refresh();
      changed();
      success("Service connected");
      show("detail");
    }}/>
  {:else if !service}
    <p>This account is no longer registered.</p><Button onclick={() => show("list")}>All services</Button>
  {:else if panel === "detail"}
    <div class="account-id">
      <div><span>Service account ID</span><code>{service.id}</code></div>
      <IconButton label="Copy service account ID" disabled={task.busy} onclick={() => task.run(() => copy(service!.id))}><Clipboard size={16}/></IconButton>
    </div>
    {#if service.policy}
      <div class="policy">
        <HardDrive size={18}/><div class="grow"><strong>Drive rule on this browser</strong>
        <p>{service.policy.role === "writer" ? "Can write" : "Can view"} · {service.policy.expires>now?"Until":"Expired"} {date(service.policy.expires,true)}</p>
        <p>New roots get access when this browser syncs.</p></div>
        <Button class="small" disabled={task.busy} onclick={() => show("drive")}>Renew</Button>
        <Button class="small" disabled={task.busy} onclick={() => show("stop")}>Stop rule</Button>
        {#if exceptions.length}
          <ul class="exceptions" aria-label="Drives with different access">
            {#each exceptions as root (root.space)}
              <li class={root.state}><strong><bdi>{root.name || "My drive"}</bdi></strong>
                {#if root.state === "current"}keeps its narrower access.{missingHistory(root.space) ? " Earlier versions were not added." : ""} To change it, remove the access and add the folder again.
                {:else if root.state === "kept"}keeps its own access until {date(root.expires,true)}. It allows more than this rule or was changed later.
                {:else if root.state === "ended"}isn’t shared. Its access was removed or ended separately. Use Add folder to share it again.
                {:else if root.state === "pending"}isn’t up to date yet. Drive tries again when it syncs.
                {:else}can’t be updated by this browser right now.{/if}
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    {/if}
    <div class="section-line"><h3>Folder access</h3><Button class="small" icon={FolderPlus} disabled={task.busy || service.local} onclick={() => task.run(() => browse([]))}>Add folder</Button></div>
    {#if registry.unavailable}<p class="notice">Some folders couldn’t be verified. Sync and refresh to see their grants.</p>{/if}
    {#if service.grants.length===0}
      <p class="empty-services">No folders shared. This service cannot read files until you grant access.</p>
    {/if}
    {#each service.grants as grant (grant.space)}
      <div class="grant">
        <Folder size={19}/>
        <div class="grow">
          <strong><bdi>{grant.name || "Shared folder"}</bdi></strong>
          <p>{grant.role === "writer" ? "Can write" : "Can view"}{grant.limit !== null ? " · " + readable(grant.limit) + " limit" : ""}{grant.checkpoint ? " · Signs checkpoints" : ""}</p>
          <p>{grant.expires>now?"Expires":"Expired"} {date(grant.expires,true)}</p>
          <p>{grantHistory(grant.history)}</p>
          {const later = $derived(laterAccess(grant,now))}
          {#if later}<p>{later}</p>{/if}
          <button class="copy" disabled={task.busy} onclick={() => task.run(() => copy(grant.space))}><Clipboard size={13}/>Copy space ID</button>
        </div>
        {#if !grant.inherited}
          <Button class="small red" disabled={task.busy} onclick={() => { removed=grant; show("remove"); }}>Remove access</Button>
        {:else}<span>Inherited</span>{/if}
      </div>
    {/each}
    {#if !service.local}
      <details><summary>Run the service</summary><p>On the service host, list granted spaces and use the space ID to read a folder.</p>
        <code>fsync-service --data ./service-data status</code>
        {#if service.grants.length}<code>fsync-service --data ./service-data --space {service.grants[0].space} list</code>{/if}
      </details>
    {/if}
    <div class="modal-actions">
      <Button class="small red" disabled={task.busy} onclick={() => revoke(service!)}>Revoke account</Button>
      {#if !service.local && !service.policy}
        <Button class="small" icon={ShieldCheck} disabled={task.busy} onclick={() => show("drive")}>Drive-wide access</Button>
      {/if}
    </div>
  {:else if panel === "choose"}
    <p>Choose a folder you own for <strong><bdi>{service.label}</bdi></strong>. Only the selected folder and its contents will be shared.</p>
    <div class="picker">
      {#if current}<div class="trail">{path.map(p => p.name || "My drive").join(" / ")}</div>{/if}
      {#each folders as folder (folder.id+folder.space)}
        <button class="choice" disabled={task.busy} onclick={() => task.run(() => browse([...path,folder]))}>
          <Folder size={17}/><bdi>{folder.name || "My drive"}</bdi><ChevronRight size={16}/>
        </button>
      {/each}
      {#if !folders.length}<p>{current ? "No subfolders here." : "No folders available."}</p>{/if}
    </div>
    {#if current}
      {const already = $derived(target(current).node===ROOT && service.grants.some(g => g.space===target(current!).space))}
      {#if already}<p>This folder is already shared with the service. Remove that access first to change its permissions.</p>{/if}
      <div class="modal-actions"><Button disabled={task.busy} onclick={goBack}>Back</Button>
        <Button class="primary" disabled={task.busy || already} onclick={() => show("grant")}>Choose this folder</Button>
      </div>
    {/if}
  {:else if panel === "grant" || panel === "drive"}
    {#if panel==="grant" && current}<div class="share-name"><Folder size={17}/><bdi>{current.name || "My drive"}</bdi></div>{/if}
    <ServiceGrantForm accounts={[service]} fixed={service.id} drive={panel==="drive"} rule={panel==="drive" ? service.policy : null}
      promote={panel==="grant" && !!current && target(current).node!==ROOT} busy={task.busy}
      submit={(id,label,grant) => task.run(() => granted(id,label,grant))} back={goBack}/>
  {:else}
    <p>{panel==="stop" ? "Stop granting new Drive roots from this browser? Existing grants will remain until you remove them or they expire." :
      "Remove access to " + (removed?.name || "this folder") + " and its subfolders? Copies already downloaded remain with the service."}</p>
    {#if panel==="remove" && removed?.above}<p>It won’t open this folder through the parent folder’s access either.</p>{/if}
    <div class="modal-actions"><Button disabled={task.busy} onclick={goBack}>Cancel</Button>
      <Button class="danger" disabled={task.busy} onclick={() => task.run(remove)}>{panel==="stop" ? "Stop future grants" : "Confirm removal"}</Button>
    </div>
  {/if}
{/if}

<style>
  .lead, .account, .grant, .subhead, .account-id, .policy, .open-service, .choice { display:flex; align-items:center; gap:12px; min-width:0 }
  .lead { background:#f2f6ff; padding:17px; border-radius:14px; align-items:flex-start }
  .badge, .icon { flex:none; width:44px; height:44px; display:grid; place-items:center; border-radius:13px; background:#dfeaff; color:var(--blue) }
  .icon { width:36px; height:36px; background:#eff4ff; border-radius:10px }
  .lead p, .grant p, .open-service p { margin-top:4px }
  .subhead h3, .grow, .choice bdi { min-width:0; flex:1; overflow-wrap:anywhere; font-size:14px }
  .subhead h3 { font-size:16px }
  .account, .grant, .policy { border:1px solid #e3e8f2; border-radius:13px; padding:12px; gap:9px }
  .open-service, .choice { text-align:left; flex:1; font-size:14px; padding:6px; border-radius:9px }
  .open-service:hover, .choice:hover { background:#f4f7fb }
  .policy { flex-wrap:wrap }
  .exceptions { flex-basis:100%; margin:0; padding:9px 0 0; border-top:1px solid #e3e8f2; list-style:none; max-height:30dvh; overflow:auto; font-size:13px; line-height:1.5; overflow-wrap:anywhere }
  .exceptions li + li { margin-top:6px }
  .exceptions .pending,.exceptions .unavailable { color:#965500 }
  .grant { align-items:flex-start; padding:14px; color:#405574 }
  .grant strong { color:var(--ink) }
  .grant span { font-size:12px }
  .copy { display:inline-flex; gap:5px; align-items:center; font-size:12px; color:var(--blue); margin-top:7px; padding:1px 0 }
  .empty-services { display:flex; flex-direction:column; gap:7px; align-items:center; text-align:center; padding:22px 20px; border:1px dashed #d5deeb; border-radius:14px; font-size:14px }
  .empty-services :global(svg) { color:var(--muted) }
  .account-id { background:#f4f7fc; padding:12px 14px; border-radius:13px; font-size:12px; color:var(--muted) }
  code { display:block; font-size:12px; line-height:1.65; overflow-wrap:anywhere; color:var(--ink); user-select:all }
  .account-id code { margin-top:5px }
  .picker { border:1px solid #dce4ef; border-radius:13px; padding:7px; max-height:35dvh; overflow:auto }
  .picker p,.trail { padding:12px; font-size:13px; overflow-wrap:anywhere }
  .trail { background:#f4f7fc; color:#465778; border-radius:9px; margin-bottom:4px }
  .choice { padding:11px 10px; width:100%; color:var(--blue) }
  .choice bdi { color:var(--ink) }
  details { border-radius:12px; background:#f6f8fc; padding:13px; font-size:13px }
  summary { cursor:pointer; font-weight:600 }
  details p,details code { margin-top:8px }
  @media(max-width:500px) {
    .account,.grant,.policy { flex-wrap:wrap }
    .open-service { flex-basis:100% }
    .grant .grow, .policy .grow { flex-basis:70% }
  }
</style>
