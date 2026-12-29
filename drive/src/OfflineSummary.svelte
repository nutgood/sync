<script lang="ts">
  import { ChevronRight, CircleMinus, CloudAlert, Database, HardDriveDownload } from "@lucide/svelte";
  import { readable, short } from "./common";
  import { ROOT, type Offline, type OfflineDatabase, type PinState, type Space } from "./types";
  import OfflineStatus from "./database/OfflineStatus.svelte";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";

  type Address = {space: string; node: string};
  let {offline, home, busy, canSave, saving, save, remove, spaces, openDatabase, removeDatabase}: {
    offline: Offline; home: string; busy: boolean; canSave: boolean;
    saving: (item: Address) => boolean;
    save: (item: Address, name: string, first: boolean) => void; remove: (item: Address) => void;
    spaces: ReadonlyMap<string,Space>;
    openDatabase: (item:OfflineDatabase) => void; removeDatabase: (item:OfflineDatabase) => void;
  } = $props();

  const saved = $derived(offline.items.some(p => p.space === home && p.node === ROOT));
  const skipped = $derived(offline.items.some(p => p.skipped));
  const issues = $derived(offline.items.filter(p => !p.entry || p.state !== "ready"));
  const messages: Record<PinState,string> = {
    ready: "This item is unavailable.",
    refreshing: "Updating the offline copy…",
    storageFull: "Browser storage is full. Remove another offline copy to free space.",
    tooLarge: "Not enough offline space for the current version. Remove another offline copy, or save a smaller folder instead.",
    unavailable: "Couldn’t finish updating. Reconnect and try again.",
  };
</script>

<section class="offline" aria-label="Offline storage">
  <div class="usage">
    <strong>{readable(offline.used)} <span>of {readable(offline.limit)} in this browser</span></strong>
    <progress aria-label="Offline storage used" value={offline.used} max={Math.max(offline.limit, 1)}></progress>
  </div>
  <p>Files and databases share this limit. Keep this tab open to work offline. Signing in again requires a connection.</p>
  {#if !saved && canSave}
    <Button icon={HardDriveDownload} disabled={busy || saving({space:home,node:ROOT})} onclick={() => save({space:home,node:ROOT},"My drive",true)}>Save My drive offline</Button>
  {/if}
</section>
{#if skipped}
  <p class="notice banner">Some items were skipped. Save nested shares separately. Unsupported item types stay online.</p>
{/if}
{#each issues as item (item.space + "/" + item.node)}
  <div class="notice banner issue" role="status">
    <CloudAlert size={17}/>
    <p class="grow"><bdi>{item.entry?.name || "Unavailable item"}</bdi> · {messages[item.state]}</p>
    {#if !item.entry}
      <button class="text-button" disabled={busy} onclick={() => remove(item)}>Remove offline copy</button>
    {:else if item.state !== "refreshing"}
      <button class="text-button" disabled={busy || saving(item)} onclick={() => save(item,item.entry!.name,false)}>Try again</button>
    {/if}
  </div>
{/each}
{#if offline.databases.length}
  <section class="databases" aria-label="Offline databases">
    <h2>Databases</h2>
    <ul>
      {#each offline.databases as item (item.space + "/" + item.version + "/" + item.name)}
        {const space = $derived(spaces.get(item.space))}
        {const location = $derived(item.space===home ? "My drive" : space?.root?.name || short(item.space))}
        {const label = $derived(item.name+" v"+item.version+" in "+location)}
        {const unavailable = $derived(!space || space.fault)}
        <li>
          <button class="db-open" aria-label={"Open offline database "+label} title={label}
            disabled={busy || unavailable} onclick={()=>openDatabase(item)}>
            <span class="db-icon"><Database size={20}/></span>
            <span class="db-name">
              <bdi>{item.name}</bdi>
              <small><bdi>{location}</bdi> · v{item.version}</small>
              {#if unavailable}<small>Space unavailable</small>{/if}
            </span>
            <span class="db-status"><OfflineStatus pin={item}/></span>
            <ChevronRight size={17}/>
          </button>
          <IconButton label={"Remove offline database "+label} disabled={busy} onclick={()=>removeDatabase(item)}>
            <CircleMinus size={18}/>
          </IconButton>
        </li>
      {/each}
    </ul>
  </section>
{/if}

<style>
  .offline {
    display:flex;
    align-items:center;
    flex-wrap:wrap;
    gap:16px 28px;
    margin-top:20px;
    background:#f6f8fd;
    border:1px solid var(--line);
    border-radius:14px;
    padding:18px 20px;
    font-size:13px;
  }
  .usage { flex:1 1 215px; display:grid; gap:8px }
  .usage span,.offline p { color:var(--muted); font-weight:450 }
  .offline p { flex:2 1 275px; max-width:55ch }
  .issue { justify-content:flex-start; gap:12px; background:#fff5e5; color:#865012 }
  .issue bdi { font-weight:600 }
  .databases { margin:24px 0 }
  h2 { font-size:16px; margin-bottom:12px }
  ul { list-style:none; padding:0; margin:0; border:1px solid var(--line); border-radius:14px }
  li { display:flex; align-items:center; gap:6px; padding:6px 12px 6px 6px }
  li + li { border-top:1px solid var(--line) }
  .db-open { display:grid; grid-template-columns:auto minmax(0,1fr) minmax(170px,35%) auto;
    flex:1; min-width:0; align-items:center; gap:14px; border-radius:10px; padding:10px; text-align:left }
  .db-open:hover:enabled { background:var(--hover) }
  .db-open > :global(svg) { color:var(--muted) }
  .db-icon { display:grid; place-items:center; width:38px; height:38px; border-radius:10px; background:var(--selected) }
  .db-icon :global(svg) { color:var(--blue) }
  .db-name { display:grid; gap:2px; font-size:14px; font-weight:600 }
  .db-name > * { overflow:hidden; text-overflow:ellipsis; white-space:nowrap }
  .db-name small { color:var(--muted); font-size:12px; font-weight:450 }
  @media(max-width:620px){
    li { gap:0; padding:4px }
    .db-open { grid-template-columns:auto minmax(0,1fr) auto; gap:7px 10px; padding:9px }
    .db-status { grid-column:2; grid-row:2 }
    .db-open > :global(svg) { grid-column:3; grid-row:1/3 }
  }
</style>
