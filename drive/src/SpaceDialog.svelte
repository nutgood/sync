<script lang="ts">
  import { LockKeyhole, Plus, Server } from "@lucide/svelte";
  import type { DriveState } from "./drive-state.svelte";
  import type { SheetProps } from "./content";
  import { message } from "./bridge";
  import { ROOT, type Confidentiality } from "./types";
  import Button from "./ui/Button.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let {bridge,drive,close,success,changed,unlock}: SheetProps & {
    drive:DriveState; unlock:()=>void;
  } = $props();
  const policy = $derived(drive.storagePolicy);
  let mode = $state<Confidentiality>();
  const selected = $derived(mode ?? (policy?.allow_e2ee===false || drive.plaintextOnly ? "plaintext" : "e2ee"));
  let busy = $state(false);
  let error = $state("");
  let name = $state("");
  const safe = $derived(name.trim());
  const needsApproval = $derived(selected==="e2ee" && drive.plaintextOnly);
  const choices = [
    {value:"e2ee",title:"End-to-end encrypted",icon:LockKeyhole,
      body:"Only approved devices and people you share with can read this space."},
    {value:"plaintext",title:"Server-readable",icon:Server,
      body:"Your host and anyone with storage access can read file names, contents and history."},
  ] as const;

  async function create(e:SubmitEvent) {
    e.preventDefault();
    if (busy || !safe || needsApproval) return;
    if (safe.toLowerCase()==="my drive" || drive.roots.some(s=>s.owned && s.root?.name.toLowerCase()===safe.toLowerCase())) {
      error="You already have a space with this name."; return;
    }
    busy=true;
    error="";
    try {
      const space=await bridge.call("createSpace",{name:safe,confidentiality:selected});
      changed();
      drive.go("drive",[{space,node:ROOT,name:safe}]);
      close();
      success("Space created.");
    } catch (err) { error=message(err); }
    finally { busy=false; }
  }
</script>

<Modal title="New space" onClose={close} {busy}>
  <form class="new-space" onsubmit={create}>
    <label>Space name<input data-focus type="text" autocomplete="off" maxlength={100} required
      disabled={busy} bind:value={name} placeholder="Personal documents"/></label>
    <fieldset disabled={busy}>
      <legend>Who can read this space</legend>
      {#each choices as option}
        {#if option.value==="e2ee" ? policy?.allow_e2ee!==false : policy?.allow_plaintext}
          <label class={["choice",{active:selected===option.value}]}>
            <input type="radio" name="profile" value={option.value} checked={selected===option.value}
              onchange={()=>{mode=option.value;error="";}}/>
            <span><strong><option.icon size={16}/>{option.title}</strong><small>{option.body}</small></span>
          </label>
        {/if}
      {/each}
    </fieldset>
    {#if error}<div class="notice error" role="alert">{error}</div>{/if}
    {#if needsApproval}
      <p>Unlock encrypted spaces on this device first.</p>
      <Button class="primary" icon={LockKeyhole} onclick={unlock}>Unlock encrypted spaces</Button>
    {:else}
      <p>To change privacy later, copy the files to a different space.</p>
      <footer>
        <Button onclick={close} disabled={busy}>Cancel</Button>
        <Button type="submit" class="primary" disabled={busy||!safe}>
          {#if busy}<Spinner/>{:else}<Plus size={16}/>{selected==="plaintext"?"Create server-readable space":"Create encrypted space"}{/if}
        </Button>
      </footer>
    {/if}
  </form>
</Modal>

<style>
  .new-space,fieldset { display:grid; gap:14px; margin:0; padding:0; border:0; min-width:0 }
  fieldset { gap:8px }
  legend { padding:0; font-size:13px; font-weight:650; margin-bottom:8px }
  .choice { display:flex; flex-direction:row; align-items:flex-start; padding:13px; border:1px solid var(--line); border-radius:13px; cursor:pointer }
  .choice.active { background:#f3f7ff; border-color:#789bf6 }
  .choice input { width:17px; height:17px; margin:1px 4px 0 0; flex-shrink:0; accent-color:#2963dd }
  strong { display:flex; gap:6px; align-items:center }
  small,p { display:block; color:var(--muted); font-size:13px; line-height:1.5; font-weight:400 }
  small { margin-top:5px }
  footer { display:flex; flex-wrap:wrap; justify-content:flex-end; gap:10px }
</style>
