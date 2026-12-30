<script lang="ts">
  import { untrack } from "svelte";
  import { Bot, Clock3, FolderLock, HardDrive, ListChecks } from "@lucide/svelte";
  import { date, readable } from "./common";
  import type { DriveRule, Id, RegisteredService, ServiceGrant } from "./types";
  import Button from "./ui/Button.svelte";

  let { accounts, fixed, drive = false, promote = false, rule, busy, submit, back }: {
    accounts: RegisteredService[]; fixed?: Id; drive?: boolean; promote?: boolean; rule?: DriveRule | null; busy:boolean;
    submit:(account: Id | null, label:string, grant:ServiceGrant) => void; back:() => void;
  } = $props();
  let account = $state(untrack(() => fixed ?? accounts[0]?.id ?? ""));
  let label = $state("Folder inventory");
  const lengths = [[15,"15 minutes"],[60,"1 hour"],[1440,"24 hours"],[10080,"7 days"],[43200,"30 days"],[129600,"90 days"],[525600,"365 days"]] as const;
  const limits = [1,16,64,256,1024];
  // Renewing starts from the current rule and never ends it sooner.
  const renewal = untrack(() => rule);
  const later = renewal ? lengths.filter(([m]) => Date.now()+m*60_000 > renewal.expires) : lengths;
  const saved = renewal?.limit ? renewal.limit/1024/1024 : 0;
  let role = $state<"reader" | "writer">(renewal?.role ?? "reader");
  let minutes = $state<number>(renewal ? (later[0] ?? lengths[6])[0] : 60);
  let limit = $state(renewal?.role === "writer" ? saved : 16);
  let checkpoint = $state(renewal?.checkpoint ?? false);
  let history = $state(renewal?.history ?? false);
  let confirmed = $state(false);
  const chosen = $derived(accounts.find(a => a.id === account));
  const long = $derived(!!account && !chosen?.local);
  function grant() {
    if (drive && !confirmed || account && !chosen) return;
    submit(account || null, label.trim(), {
      role, minutes, checkpoint:role === "writer" && checkpoint, history:long && history,
      limit:role === "writer" && limit ? limit * 1024 * 1024 : null,
    });
  }
</script>

<form class="vertical" onsubmit={e => {e.preventDefault(); grant();}}>
  {#if !fixed && accounts.length}
    <label>Service account
      <select bind:value={account} disabled={busy} onchange={() => { minutes = 60; history = false; }}>
        {#each accounts as service (service.id)}
          <option value={service.id}>{service.label} · {service.id.slice(0,8)}</option>
        {/each}
        <option value="">Temporary folder inventory</option>
      </select>
    </label>
  {/if}
  {#if account}
    <div class={["intro",{broad:drive}]}>
      <span>{#if drive}<HardDrive size={21}/>{:else}<FolderLock size={21}/>{/if}</span>
      <div>
        <h3><bdi>{chosen?.label}</bdi></h3>
        {#if drive}
          <p>Share every Drive root you own and future roots this browser discovers. Existing grants keep their own limits.</p>
          {#if renewal}<p>The current rule ends {date(renewal.expires,true)}. Renewing extends grants that allow no more than you choose here. Broader ones keep their own end date.</p>{/if}
        {:else}
          <p>Access includes this folder and its subfolders. Files outside it stay private.</p>
        {/if}
      </div>
    </div>
  {:else}
    <div class="intro">
      <span><ListChecks size={22}/></span>
      <div><h3>Folder inventory</h3><p>Try a temporary service that lists items in this folder. With write access, it can save a report.</p></div>
    </div>
    <label>Service name<input bind:value={label} disabled={busy} required maxlength="32" autocomplete="off"/></label>
  {/if}
  {#if promote}
    <p>This creates a share with a new version history. Folders containing an existing share can’t be separated.</p>
  {/if}
  <div class="fields">
    <label>Access
      <select bind:value={role} disabled={busy}>
        <option value="reader">Can view</option><option value="writer">Can write</option>
      </select>
    </label>
    <label>Expires in
      <select bind:value={minutes} disabled={busy}>
        {#each lengths as [value,text] (value)}
          {#if (long || value <= 1440) && (later.length === 0 || later.some(([m]) => m === value))}<option {value}>{text}</option>{/if}
        {/each}
      </select>
    </label>
  </div>
  {#if role === "writer"}
    <label>Writer limit
      <select bind:value={limit} disabled={busy}>
        {#each saved && !limits.includes(saved) ? [saved,...limits] : limits as value (value)}
          <option {value}>{readable(value*1024*1024)}</option>
        {/each}
        <option value={0}>Use the drive quota</option>
      </select>
    </label>
    <label><input type="checkbox" bind:checked={checkpoint} disabled={busy}/>Allow this service to sign checkpoints</label>
  {/if}
  {#if long}
    {#if !promote}
      <label><input type="checkbox" bind:checked={history} disabled={busy}/>Include retained version history</label>
      {#if history}
        {#if drive}<p>This applies to new grants. Renewing access keeps each folder’s existing history limit.</p>
        {:else}<p>You can only share earlier versions you can still open.</p>{/if}
      {/if}
    {/if}
    <p class="lifetime"><Clock3 size={15}/>Access ends automatically. Copies already downloaded remain with the service.</p>
  {:else if !account}
    <p>Service keys stay in this tab until sign-out or reload. For scheduled jobs, connect a service in your account menu.</p>
  {/if}
  {#if drive}
    <label><input type="checkbox" bind:checked={confirmed} disabled={busy}/>I want to share all current and future Drive roots</label>
  {/if}
  <div class="modal-actions">
    <Button disabled={busy} onclick={back}>Cancel</Button>
    <Button class="primary" icon={Bot} type="submit" disabled={busy || (!account && !label.trim()) || (drive && !confirmed)}>{renewal ? "Renew Drive access" : drive ? "Grant Drive access" : "Grant access"}</Button>
  </div>
</form>

<style>
  .intro { display:flex; align-items:flex-start; gap:14px; border-radius:14px; padding:15px; background:#f2f6ff; overflow-wrap:anywhere }
  .intro span { flex:none; display:grid; place-items:center; width:42px; height:42px; border-radius:12px; background:#dfebff; color:var(--blue) }
  .intro h3 { margin:3px 0 5px }
  .intro.broad { background:#fff6df }
  .intro.broad span { background:#ffedbc; color:#965500 }
  .fields { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:12px }
  .fields label { min-width:0 }
  .lifetime { display:flex; align-items:flex-start; gap:7px }
  .lifetime :global(svg) { margin-top:2px }
  @media(max-width:380px) { .fields { grid-template-columns:1fr } }
</style>
