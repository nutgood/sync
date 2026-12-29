<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { Check, ChevronRight } from "@lucide/svelte";
  import { message } from "./bridge";
  import type { SheetProps } from "./content";
  import type { Incoming } from "./types";
  import Button from "./ui/Button.svelte";
  import CopyButton from "./ui/CopyButton.svelte";
  import Modal from "./ui/Modal.svelte";

  let { bridge, account, initial, close, changed, unverifiedProvider }: SheetProps & { account: string; initial?: string; unverifiedProvider?: string } = $props();
  let url = $state(untrack(() => initial ?? ""));
  let invitation = $state.raw<Incoming>();
  let error = $state("");
  let busy = $state(false);
  let accepted = $state(false);

  async function submit() {
    if (busy) return;
    busy = true;
    error = "";
    try {
      const request = { url: url.trim() };
      if (!invitation) {
        invitation = await bridge.call("inspect", request);
      } else if (invitation.status === "pending") {
        await bridge.call("accept", request);
        accepted = true;
        changed();
      }
    } catch (e) {
      const text = message(e);
      error = unverifiedProvider && text === "This invitation is for a different account."
        ? "Verify your email in " + unverifiedProvider + " and sign in again to accept email invitations."
        : text;
    } finally {
      busy = false;
    }
  }

  onMount(() => { if (initial) void submit(); });
</script>

<Modal title={accepted ? "Request sent" : "Open an invitation"} {busy} onClose={close}>
  {#if error}<div role="alert" class="notice error">{error}</div>{/if}
  {#if accepted}
    <p>Give the person who invited you this account ID over a trusted channel. After approval, the item appears in Shared.</p>
    <code class="verify-code">{account}</code>
    <CopyButton label="Copy account ID" text={account}/>
    <Button class="primary" onclick={close} icon={Check}>Done</Button>
  {:else if invitation}
    <p><strong>{invitation.from}</strong> invited you to {invitation.role === "reader" ? "view" : "edit"} a shared item. Acceptance shares your account ID with the owner. An administrator must approve your request.</p>
    <p>The owner chooses whether to include earlier versions. This preview doesn’t show that choice.</p>
    {#if invitation.status !== "pending"}
      <div class="notice">This invitation is {invitation.status}.</div>
    {:else}
      <Button disabled={busy} class="primary" onclick={submit}>Accept invitation</Button>
    {/if}
  {:else}
    <form onsubmit={e => { e.preventDefault(); void submit(); }}>
      <p>Paste the complete private invitation from the person sharing with you.</p>
      <label>Invitation link<input data-focus required bind:value={url} readonly={busy} autocomplete="off" spellcheck={false}/></label>
      <Button type="submit" class="primary" disabled={busy}>Check invitation <ChevronRight size={17}/></Button>
    </form>
  {/if}
</Modal>
