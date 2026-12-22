<script lang="ts">
  import { Boxes, Search } from "@lucide/svelte";
  import { binarySize } from "../common";
  import type { Summary } from "./api";

  let {summary}:{summary:Summary}=$props();
  let query=$state("");
  const rows=$derived(Object.entries(summary.namespaces).filter(([name])=>name.includes(query.trim().toLowerCase())).sort(([,a],[,b])=>b.used-a.used));
</script>
<div class="op-heading">
  <div><h1>Namespaces</h1><p>Each application stores data in a namespace. Select an account count to inspect access.</p></div>
</div>
<section class="op-panel">
  <div class="op-filter">
    <label class="op-search"><Search size={17}/><input aria-label="Search namespaces" placeholder="Search namespaces" type="search" bind:value={query}/></label>
  </div>
  <div class="op-scroll"><table class="op-list" aria-label="Namespaces">
    <thead><tr><th>Namespace</th><th>Users</th><th>Services</th><th>Spaces</th><th>Used</th><th>Reserved</th><th>Metering</th></tr></thead>
    <tbody>
      {#each rows as [name,ns] (name)}
        <tr>
          <td><div class="op-account-link"><span class="op-avatar tone-2"><Boxes size={17}/></span>
            <div class="op-grow"><strong>{name}</strong><span>{ns.trusted?"Trusted":ns.verified?"Verified":"No verified manifest"}</span></div>
          </div></td>
          <td>{#if ns.people}<a class="op-link" href={"#users/"+name}>{ns.people} {ns.people===1?"user":"users"}</a>{:else}0{/if}</td>
          <td>{#if ns.services}<a class="op-link" href={"#services/"+name}>{ns.services} {ns.services===1?"service":"services"}</a>{:else}0{/if}</td>
          <td>{ns.spaces}</td><td>{binarySize(ns.used)}</td><td>{binarySize(ns.reserved)}</td>
          <td>{ns.metered?"Account quota":"Unmetered"}{#if ns.cap!==null}<p>{binarySize(ns.cap)} limit</p>{/if}</td>
        </tr>
      {/each}
    </tbody>
  </table></div>
  {#if !rows.length}<div class="op-empty"><Boxes size={25}/>{query?"No matching namespaces.":"Namespaces appear when a client creates its first space."}</div>{/if}
</section>
