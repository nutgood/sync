<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { Clock3, History, Link2, Plus, RefreshCw, ShieldCheck, UserRound, UsersRound, X } from "@lucide/svelte";
  import { message } from "./bridge";
  import { short } from "./common";
  import type { SheetProps } from "./content";
  import { target } from "./model";
  import { ROOT, type Access, type Id, type Invite, type InvitePolicy, type Item, type Member, type Role, type Shared } from "./types";
  import Button from "./ui/Button.svelte";
  import CopyButton from "./ui/CopyButton.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let { bridge, close, changed, file, success, plaintext }: SheetProps & { file: Item; plaintext: boolean } = $props();
  let space = $state(untrack(() => file.mount ?? (file.parent ? null : file.space)));
  let access = $state.raw<Access>();
  let created = $state.raw<Shared>();
  const label = $derived(created && "member" in created ? "View-only link" : "Private invitation");
  let checking = $state.raw<{ invite: Invite; account: Id; safety: string }>();
  let confirm = $state.raw<{ message: string; run: () => Promise<void> }>();
  let name = $state("");
  let role = $state<Role>("reader");
  let withHistory = $state(true);
  let busy = $state(false);
  let error = $state("");
  let links = $derived(access?.members.filter(m => m.link) ?? []);
  const server = $derived(access?.members.find(m => m.server));
  let people = $derived(access?.members.filter(m => !m.server && !m.link && !m.me && !m.inherited) ?? []);
  let loading = 0;
  let storage = $state<"checking" | "ready" | "imported" | "failed">(
    untrack(() => plaintext && !space ? "checking" : "ready")
  );

  async function checkStorage() {
    storage = "checking";
    error = "";
    try {
      const status = await bridge.call("storageStatus", { space: file.space });
      storage = status.imported || status.server_sharing || status.import ? "imported" : "ready";
    } catch (e) {
      storage = "failed";
      error = message(e);
    }
  }

  async function load() {
    if (!space) return;
    const request = ++loading;
    try {
      const result = await bridge.call("access", { space });
      if (request === loading) access = result;
    } catch (e) {
      if (request === loading && !error) error = message(e);
    }
  }

  onMount(() => {
    if (storage === "checking") void checkStorage();
    void load();
    return bridge.on(event => {
      if (event.type === "invitations" || event.type === "changed") void load();
    });
  });

  async function run(action: () => Promise<void>, refresh = true) {
    if (busy) return;
    busy = true;
    error = "";
    try {
      await action();
    } catch (e) {
      error = message(e);
    } finally {
      confirm = undefined;
      if (refresh) {
        changed();
        await load();
      }
      busy = false;
    }
  }

  // Promotion commits before delivery and replaces the original node with a mount.
  async function recoverMount(before: Set<Id>) {
    if (space || !file.parent) return;
    const original = await bridge.call("entry", target(file));
    if (!original.moved) return;
    const siblings = await bridge.call("list", { space: file.space, parent: file.parent });
    const matches = siblings.filter(e => e.mount && !before.has(e.id) && !e.deleted && e.name === file.name);
    if (matches.length === 1) space = matches[0].mount;
  }

  async function create(mode: "invite" | "link") {
    const address = space ? { space, node: ROOT } : target(file);
    const before = !space && file.parent
      ? await bridge.call("list", { space: file.space, parent: file.parent }).then(entries => new Set(entries.map(e => e.id))).catch(() => null)
      : null;
    try {
      created = mode === "invite"
        ? await bridge.call("invite", { ...address, username: name.trim().toLowerCase(), role, withHistory })
        : await bridge.call("shareLink", address);
      space = created.space;
      name = "";
    } catch (e) {
      if (before) await recoverMount(before).catch(() => {}); // Keep the original delivery error.
      throw e;
    }
  }

  function remove(member: Member) {
    confirm = {
      message: member.link
        ? "Revoke this link? It will stop working for future reads. Copies already downloaded remain accessible."
        : member.machine ? "Remove access for this service? It keeps any copies it already made."
        : server ? "Remove this person’s individual permission? They may still have " + (server.role==="writer" ? "edit" : "view") + " access through Everyone on this server."
        : "Remove this person from this share? They keep copies they already downloaded.",
      run: async () => {
        if (member.link) await bridge.call("removeLink", { space: space!, member: member.id });
        else await bridge.call("removeMember", { space: space!, account: member.id });
        success(member.link ? "Link revoked" : server && !member.machine ? "Individual permission removed" : "Access removed");
      },
    };
  }

  function changeRole(select: HTMLSelectElement, member: Member) {
    const role = select.value as Role;
    // The browser has already changed the control. Show the current
    // permission until the server accepts a new one.
    select.value = member.role;
    void run(() => bridge.call("setRole", { space: space!, account: member.id, role }));
  }

  function show(invite: Invite) {
    if (!space) return;
    const request = { space, invite: invite.id };
    void run(async () => {
      if (invite.status === "accepted") {
        checking = { invite, ...await bridge.call("recipient", request) };
      } else {
        created = { ...invite, space: request.space, url: await bridge.call("inviteLink", request) };
      }
    }, false);
  }

  async function grant() {
    if (!checking || !space) return;
    await bridge.call("complete", { space, invite: checking.invite.id, account: checking.account });
    checking = undefined;
    success("Access granted");
  }
</script>

{#snippet terms(invite: InvitePolicy)}
  <div class="invite-terms">
    {#if invite.withHistory}<History size={19}/>{:else}<Clock3 size={19}/>{/if}
    <div>
      <strong><bdi>{invite.username}</bdi> · {invite.role === "reader" ? "Can view" : "Can edit"}</strong>
      <p>{invite.withHistory ? "Includes the history available to the person sharing" : "Current contents and future updates only"}</p>
    </div>
  </div>
{/snippet}

<Modal title="Share" class="share-dialog" onClose={close} {busy}>
  <p class="share-name"><UsersRound size={18}/><bdi>{file.name}</bdi></p>
  {#if error}<div role="alert" class="notice error">{error}</div>{/if}
  {#if storage === "checking"}
    <p><Spinner/> Checking how this file is stored…</p>
  {:else if storage === "failed"}
    <div class="modal-actions"><Button onclick={checkStorage}>Try again</Button></div>
  {:else if storage === "imported"}
    <p>This item belongs to an imported folder. Sharing it separately would remove it from the original folder.</p>
    <p>Share the whole space or make a copy in another space and share that copy.</p>
    <div class="modal-actions"><Button class="primary" onclick={close}>Done</Button></div>
  {:else if created}
    {#if "withHistory" in created}{@render terms(created)}{/if}
    <div class="vertical">
      <label>{label}<input aria-label={label} type="text" readonly spellcheck={false} value={created.url}
        onfocus={e => e.currentTarget.select()} onclick={e => e.currentTarget.select()}/></label>
      <CopyButton text={created.url} class="primary"/>
    </div>
    <p>{"member" in created
      ? "Anyone with this link can read this item and future updates. Its keys may also unlock retained history. Keep the entire link private, including the part after #."
      : "Send this link privately to the person you invited. After they accept, return here to verify their account and grant access."}</p>
    <div class="modal-actions">
      <Button disabled={busy} onclick={() => { created = undefined; void load(); }}>Manage access</Button>
      <Button class="primary" disabled={busy} onclick={close}>Done</Button>
    </div>
  {:else if checking}
    <h3>Verify {checking.invite.username}</h3>
    {@render terms(checking.invite)}
    <p>Check the recipient’s account ID with them over a trusted channel before you grant access.</p>
    {#if !checking.invite.withHistory}
      <p>Drive will share the contents as they are when you approve. Keep this tab open until sync finishes.</p>
    {/if}
    <label>Recipient account ID<output class="verify-code"><code>{checking.account}</code></output></label>
    <label>Safety number<output class="verify-code"><code>{checking.safety}</code></output></label>
    <div class="modal-actions">
      <Button disabled={busy} onclick={() => checking = undefined}>Back</Button>
      <Button class="primary" disabled={busy} icon={ShieldCheck} onclick={() => run(grant)}>Grant access</Button>
    </div>
  {:else if confirm}
    <p>{confirm.message}</p>
    <div class="modal-actions">
      <Button disabled={busy} onclick={() => confirm = undefined}>Cancel</Button>
      <Button class="danger" disabled={busy} onclick={() => run(confirm!.run)}>Confirm removal</Button>
    </div>
  {:else}
    {#if !space}
      <p>Sharing separates this item from the rest of your drive. It keeps its current contents and starts a new version history. Folders containing another share can’t be separated.</p>
    {/if}
    <section class="vertical">
      <h3>Share by link</h3>
      <p>Anyone with a link can view and download this item and future updates. Link keys can also unlock retained history and items in Trash. To exclude earlier versions, invite an account instead.</p>
      {#each links as link (link.id)}
        <div class="access-row">
          <Link2 size={17}/><span>Link {short(link.id)}</span>
          {#if link.saved}<CopyButton text={link.saved} class="small"/>{/if}
          <Button class="small red" onclick={() => remove(link)} disabled={busy}>Revoke link</Button>
        </div>
      {/each}
      {#if !file.deleted}<Button icon={links.length ? Plus : Link2} class={links.length ? "" : "primary"} disabled={busy || (!!space && !access)}
        onclick={() => run(() => create("link"))}>{links.length ? "Create another link" : "Create view-only link"}</Button>
      {/if}
    </section>
    {#if file.deleted}
      <p class="notice">Restore this item before sharing it with anyone new.</p>
    {:else}
    <section class="vertical">
      <h3>Invite an account</h3>
      <p>Use a local username or a verified sign-in email. You’ll check the recipient’s account ID before granting access.</p>
      <form onsubmit={e => { e.preventDefault(); void run(() => create("invite")); }}>
        <div class="invite-inputs">
          <input aria-label="Username or email" placeholder="Username or email" bind:value={name} disabled={busy}
            minlength={3} maxlength={254} autocapitalize="none" autocomplete="off" required/>
          <select aria-label="Permission" bind:value={role} disabled={busy}>
            <option value="reader">Can view</option><option value="writer">Can edit</option>
          </select>
        </div>
        <div class="history-setting">
          <label><input type="checkbox" bind:checked={withHistory} aria-describedby="history-help" disabled={busy}/>Include version history</label>
          <p id="history-help">{withHistory
            ? "Share the earlier versions you can still open."
            : "Share the contents at approval and future updates. Existing links and access stay unchanged."}</p>
        </div>
        <Button type="submit" icon={UserRound} disabled={busy || !name.trim()}>Create invitation</Button>
      </form>
    </section>
    {/if}
    {#if space}
      {#if server}
        <section class="vertical">
          <h3>Everyone on this server</h3>
          <p>The owner granted {server.role==="writer" ? "editing" : "viewing"} access to this space and its history. Check External files to see whether the server has paused access.</p>
        </section>
      {/if}
      <section class="vertical">
        <div class="section-line">
          <h3>{people.some(m => m.machine) ? "People, services and invitations" : "People and invitations"}</h3>
          <IconButton label="Refresh access" disabled={busy} onclick={() => run(async () => {await bridge.call("sync");})}><RefreshCw size={16}/></IconButton>
        </div>
        {#if !access && !error}<Spinner/>{/if}
        {#if access && !people.length && !access.invites.length}<p>No direct invitations or collaborators.</p>{/if}
        {#each access?.invites ?? [] as invite (invite.id)}
          <div class="access-row">
            <div class="grow"><strong><bdi>{invite.username}</bdi></strong><p>{invite.role === "reader" ? "View" : "Edit"} · {invite.withHistory ? "With history" : "No prior versions"} · {invite.status}</p></div>
            {#if invite.status === "accepted"}
              <Button class="small primary" disabled={busy || !invite.canComplete} onclick={() => show(invite)}>Review request</Button>
            {:else}
              <Button class="small" disabled={busy} onclick={() => show(invite)}>Show invite</Button>
            {/if}
            <IconButton label="Cancel invitation" disabled={busy} onclick={() => confirm = {
              message: "Cancel the invitation for " + invite.username + "?",
              run: () => bridge.call("cancelInvite", { space: space!, invite: invite.id }),
            }}><X size={15}/></IconButton>
          </div>
        {/each}
        {#each people as member (member.id)}
          <div class="access-row">
            <span title={member.id}>{member.machine ? "Service · " : ""}{short(member.id)}</span>
            <select aria-label="Member permission" disabled={busy || member.role === "owner"} value={member.role}
              onchange={e => changeRole(e.currentTarget, member)}>
              {#if member.role === "admin" || member.role === "owner"}<option value={member.role}>{member.role}</option>{/if}
              <option value="reader">Can view</option><option value="writer">Can edit</option>
            </select>
            {#if member.role !== "owner"}<Button disabled={busy} class="small red" onclick={() => remove(member)}>Remove</Button>{/if}
          </div>
        {/each}
        {#if access?.members.some(m => !m.me && m.inherited)}<p>People with access through the parent folder are managed there.</p>{/if}
        {#if links.some(m => !m.saved)}<p>Only the browser that created a link can copy it again.</p>{/if}
      </section>
    {/if}
    {#if busy}<div class="inline"><Spinner/>Updating access…</div>{/if}
  {/if}
</Modal>

<style>
  form { gap:13px }
  .history-setting { display:grid; gap:4px }
  .history-setting p { padding-left:23px }
  .invite-terms { display:flex; align-items:center; gap:12px; background:#f2f6ff; border-radius:12px; padding:13px 15px; font-size:14px }
  .invite-terms :global(svg) { color:var(--blue); flex:none }
  .invite-terms div { min-width:0 }
  .invite-terms p { margin-top:3px }
</style>
