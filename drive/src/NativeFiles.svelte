<script lang="ts">
  import { CircleAlert, CircleCheck, Clock3, FolderSync, LockKeyhole } from "@lucide/svelte";
  import { message, type Bridge } from "./bridge";
  import ServerSharing from "./ServerSharing.svelte";
  import StorageIssues from "./StorageIssues.svelte";
  import { audienceLabel } from "./serverAccess";
  import type { ImportReview, ReviewCommand, Space, StorageStatus, ServerAccess } from "./types";
  import { readable } from "./common";
  import Button from "./ui/Button.svelte";
  import CopyButton from "./ui/CopyButton.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let {bridge,space,online,pending,changed}:{
    bridge:Bridge; space:Space; online:boolean; pending:boolean; changed:()=>void;
  } = $props();
  let status=$state.raw<StorageStatus>();
  let check=$state.raw<ImportReview>();
  const plan=$derived(check?.state==="ready" ? check.plan : undefined);
  let reviewing=$state(false);
  let importHelp=$state(false);
  let scan=0;
  const source=$derived(status?.import);
  let open=$state(false);
  let busy=$state(false);
  let stale=$state(false);
  let error=$state("");
  let refresh=$state(0);
  let notice=$state("");
  let editingShare=$state(false);
  const sharing=$derived(status?.server_sharing);
  const plain=$derived(space.confidentiality==="plaintext");
  const title=$derived(plain ? "External files" : "Protected files");
  const phase=$derived(status?.state);
  const ready=$derived(online && !stale && phase==="published");
  const approval=$derived((phase==="awaiting_approval" || phase==="paused") && status?.can_activate);
  const label=$derived(!online || stale ? "Last known status" :
    ready ? "Published" : phase==="failed" ? (status?.issue_count ? "Needs attention" : "Retrying") :
    phase==="paused" ? (approval ? "Paused · Review access" : "Paused") : phase==="pending" ? "Publication pending" :
    approval ? (source ? "Review import" : "Review access") : space.role==="owner" ? "Primary device needed" : "Owner approval needed");

  // A folder refresh replaces the space object. Only the identity and
  // storage profile matter here. Managed spaces have no publication queue.
  const spaceId=$derived(space.id);
  const profile=$derived(space.confidentiality);
  const publishing=$derived(status?.layout==="native" && pending);
  $effect(()=>{
    const id=spaceId;
    const protection=profile;
    const active=open;
    const syncing=publishing;
    void refresh;
    if (!online || busy || !protection) return;
    let stopped=false, reading=false;
    let timer:ReturnType<typeof setTimeout>;
    async function read() {
      if (stopped || reading || document.hidden) return;
      clearTimeout(timer);
      reading=true;
      try {
        const value=await bridge.call("storageStatus",{space:id});
        if (stopped || value.space_id!==id || value.confidentiality!==protection) return;
        if (open && status?.import!==value.import) close();
        status=value;
        stale=false;
        if (value.layout==="managed") { open=false; return; }
      } catch {
        if (stopped) return;
        stale=true;
        // Existing servers without the optional status endpoint still work.
        if (!status) return;
      } finally { reading=false; }
      timer=setTimeout(read,active || syncing || status?.state==="pending" ? 2000 : 12000);
    }
    document.addEventListener("visibilitychange",read);
    void read();
    return ()=>{ stopped=true; clearTimeout(timer); document.removeEventListener("visibilitychange",read); };
  });

  function close() { open=false; importHelp=false; error=""; notice=""; check=undefined; reviewing=false; scan++; }

  const pause=(ms:number)=>new Promise(done=>setTimeout(done,ms));

  // The server keeps checking after this window closes. Opening it again
  // joins the same run, so only follow it here.
  async function review(action:"start"|"restart"="start") {
    if (!source || busy || !online || stale) return;
    const ticket=++scan;
    reviewing=true; error=""; check=undefined;
    let command:ReviewCommand|undefined={action};
    let failures=0;
    try {
      while (true) {
        try {
          const value:ImportReview=await bridge.call("importReview",{space:space.id,command});
          if (scan!==ticket) return;
          if (value.space_id!==space.id || value.name!==source) {
            check=undefined;
            error="The selected source changed. Close this window and check again.";
            refresh++;
            return;
          }
          check=value;
          failures=0;
          command=value.state==="interrupted" ? {action:"start"} : undefined;
          if (value.state==="failed" || value.state==="cancelled") {
            error=value.reason || "The check stopped. Check again to continue.";
          }
          if (value.state!=="running" && value.state!=="interrupted") return;
        } catch (err) {
          if (scan!==ticket) return;
          // Nothing started yet, or the offer was withdrawn meanwhile.
          if (!check || online && ++failures>5) { check=undefined; throw err; }
        }
        await pause(failures || !online ? 2000 : 1000);
        if (scan!==ticket) return;
      }
    } catch (err) { error=message(err); }
    finally { if (scan===ticket) reviewing=false; }
  }

  async function stop() {
    const id=check?.id;
    if (!id || !reviewing) return;
    try {
      const value=await bridge.call("importReview",{space:space.id,command:{action:"cancel",id}});
      if (check?.id!==id) return;
      // It may have finished just before the request arrived.
      check=value;
      if (value.state==="cancelled") error=value.reason || "The check was stopped.";
      if (value.state!=="running") { scan++; reviewing=false; }
    } catch (err) { if (check?.id===id) error=message(err); }
  }

  function details() {
    open=true;
    if (approval && source) void review();
  }

  async function share(access:ServerAccess) {
    if (!sharing?.can_manage || busy || !online || stale || sharing.access===access) return;
    busy=true; error=""; notice="";
    try {
      status=await bridge.call("setServerAccess",{space:spaceId,access});
      changed();
      notice=access==="off" ? "Server sharing is off." : "Server sharing updated.";
    } catch (err) { error=message(err); }
    finally { busy=false; }
  }

  async function enable() {
    if (!approval || importHelp || busy || !online || stale || (source && !plan)) return;
    busy=true; error="";
    try {
      status=source && plan
        ? await bridge.call("adoptNative",{space:space.id,plan})
        : await bridge.call("enableNative",{space:space.id});
      changed();
      close();
    } catch (err) { check=undefined; error=message(err); }
    finally { busy=false; }
  }
</script>

{#if status && status.layout==="native"}
  <div class="publication">
    <button onclick={details} aria-haspopup="dialog">
      {#if plain}<FolderSync size={16}/>{:else}<LockKeyhole size={15}/>{/if}
      {title}
      <span class={["mark",{ready,attention:approval || phase==="failed" || phase==="paused"}]}>
        {#if ready}<CircleCheck size={14}/>
        {:else if phase==="pending"}<Clock3 size={14}/>
        {:else}<CircleAlert size={14}/>{/if}
        {label}
      </span>
      {#if sharing && sharing.access!=="off"}
        <span class="mark">Everyone · {audienceLabel(sharing)}</span>
      {/if}
    </button>
  </div>
  {#if open}
    <Modal title={approval ? (source ? "Review import" : "Allow external file access?") : title} onClose={close} {busy}>
      <div class="details">
        {#if approval && source}
          <p class="route"><bdi>{source}</bdi> → <bdi>{space.root?.name || "My Drive"}</bdi></p>
          {#if reviewing}
            <p role="status" class="reviewing"><Spinner size={16}/> Checking files and folders…</p>
            {#if check && (check.files || check.folders)}
              <p class="found">{check.files.toLocaleString()} files · {check.folders.toLocaleString()} folders · {readable(check.bytes)} so far</p>
            {/if}
            {#if check?.reason}<p>{check.reason}</p>{/if}
            {#if check && check.elapsed_ms>5000}
              <p>This can take a while for a large folder. You can close this window. The check continues on the server.</p>
            {/if}
          {:else if plan}
            <dl aria-label="Import summary">
              <dt>Files</dt><dd>{plan.files.toLocaleString()}</dd>
              <dt>Folders</dt><dd>{plan.folders.toLocaleString()}</dd>
              <dt>Total size</dt><dd title={plan.bytes.toLocaleString()+" bytes"}>{readable(plan.bytes)}</dd>
            </dl>
            {#if check?.skipped.length}
              <p>Left out: {check.skipped.map(s=>s.name+" ("+s.count.toLocaleString()+")").join(", ")}. The file server or other apps use these items. They stay in the original folder.</p>
            {/if}
          {/if}
          {#if status.reason && !error}<p role="status">{status.reason}</p>{/if}
        {:else}
          <strong><bdi>{space.root?.name || "My Drive"}</bdi></strong>
        {/if}
        {#if approval && !source && plain && !space.parent && phase==="awaiting_approval"}
          <details bind:open={importHelp}>
            <summary>Import an existing folder instead</summary>
            <p>Leave this space empty. Give its ID to your server admin so they can offer you a folder. Review the import here once it’s ready.</p>
            <code>{spaceId}</code>
            <CopyButton text={spaceId} label="Copy space ID" class="small"/>
          </details>
        {/if}
        {#if approval && !importHelp}
          {#if phase==="paused"}<p>Publication is paused. Approving will {status.writer ? "restore the writer’s access" : "create a replacement writer"}. Files edited while paused will be checked again.</p>{/if}
          {#if source}
            <p>Drive will import the existing files and keep both locations in sync. Anyone with access to the original folder or bucket keeps that access.</p>
            <p>The import starts private. Once it is published, open External files to share it with everyone on this server.</p>
          {:else}
            <p>Drive will publish regular files and folders in their original format. Anyone with access to the folder or bucket can read them, even outside Drive.</p>
          {/if}
          <p>External edits, renames and deletions will sync back here. A dedicated service account will have write access to this space and its history until you revoke it under Service accounts.</p>
          <p>Cloud documents and app data stay in Sync. Turning off access later leaves existing external copies in place.</p>
        {:else if !approval}
          <p>{plain ? "Regular files and folders sync both ways. The folder or bucket has its own access permissions. Cloud documents and app data stay in Sync." : "The storage pool receives a protected .fsync file for each regular file. Names stay hidden. An authorized client is required to read a copy."}</p>
          <dl>
            <dt>Saved in Sync</dt><dd>Revision {status.head}</dd>
            <dt>Published externally</dt><dd>{status.published===null ? "Waiting" : "Revision "+status.published}</dd>
            <dt>Last checked by server</dt><dd>{status.checked_ms ? new Date(status.checked_ms).toLocaleString() : "No completed scan"}</dd>
          </dl>
          {#if phase==="pending"}
            <p>Changes saved in Sync are available to other Drive users while publication finishes.</p>
          {:else if phase==="paused"}
            <p>External changes are paused. The owner can check the writer in Service accounts.</p>
          {:else if phase==="awaiting_approval"}
            {#if space.role==="owner"}
              <p>To approve the external writer, open this space on the device that set up your Drive or another device with your primary key. You can still use your files here.</p>
            {:else}
              <p>The space owner must approve external access first.</p>
            {/if}
          {:else if phase==="failed"}
            <p role="alert">{status.reason || "The last check failed."} The server will retry automatically.</p>
          {/if}
          <StorageIssues {status}/>
        {/if}
        {#if sharing && (space.role==="owner" || sharing.access!=="off")}
          {#key spaceId+sharing.access+sharing.limit+sharing.can_manage}
            <ServerSharing {sharing} bind:editing={editingShare} owner={space.role==="owner"} disabled={!online || busy || stale} save={share}/>
          {/key}
          {#if notice}<p role="status">{notice}</p>{/if}
        {/if}
        {#if !online || stale}<p role="status">Reconnect to check the latest publication status.</p>{/if}
        {#if error}<p role="alert">{error}</p>{/if}
        {#if !editingShare}
        <footer>
          {#if reviewing && check?.id}<Button onclick={stop}>Stop checking</Button>{/if}
          <Button onclick={close} disabled={busy}>{approval && !reviewing ? "Cancel" : "Close"}</Button>
          {#if approval && !importHelp}
            {#if source && !plan}
              <Button class="primary" onclick={()=>review("restart")} disabled={!online || busy || stale || reviewing}>Check again</Button>
            {:else}
              <Button class="primary" onclick={enable} disabled={!online || busy || stale || reviewing}>
                {#if busy}<Spinner size={15}/>{/if}{source ? "Import and allow access" : "Allow external access"}
              </Button>
            {/if}
          {:else}
            <Button onclick={()=>refresh++} disabled={!online}>Check again</Button>
          {/if}
        </footer>
        {/if}
      </div>
    </Modal>
  {/if}
{/if}

<style>
  .publication { display:flex; margin:2px 0 14px }
  .publication button, .mark { display:inline-flex; align-items:center; gap:6px }
  .publication button { gap:8px; flex-wrap:wrap; color:var(--muted); font-size:13px; font-weight:550; border-radius:7px; padding:4px 6px; margin-left:-6px }
  .publication button:hover { background:var(--hover) }
  .mark { padding:4px 8px; border-radius:20px; background:#4667cc11; color:#375fb6; font-size:12px }
  .ready { color:#167158; background:#177b5d12 }
  .attention { color:#935513; background:#b66d100f }
  .details { display:grid; gap:15px; line-height:1.5; overflow-wrap:anywhere }
  .details p, dl { margin:0; color:var(--muted); font-size:14px }
  dl { display:grid; grid-template-columns:1fr 1fr; gap:10px 15px; padding:16px; background:var(--hover); border-radius:12px; font-size:13px }
  details { padding:12px 14px; border-radius:12px; background:var(--hover); font-size:13px }
  summary { font-weight:600; cursor:pointer }
  details p { margin-top:10px }
  details code { display:block; margin:10px 0; user-select:all; font-size:12px }
  .details .route { color:inherit; font-size:16px; font-weight:600 }
  .details .found { font-variant-numeric:tabular-nums }
  .reviewing { display:flex; gap:8px; align-items:center }
  dd { text-align:right; margin:0; font-weight:600; font-variant-numeric:tabular-nums }
  footer { display:flex; justify-content:flex-end; gap:10px; flex-wrap:wrap; margin-top:6px }
  p[role="alert"] { color:#b33838 }
</style>
