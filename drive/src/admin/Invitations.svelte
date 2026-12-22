<script lang="ts">
  import { untrack } from "svelte";
  import { CheckCircle2, MailPlus, Ticket, Trash2 } from "@lucide/svelte";
  import { errorText, timestamp, type Controls, type Invitation } from "./api";
  import Button from "../ui/Button.svelte";
  import CopyButton from "../ui/CopyButton.svelte";
  import Modal from "../ui/Modal.svelte";
  import Spinner from "../ui/Spinner.svelte";

  let {api,summary,inform,refresh,create}:Controls & {create:boolean}=$props();
  let creating=$state(untrack(()=>create));
  let hours=$state(24);
  let label=$state("");
  let link=$state.raw<{url:string;expires:number}>();
  let revoking=$state.raw<Invitation>();
  let rows=$state.raw<Invitation[]>();
  let error=$state("");
  let dialogError=$state("");
  let busy=$state(false);
  $effect(()=>{
    void summary.at;
    let active=true;
    error="";
    void api.request<{invitations:Invitation[]}>("/invitations").then(r=>{if(active)rows=r.invitations;}).catch(e=>{if(active)error=errorText(e);});
    return ()=>{active=false;};
  });
  function close() {
    creating=false; revoking=undefined; link=undefined; dialogError=""; label=""; hours=24;
    if (create) history.replaceState(null,"","#invitations");
  }
  async function issue() {
    if (busy) return;
    busy=true;dialogError="";
    try {
      link=await api.request<{url:string;expires:number}>("/invitations","POST",{hours,label:label.trim()});
      await refresh();
    } catch(e){dialogError=errorText(e);}
    finally{busy=false;}
  }
  async function revoke() {
    if (!revoking || busy) return;
    busy=true;dialogError="";
    try {
      await api.request("/invitations/"+revoking.id,"DELETE");
      close();
      inform("Invitation revoked");
      await refresh();
    } catch(e){dialogError=errorText(e);}
    finally{busy=false;}
  }
</script>

<div class="op-heading">
  <div><h1>Invitations</h1><p>One-use registration links for new local accounts.</p></div>
  <Button class="primary" icon={MailPlus} onclick={()=>creating=true}>Invite user</Button>
</div>
<section class="op-panel">
  <div class="op-panel-head"><h2>Pending invitations</h2><span>{rows?.length??""}</span></div>
  {#if error}<div class="op-error" role="alert">{error}</div>
  {:else if !rows}<div class="op-loading"><Spinner/>Looking up invitations…</div>
  {:else if !rows.length}<div class="op-empty"><Ticket size={25}/>No pending invitations. Used and expired links are hidden.</div>
  {:else}
    <div class="op-scroll"><table class="op-list" aria-label="Pending invitations">
      <thead><tr><th>Label</th><th>Created</th><th>Expires</th><th></th></tr></thead>
      <tbody>{#each rows as row (row.id)}
        <tr><td><strong><bdi>{row.label || (row.bootstrap ? "First account" : "Registration")}</bdi></strong></td>
          <td>{timestamp(row.created)}</td><td>{timestamp(row.expires)}</td>
          <td><Button class="small red" icon={Trash2} onclick={()=>revoking=row}>Revoke</Button></td>
        </tr>
      {/each}</tbody>
    </table></div>
  {/if}
  <div class="op-footer"><span>Links are shown once. To replace a missing link, revoke it and create a new invitation.</span></div>
</section>

{#if creating}
  <Modal title={link?"Invitation ready":"Invite user"} {busy} onClose={close}>
    {#if dialogError}<div class="notice error" role="alert">{dialogError}</div>{/if}
    {#if link}
      <div class="op-hint"><CheckCircle2 size={19}/><span>Copy this private link now. It works once and expires {timestamp(link.expires)}.</span></div>
      <label>Registration link<input readonly value={link.url} onclick={e=>e.currentTarget.select()}/></label>
      <div class="modal-actions"><Button disabled={busy} onclick={close}>Done</Button><CopyButton text={link.url} class="primary"/></div>
    {:else}
      <p>Create a private link for one person. Share it directly with them. Sync doesn’t send an email.</p>
      <form class="op-form" onsubmit={e=>{e.preventDefault();void issue();}}>
        <label>Invitation label<input bind:value={label} placeholder="Optional internal label" maxlength="80" autocomplete="off" disabled={busy}/></label>
        <label>Valid for<select bind:value={hours} disabled={busy}>
          <option value={1}>1 hour</option><option value={24}>24 hours</option><option value={72}>3 days</option><option value={168}>7 days</option>
        </select></label>
        <div class="modal-actions"><Button disabled={busy} onclick={close}>Cancel</Button>
          <Button class="primary" icon={MailPlus} type="submit" disabled={busy}>Create invitation</Button>
        </div>
      </form>
    {/if}
  </Modal>
{:else if revoking}
  <Modal title="Revoke invitation" {busy} onClose={close}>
    {#if dialogError}<div class="notice error" role="alert">{dialogError}</div>{/if}
    <p>The link for <strong>{revoking.label || "this registration"}</strong> will immediately stop working.</p>
    <div class="modal-actions"><Button disabled={busy} onclick={close}>Cancel</Button><Button class="danger" disabled={busy} onclick={revoke}>Revoke link</Button></div>
  </Modal>
{/if}
