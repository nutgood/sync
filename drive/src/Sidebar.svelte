<script lang="ts">
  import { Database, HardDriveDownload, Server, LockKeyhole, LockKeyholeOpen, Plus } from "@lucide/svelte";
  import { Clock3, Cloud, HardDrive, MonitorSmartphone, Star, Trash2, UsersRound, X } from "@lucide/svelte";
  import { readable } from "./common";
  import { ListFilter } from "@lucide/svelte";
  import type { DriveState } from "./drive-state.svelte";
  import { titles } from "./model";
  import type { Confidentiality } from "./types";
  import Brand from "./ui/Brand.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Privacy from "./ui/Privacy.svelte";

  let {drive,profile,devices,sync,views,apps,createSpace,unlock}: {drive:DriveState; profile:Confidentiality | null | undefined; createSpace:()=>void; unlock:()=>void; apps:()=>void; devices:()=>void; sync:()=>void; views:()=>void} = $props();
  const selectedRoot = $derived(drive.loc.path[0]?.space);
  const activeRoot = $derived(!drive.library && drive.loc.view==="drive" && drive.roots.some(s=>s.id===selectedRoot));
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
      <button aria-current={!drive.library && !activeRoot && !drive.query.trim() && link.view === drive.loc.view ? "page" : undefined}
        onclick={() => drive.go(link.view)}>
        <link.icon size={19}/>{titles[link.view]}
        {#if link.view === "shared" && drive.invitation}<i class="dot"></i>{/if}
      </button>
    {/each}
    {#if drive.storagePolicy?.allow_plaintext || drive.roots.length}
      <hr/>
      <div class="space-head">
        <span>Spaces</span>
        <IconButton label="New space" onclick={createSpace}><Plus size={16}/></IconButton>
      </div>
      {#each drive.roots as space (space.id)}
        {#if space.root}
          {const access=$derived(space.viaServer ? "Everyone on this server" : !space.owned ? "Shared with you" :
            space.confidentiality==="plaintext" ? "Server-readable" : "End-to-end encrypted")}
          <span hidden id={"access-"+space.id}>{access}</span>
          <button class="server-link" aria-current={activeRoot && space.id===selectedRoot ? "page":undefined}
            title={space.root.name+" · "+access} aria-describedby={"access-"+space.id}
            onclick={()=>{if(space.root)drive.go("drive",[{space:space.id,node:space.root.id,name:space.root.name}]);}}>
            {#if !space.owned}<UsersRound size={17}/>{:else if space.confidentiality==="plaintext"}<Server size={17}/>{:else}<LockKeyhole size={17}/>{/if}
            <bdi>{space.root.name}</bdi>
          </button>
        {/if}
      {/each}
      {#if drive.plaintextOnly && drive.storagePolicy?.allow_e2ee}
        <button onclick={unlock}>
          <LockKeyhole size={17}/>{drive.upgradePending?"Review approval":"Unlock encrypted spaces"}
        </button>
      {/if}
      {#if !drive.roots.length && !drive.plaintextOnly}
        <button onclick={createSpace}><Plus size={17}/>Add a space</button>
      {/if}
    {/if}
    {#if drive.libraries.length}
      <hr/>
      <span class="server-heading">Server libraries</span>
      {#each drive.libraries as library (library.id)}
        <button class="server-link" aria-current={drive.library?.id===library.id?"page":undefined}
          title={library.name+" · Unencrypted on server"}
          onclick={()=>drive.go("drive",[],{id:library.id,path:[],trash:false})}>
          <Server size={18}/><bdi>{library.name}</bdi>
        </button>
      {/each}
    {/if}
    <hr/>
    <button onclick={apps}><Database size={19}/>App data</button>
    <button onclick={views}><ListFilter size={19}/>File views</button>
    <button onclick={devices}><MonitorSmartphone size={19}/>Devices{#if drive.pairing}<i class="dot"></i>{/if}</button>
  </nav>
  <div class="side-foot">
    {#if drive.library}
      <div class="server-foot">
        <span><LockKeyholeOpen size={15}/>Server-readable</span>
        <p>Files in this library are stored unencrypted on the host.</p>
      </div>
    {:else}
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
    <Privacy {profile}/>
    {/if}
  </div>
</aside>

<style>
  .space-head { display:flex; align-items:center; justify-content:space-between; padding:0 8px 2px 17px; font-size:12px; font-weight:600; color:#697893 }
  .server-heading { padding:1px 17px 3px; color:#697893; font-size:12px; font-weight:600 }
  .server-link { min-width:0 }
  .server-link bdi { overflow:hidden; white-space:nowrap; text-overflow:ellipsis }
  .server-foot { border-top:1px solid var(--line); margin:0 13px; padding:17px 0 2px }
  .server-foot span { display:flex; align-items:center; gap:7px; color:#83520b; font-weight:600; font-size:13px }
  .server-foot p { margin-top:6px; color:var(--muted); font-size:12px; line-height:1.6 }
</style>
