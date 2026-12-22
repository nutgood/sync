<script lang="ts">
  import { Database, HardDriveDownload } from "@lucide/svelte";
  import { Clock3, Cloud, HardDrive, MonitorSmartphone, Star, Trash2, UsersRound, X } from "@lucide/svelte";
  import { readable } from "./common";
  import { ListFilter } from "@lucide/svelte";
  import type { DriveState } from "./drive-state.svelte";
  import { titles } from "./model";
  import Brand from "./ui/Brand.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Privacy from "./ui/Privacy.svelte";

  let {drive,devices,sync,views,apps}: {drive:DriveState; apps:()=>void; devices:()=>void; sync:()=>void; views:()=>void} = $props();
  const links = [
    {view:"drive",icon:HardDrive}, {view:"recent",icon:Clock3}, {view:"starred",icon:Star},
    {view:"offline",icon:HardDriveDownload}, {view:"shared",icon:UsersRound}, {view:"trash",icon:Trash2},
  ] as const;
</script>

{#if drive.drawer}<button aria-label="Dismiss navigation" class="scrim" onclick={() => drive.drawer = false}></button>{/if}
<aside class={["sidebar",{"drawer-open":drive.drawer}]}>
  <div class="side-top">
    <Brand/>
    <IconButton class="mobile" label="Close navigation" onclick={() => drive.drawer = false}><X size={18}/></IconButton>
  </div>
  <nav aria-label="Drive">
    {#each links as link}
      <button aria-current={!drive.query.trim() && link.view === drive.loc.view ? "page" : undefined}
        onclick={() => drive.go(link.view)}>
        <link.icon size={19}/>{titles[link.view]}
        {#if link.view === "shared" && drive.invitation}<i class="dot"></i>{/if}
      </button>
    {/each}
    <hr/>
    <button onclick={apps}><Database size={19}/>App data</button>
    <button onclick={views}><ListFilter size={19}/>File views</button>
    <button onclick={devices}><MonitorSmartphone size={19}/>Devices{#if drive.pairing}<i class="dot"></i>{/if}</button>
  </nav>
  <div class="side-foot">
    <button class="storage" onclick={sync}>
      <div class="inline"><Cloud size={19}/><b>Storage</b></div>
      {#if drive.usage}
        <progress aria-label="Storage used" value={drive.usage.used + drive.usage.reserved} max={Math.max(1,drive.usage.quota)}></progress>
        <span>{readable(drive.usage.used)} of {readable(drive.usage.quota)} used</span>
      {:else if drive.status?.online===false}
        <span>Reconnect to check storage</span>
      {:else}
        <span>Checking space…</span>
      {/if}
    </button>
    <Privacy/>
  </div>
</aside>
