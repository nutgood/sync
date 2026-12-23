<script lang="ts">
  import { Search, ScrollText } from "@lucide/svelte";
  import { short } from "../common";
  import Button from "../ui/Button.svelte";
  import { errorText, describe, timestamp, type AdminApi, type Summary, type Audit } from "./api";
  let {api,summary}:{api:AdminApi;summary:Summary}=$props();
  let entries=$state.raw<Audit[]>([]);
  let more=$state(false);
  let busy=$state(false);
  let error=$state("");
  let search=$state("");
  let generation=0;
  const filtered=$derived(entries.filter(e=>[e.action,e.actor,e.account??"",e.detail].join(" ").toLowerCase().includes(search.trim().toLowerCase())));
  async function load(before?:string) {
    const run=++generation;
    error=""; busy=true;
    try {
      const result=await api.request<{events:Audit[];more:boolean}>("/audit"+(before?"?before="+before:""));
      if (run!==generation) return;
      entries=before?[...entries,...result.events]:result.events;
      more=result.more;
    } catch(e){if(run===generation)error=errorText(e);}
    finally {if(run===generation)busy=false;}
  }
  $effect(()=>{void summary.at;void load();});
</script>
<div class="op-heading">
  <div><h1>Audit log</h1><p>Administrator actions, with operator identity, session ID and local time.</p></div>
</div>
<section class="op-panel">
  <div class="op-filter">
    <label class="op-search"><Search size={17}/><input type="search" aria-label="Search loaded events" placeholder="Search loaded events" bind:value={search}/></label>
  </div>
  {#if error}<div class="op-error" role="alert">{error}</div>{/if}
  <div class="op-scroll"><table class="op-list" aria-label="Audit events">
    <thead><tr><th>When</th><th>Action</th><th>Account</th><th>Operator and session</th></tr></thead>
    <tbody>{#each filtered as event (event.id)}
      <tr><td>{timestamp(event.at)}</td><td><strong>{event.action}</strong><p><bdi>{describe(event)}</bdi></p></td>
        <td>{#if event.account}<a class="op-link" href={"#users/"+event.account}>{short(event.account)}</a>{:else}—{/if}</td>
        <td class="op-actor"><bdi>{event.actor}</bdi></td>
      </tr>
    {/each}</tbody>
  </table></div>
  {#if !filtered.length&&!busy}<div class="op-empty"><ScrollText size={24}/>No matching events.</div>{/if}
  <div class="op-footer"><span>{entries.length} {entries.length===1?"event":"events"} loaded</span>{#if more}<Button disabled={busy} class="small" onclick={()=>load(entries.at(-1)?.id)}>Load earlier events</Button>{/if}</div>
</section>
