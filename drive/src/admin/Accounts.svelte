<script lang="ts">
  import { Bot, ChevronLeft, ChevronRight, MailPlus, Search, Users } from "@lucide/svelte";
  import { binarySize, short } from "../common";
  import { count, errorText, status, timestamp, type AdminApi, type Summary, type UserPage } from "./api";
  import Avatar from "./Avatar.svelte";
  import Button from "../ui/Button.svelte";
  import Spinner from "../ui/Spinner.svelte";

  let {api,summary,services,namespace}:{api:AdminApi;summary:Summary;services:boolean;namespace:string}=$props();
  let q=$state("");
  let statusFilter=$state("");
  let offset=$state(0);
  let data=$state.raw<UserPage>();
  let loading=$state(true);
  let error=$state("");
  const section=$derived(services?"services":"users");
  const ns=$derived(Object.hasOwn(summary.namespaces,namespace)?namespace:"");
  $effect(()=>{
    const controller = new AbortController();
    const params=new URLSearchParams({q,kind:services?"machine":"person",status:statusFilter,namespace:ns,offset:String(offset)});
    void summary.at;
    loading=true; error="";
    const timer=setTimeout(()=>{
      void api.request<UserPage>("/users?"+params,"GET",undefined,undefined,controller.signal).then(result=>{
        if (!controller.signal.aborted) {
          if (result.total<=offset && offset>0) offset=0;
          data=result;
        }
      }).catch(e=> { if (!controller.signal.aborted) error=errorText(e); })
        .finally(()=> { if (!controller.signal.aborted) loading=false; });
    },q?180:0);
    return ()=>{clearTimeout(timer);controller.abort();};
  });
</script>

<div class="op-heading">
  <div><h1>{services?"Service accounts":"Users"}</h1>
    <p>{services?"Review registered automation, owners and server access.":"Manage storage, namespaces and sign-in access."}</p>
  </div>
  {#if !services}<a class="button primary" href="#invitations/new"><MailPlus size={17}/>Invite user</a>{/if}
</div>
<section class="op-panel">
  <div class="op-filter">
    <label class="op-search"><Search size={17}/><input type="search" aria-label="Search accounts" placeholder="Search by name, email or ID" bind:value={q} oninput={()=>offset=0}/></label>
    <select aria-label="Filter by namespace" value={ns} onchange={e=>location.hash=section+(e.currentTarget.value?"/"+e.currentTarget.value:"")}>
      <option value="">All namespaces</option>
      {#each Object.keys(summary.namespaces) as name}<option value={name}>{name}</option>{/each}
    </select>
    <select aria-label="Filter by status" bind:value={statusFilter} onchange={()=>offset=0}>
      <option value="">All statuses</option><option value="active">Active</option><option value="suspended">Suspended</option>
      {#if services}<option value="revoked">Revoked</option>{:else}<option value="reset">Reset</option>{/if}
    </select>
  </div>
  {#if error}<div class="op-error" role="alert">{error}</div>{/if}
  {#if data}
    <div class="op-scroll">
      <table class="op-list" aria-label={services?"Service accounts":"Users"} aria-busy={loading}>
        <thead><tr><th>{services?"Service":"User"}</th><th>Status</th><th>{services?"Owner":"Storage"}</th><th>Namespaces</th><th>Last sign-in</th><th></th></tr></thead>
        <tbody>
          {#each data.users as u (u.id)}
            <tr>
              <td><a class="op-account-link" href={"#"+section+"/"+u.id}><Avatar user={u}/>
                <div class="op-grow"><strong><bdi>{u.name}</bdi></strong><span>{services?short(u.id):u.source+(u.emailUnverified?" · Unverified email":"")+" · "+u.plan}</span></div></a>
              </td>
              <td><span class={["op-status",{good:status(u)==="Active",warn:status(u).includes("uspended")}]}>{status(u)}</span></td>
              <td>
                {#if services}{#if u.owner}<a class="op-link" href={"#users/"+u.owner}>{short(u.owner)}</a>{/if}
                {:else}<div class="op-meter"><strong>{binarySize(u.used)}</strong> / {binarySize(u.quota)}<progress max={Math.max(1,u.quota)} value={u.used} aria-label={u.name+" quota"}></progress></div>{/if}
              </td>
              <td>{u.namespaces}</td><td>{timestamp(u.lastSeen)}</td>
              <td><a class="op-open" href={"#"+section+"/"+u.id} aria-label={"Details for "+u.name}><ChevronRight size={17}/></a></td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    {#if !data.users.length}
      <div class="op-empty">{#if services}<Bot size={28}/>{:else}<Users size={28}/>{/if}
        {#if q||statusFilter||ns}No accounts match these filters.
        {:else if services}No registered services yet. Users can connect a service from their Drive account menu.
        {:else}No accounts yet. Send an invitation to get started.{/if}
      </div>
    {/if}
    <div class="op-footer"><span>{count(data.total)} {data.total===1?"account":"accounts"}</span>
      {#if loading}<Spinner/>{/if}
      {#if data.total>data.limit}
        <div class="op-actions">
          <Button class="small" icon={ChevronLeft} disabled={loading||offset===0} onclick={()=>offset=Math.max(0,offset-data!.limit)}>Previous</Button>
          <Button class="small" disabled={loading||offset+data.limit>=data.total} onclick={()=>offset+=data!.limit}>Next<ChevronRight size={15}/></Button>
        </div>
      {/if}
    </div>
  {:else if loading}<div class="op-loading"><Spinner/>Loading accounts…</div>{/if}
</section>
