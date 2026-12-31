<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { ArrowRight, Check, ChevronLeft, ChevronRight, Database, FolderTree, HardDrive, House, LockKeyhole, Server, Settings2 } from "@lucide/svelte";
  import { binarySize, short } from "../common";
  import { count, errorText, timestamp, type AdminApi, type Summary } from "./api";
  import Button from "../ui/Button.svelte";
  import CopyButton from "../ui/CopyButton.svelte";
  import ImportSettings, { type ImportChange, type Source, type Selected } from "./ImportSettings.svelte";
  import StorageIssues from "../StorageIssues.svelte";
  import { audienceLabel } from "../serverAccess";
  import Modal from "../ui/Modal.svelte";
  import Spinner from "../ui/Spinner.svelte";

  type Profile="e2ee"|"plaintext";
  type Layout="managed"|"native";
  type Assignment={pool:string;layout:Layout};
  type Publication=import("../types").StorageStatus;
  type Defaults={home:Profile|null;e2ee:Assignment|null;plaintext:Assignment|null};
  type Operation={
    revision:string;stage:"reviewing"|"ready"|"copying"|"paused"|"failed"|"complete";
    source:Assignment|null;destination:Assignment|null;returning?:boolean;
    reviewed_bytes:number;reviewed_objects:number;inherited_bytes:number;planned_bytes:number;
    copied_objects:number;copied_bytes:number;updated_ms:number;problem:string|null;
  };
  type Space={
    id:string;namespace:string;confidentiality:Profile;home:boolean;parent:string|null;
    import?:Selected|null;source_warning?:string|null;native_directory?:string|null;
    created_ms:number;assignment:Assignment|null;operation:Operation|null;publication:Publication|null;
  };
  type Page={
    sources?:Source[];
    pools:{name:string;medium:"nfs"|"smb"|"s3"|"local";available:boolean}[];
    policy:{allow_e2ee:boolean;allow_plaintext:boolean};
    inherited:Defaults;overrides:Defaults;workers:boolean;
    spaces:Space[];next:string|null;
  };
  type Command="review"|"dismiss"|"start"|"pause"|"resume"|"reverse";
  let {api,id,summary,inform}:{api:AdminApi;id:string;summary:Summary;inform:(text:string)=>void}=$props();
  let page=$state.raw<Page>();
  let cursors=$state<string[]>([""]);
  let problem=$state("");
  let issue=$state("");
  let busy=$state(false);
  let configuring=$state(false);
  let selected=$state("");
  let destination=$state("");
  let layout=$state<Layout>("managed");
  let consent=$state(false);
  let returning=$state("");
  let layouts=$state<Record<Profile,Layout>>({e2ee:"managed",plaintext:"managed"});
  let previous=$state.raw<Defaults>();
  let draft=$state({home:"",e2ee:"",plaintext:""});
  let generation=0;
  let loading=$state(false);
  let failedPool=$state<string>();
  let disposed=false;
  const current=$derived(page?.spaces.find(s=>s.id===selected));
  const options=$derived(page?.pools??[]);
  const online=(pool?:string)=>!pool||options.some(item=>item.name===pool&&item.available!==false);
  // Only watch a pool that can unblock an action in the open dialog.
  const waitingForPool=$derived.by(()=>{
    const op=current?.operation;
    if(!op||!page?.workers) return false;
    const offline=(pool?:string)=>options.some(p=>p.name===pool&&p.available===false);
    if(op.stage==="ready") return offline(op.destination?.pool);
    return (op.stage==="paused"||op.stage==="failed") && (offline(op.source?.pool)||offline(op.destination?.pool));
  });
  const available=$derived(page?.sources?.filter(s=>s.pool===current?.assignment?.pool) ?? []);
  const unchanged=$derived(destination===current?.assignment?.pool && layout===current.assignment.layout);
  const path=$derived("/users/"+id+"/storage");
  const medium={local:"Local disk",s3:"S3",nfs:"NFS",smb:"SMB"};
  const stage={reviewing:"Measuring",ready:"Ready for review",copying:"Moving",failed:"Needs attention",paused:"Paused",complete:"Complete"};
  const name=(p:Assignment|null)=>p?.pool??"Default store";
  const layoutName=(p:Assignment|null)=>p?.layout==="native"?"Native":"Managed";
  const location=(p:Assignment|null)=>name(p)+" · "+layoutName(p);
  const phase={managed:"Managed",awaiting_approval:"Owner approval required",pending:"Publication pending",paused:"Writer paused",failed:"Retrying",published:"Published"};
  function selectSpace(space:Space) {
    selected=space.id;
    returning="";
    destination="";
    consent=false;
    issue="";
    layout=space.assignment?.layout??"managed";
  }
  const label=(s:Space)=>s.home?"Home":s.parent?"Shared folder":"Space";
  const assignment=(pool:string,layout:Layout):Assignment|null=>pool?{pool,layout}:null;
  const mode=(profile:Profile|null)=>profile==="plaintext"?"Server-readable":"End-to-end encrypted";

  async function load(index=cursors.length-1,after=cursors[index],refresh:"manual"|"progress"|"pools"="manual") {
    const request=++generation;
    loading=true;
    try {
      const query=after?"?after="+after:"";
      const next=await (refresh!=="manual" ? api.observe<Page>(path+"/progress"+query) : api.request<Page>(path+query));
      if (disposed||request!==generation) return;
      problem="";
      if(refresh==="pools"&&page) {
        // Keep the reviewed operation and its revision. Availability alone
        // must never replace the move that the operator agreed to start.
        page={...page,pools:next.pools};
        return;
      }
      if(current&&consent) {
        // Another operator can change a review. Another device can publish
        // new files. Neither change carries the operator's agreement forward.
        const updated=next.spaces.find(s=>s.id===selected);
        if(updated?.operation?.revision!==current.operation?.revision
          ||updated?.publication?.head!==current.publication?.head
          ||updated?.publication?.published!==current.publication?.published) consent=false;
      }
      page=next;
      cursors=[...cursors.slice(0,index),after];
      if (selected&&!next.spaces.some(s=>s.id===selected)) close();
    } catch(e) {
      if (!disposed&&request===generation) problem=errorText(e);
    } finally {
      if(request===generation) loading=false;
    }
  }
  $effect(()=>{
    if(!page||busy||loading||problem) return;
    const moving=page.spaces.some(s=>s.operation?.stage==="reviewing"||s.operation?.stage==="copying");
    if(!moving&&!waitingForPool) return;
    const timer=setTimeout(()=>void load(undefined,undefined,moving?"progress":"pools"),moving?1500:5000);
    return ()=>clearTimeout(timer);
  });
  // Follow a refresh of the account. Open dialogs keep their own drafts, and
  // a change in progress reloads this page when it finishes.
  $effect(()=>{
    void summary.at;
    untrack(()=>{ if (!busy) void load(); });
  });
  onMount(()=>()=>{disposed=true;});
  function close() { configuring=false;selected="";destination="";issue=""; }
  function configure() {
    if(!page) return;
    previous=page.overrides;
    draft={home:previous.home??"",e2ee:previous.e2ee?.pool??"",plaintext:previous.plaintext?.pool??""};
    layouts={e2ee:previous.e2ee?.layout??"managed",plaintext:previous.plaintext?.layout??"managed"};
    configuring=true;
    issue="";
  }
  async function submit(action:Command|"save"|"measure"|ImportChange) {
    if (busy||!page) return;
    busy=true;
    issue="";
    failedPool=undefined;
    generation++;
    loading=false;
    try {
      if(action==="save") {
        const next={home:draft.home||null,e2ee:assignment(draft.e2ee,layouts.e2ee),plaintext:assignment(draft.plaintext,layouts.plaintext)};
        await api.request(path,"PATCH",{previous,next});
        close();
        inform("Defaults saved for new spaces");
      } else if(current) {
        if(action==="reverse" && (returning!==current.operation?.revision || (current.publication&&!consent))) return;
        const change=typeof action==="object" ? action : action==="review"||action==="measure"
          ? {action:"review",destination:action==="measure"?null:assignment(destination,layout)}
          : (action==="start" || action==="reverse") && current.publication
            ? {action:action==="reverse"?"reverse":"disconnect",head:current.publication.head,published:current.publication.published}
            : {action};
        if (change.action==="disconnect" && !consent) return;
        await api.request(path+"/"+current.id,"POST",{change,revision:current.operation?.revision??null});
        if(typeof action==="object") {
          inform(action.action==="attach" ? "Import offered to the owner in Drive" : action.action==="withdraw" ? "Import withdrawn" : "Sharing limit saved");
        }
        if(action==="start") inform("Moving to "+current.operation?.destination?.pool);
        if(action==="reverse") inform("Moving back to "+name(current.operation?.source??null));
        if(action==="dismiss" || action==="start" || action==="reverse") destination="";
        returning="";
        consent=false;
      }
      await load();
    } catch(e) {
      consent=false;
      issue=errorText(e);
      const target=action==="reverse"?current?.operation?.source:action==="start"||action==="resume"?current?.operation?.destination:null;
      await load();
      if(target&&!online(target.pool)) failedPool=target.pool;
    } finally { busy=false; }
  }
</script>

{#snippet explanation(profile:Profile)}
  {#if profile==="plaintext"}
    <small>After owner approval, regular files appear in the pool and external edits sync back. The folder or bucket has its own permissions.</small>
  {:else}
    <small>An authorized client supplies the list of encrypted files. Each appears under an opaque name with a .fsync extension.</small>
  {/if}
{/snippet}

<section class="op-panel" aria-label="Space storage">
  <div class="op-panel-head"><h2><HardDrive size={18}/>Space storage</h2>
    {#if page?.pools.length}
      <Button icon={Settings2} onclick={configure}>Storage defaults</Button>
    {/if}
  </div>
  {#if problem}<div class="op-error" role="alert">{problem}<Button onclick={()=>void load()}>Retry</Button></div>{/if}
  {#if page}
    {#if page.spaces.length}
      <div class="storage-list">
        {#each page.spaces as s (s.id)}
          {const op=$derived(s.operation)}
          <button class="space-row" onclick={()=>selectSpace(s)} aria-label={"Manage storage for "+s.namespace+" "+label(s)+" "+short(s.id)}>
            <span class="space-icon">{#if s.home}<House size={18}/>{:else if s.parent}<FolderTree size={18}/>{:else}<Database size={18}/>{/if}</span>
            <span class="name"><strong><bdi>{s.import?.name ?? s.namespace}</bdi></strong><small>{label(s)} · {short(s.id)}</small></span>
            <span class={["visibility",{readable:s.confidentiality==="plaintext"}]}>
              {#if s.confidentiality==="plaintext"}<Server size={14}/>{:else}<LockKeyhole size={14}/>{/if}
              {mode(s.confidentiality)}
            </span>
            <span class="location"><strong>{name(s.assignment)}</strong>
              {#if s.source_warning}<small class="attention">Check source settings</small>
              {:else if op&&op.stage!=="complete"}<small class={{attention:op.stage==="failed"}}>{stage[op.stage]}</small>
              {:else if s.publication?.server_sharing && s.publication.server_sharing.access!=="off"}
                <small>Everyone · {audienceLabel(s.publication.server_sharing)}</small>
              {:else if s.import?.withdraw}<small>Waiting for owner review</small>
              {:else if s.publication}<small>Native · {phase[s.publication.state]}</small>
              {:else if op}<small>{binarySize(op.reviewed_bytes)} measured</small>
              {:else}<small>Managed</small>{/if}
            </span>
            <ChevronRight size={16}/>
          </button>
        {/each}
      </div>
    {:else}<div class="op-empty">No active spaces on this page.</div>{/if}
    <div class="op-footer">
      <span>{page.sources?.length ? "Choose an empty native space to offer a folder. Match the space ID with the owner first." : "Choose a space to measure stored objects"+(page.pools.length?" or review a move":"")+"."}</span>
      {#if cursors.length>1||page.next}<div class="op-actions">
        <Button icon={ChevronLeft} disabled={cursors.length<2} onclick={()=>void load(cursors.length-2)}>Previous</Button>
        <Button icon={ChevronRight} disabled={!page.next} onclick={()=>{if(page?.next) void load(cursors.length,page.next);}}>Next</Button>
      </div>{/if}
    </div>
  {:else if !problem}<div class="op-loading"><Spinner/>Loading spaces…</div>{/if}
</section>

{#if page&&configuring}
  <Modal title="Storage defaults" onClose={close} {busy}>
    <form class="storage-form" onsubmit={e=>{e.preventDefault();void submit("save");}}>
      <p>Choose where new spaces for this account will be stored. Existing spaces keep their settings.</p>
      <label>New home
        <select bind:value={draft.home} disabled={busy}>
          <option value="">Inherit · {mode(page.inherited.home)}</option>
          {#if page.policy.allow_e2ee}<option value="e2ee">End-to-end encrypted</option>{/if}
          {#if page.policy.allow_plaintext}<option value="plaintext">Server-readable</option>{/if}
        </select>
      </label>
      {#each ["e2ee","plaintext"] as key}
        {const profile=$derived(key as Profile)}
        {#if profile==="e2ee"?page.policy.allow_e2ee:page.policy.allow_plaintext}
          <label>{mode(profile)} spaces
            <select bind:value={draft[profile]} disabled={busy}>
              <option value="">Inherit · {location(page.inherited[profile])}</option>
              {#each page.pools as pool}<option value={pool.name}>{pool.name} · {medium[pool.medium]}{pool.available===false?" · Offline":""}</option>{/each}
            </select>
          </label>
          {#if draft[profile]}
            <label>{mode(profile)} layout
              <select bind:value={layouts[profile]} disabled={busy}>
                <option value="managed">Managed · Sync objects</option>
                <option value="native">Native · {profile==="plaintext"?"Ordinary files":"Protected files"}</option>
              </select>
            </label>
            {#if layouts[profile]==="native"}{@render explanation(profile)}{/if}
          {/if}
        {/if}
      {/each}
      {#if draft.home==="plaintext"}
        <p class="op-warning">The host can read file names, contents and history in new server-readable homes.</p>
      {/if}
      {#if issue||problem}<div role="alert" class="op-error">{issue||problem}</div>{/if}
      <div class="modal-actions"><Button disabled={busy} onclick={close}>Cancel</Button>
        <Button type="submit" class="primary" disabled={busy}>Save defaults</Button></div>
    </form>
  </Modal>
{:else if current&&page}
  {const op=$derived(current.operation)}
  {const reversing=$derived(!!op && (op.stage==="failed"||op.stage==="paused") && returning===op.revision)}
  {const blocked=$derived(!!current.publication&&(!consent||(current.publication.server_sharing?.access??"off")!=="off"))}
  <Modal title="Manage storage" onClose={close} {busy}>
    <div class="storage-form">
      <div class="identity">
        <div><strong>{current.namespace}</strong><span class={["op-status",{warn:current.confidentiality==="plaintext"}]}>{mode(current.confidentiality)}</span></div>
        <small>{label(current)} · {timestamp(current.created_ms)}</small>
        <code>{current.id}</code>
      </div>
      {#if current.publication}
        {const visible=$derived(current.publication)}
        <div class="report">
          <div class="op-flex"><strong>Native files</strong><span>{phase[visible.state]}</span></div>
          <dl>
            <div><dt>Saved in Sync</dt><dd>Revision {visible.head}</dd></div>
            <div><dt>Published externally</dt><dd>{visible.published===null ? "Waiting" : "Revision "+visible.published}</dd></div>
            {#if visible.checked_ms}<div><dt>Last checked</dt><dd>{timestamp(visible.checked_ms)}</dd></div>{/if}
          </dl>
          {#if current.native_directory}
            <div class="directory">
              <small>Folder in {name(current.assignment)}</small>
              <code dir="ltr">{#each current.native_directory.split("/") as part}{#if part}{part}/<wbr/>{/if}{/each}</code>
            </div>
          {/if}
          {#if current.source_warning}<p class="op-warning">{current.source_warning}</p>{/if}
          {#if visible.reason}<p class="op-warning">{visible.reason}</p>{/if}
          <StorageIssues status={visible}/>
          {#if visible.state==="awaiting_approval"}<small>Only the owner can approve external file access from Drive.</small>{/if}
          <div class="op-flex">
            <button class="text-button" onclick={()=>load()} disabled={busy}>Refresh status</button>
            {#if current.native_directory}
              <CopyButton class="small" label="Copy path" text={current.native_directory}/>
            {/if}
          </div>
        </div>
        {#if !current.source_warning && current.confidentiality==="plaintext" && !current.parent && (current.import || (!op && visible.state==="awaiting_approval"))}
          {#key [current.id,current.import?.withdraw,visible.server_sharing?.limit,visible.server_sharing?.access].join("/")}
            <ImportSettings sources={available} selected={current.import} sharing={visible.server_sharing} {busy} workers={page.workers} {submit}/>
          {/key}
        {/if}
      {/if}
      {#if reversing && op}
        <div class="report" aria-live="polite">
          <strong>Move back to {name(op.source)}?</strong>
          <div class="route"><span>{location(op.destination)}</span><ArrowRight size={15}/><span>{name(op.source)} · Managed</span></div>
          {#if op.copied_bytes}<small>Already copied to {name(op.destination)} · {binarySize(op.copied_bytes)}</small>{/if}
        </div>
      {:else if op}
        <div class="report" aria-live="polite">
          <div class="op-flex"><strong>{op.stage==="complete"?(op.destination||op.returning?"Move complete":"Usage measured"):stage[op.stage]}</strong>
            {#if op.stage==="reviewing"||op.stage==="copying"}<Spinner/>{:else if op.stage==="complete"}<Check size={17} color="#087a5a"/>{/if}
          </div>
          {#if op.destination||op.returning}
            <div class="route"><span>{location(op.source)}</span><ArrowRight size={15}/><span>{location(op.destination)}</span></div>
          {/if}
          <dl>
            {#if !op.returning}
              <div><dt>Referenced objects</dt><dd>{count(op.reviewed_objects)} · {binarySize(op.reviewed_bytes)}</dd></div>
            {/if}
            {#if op.inherited_bytes}
              <div><dt>Retained in original pool</dt><dd>{binarySize(op.inherited_bytes)}</dd></div>
            {/if}
            {#if op.destination||op.returning}
              {#if !op.returning}<div><dt>Estimated transfer</dt><dd>{binarySize(op.planned_bytes)}</dd></div>{/if}
              {#if op.stage!=="reviewing"&&op.stage!=="ready"}
                <div><dt>Copied and verified</dt><dd>{binarySize(op.copied_bytes)}</dd></div>
              {/if}
            {/if}
          </dl>
          {#if op.stage==="copying"&&op.planned_bytes}
            <progress aria-label="Estimated transfer progress" value={Math.min(op.copied_bytes,op.planned_bytes)} max={op.planned_bytes}></progress>
          {/if}
          {#if op.problem}<p class="op-warning">{op.problem} Check the affected storage and resume when ready.</p>{/if}
          {#if op.inherited_bytes}<small>Shared objects follow the space that owns them.</small>{/if}
          <small>{timestamp(op.updated_ms)}</small>
        </div>
      {:else}
        <div class="op-flex"><span>Storage pool</span><strong>{location(current.assignment)}</strong></div>
      {/if}
      {#if !page.workers}
        <p class="op-warning">Enable background workers to measure or move this space.</p>
      {/if}
      {#if op?.stage==="ready"}
        {#if op.source?.pool===op.destination?.pool}
          <p>Only the layout changes. The pool, space ID and privacy setting stay the same.</p>
        {:else}
          <p>New uploads will go to <b>{name(op.destination)}</b> immediately. Sync verifies each copy before switching reads. Keep both pools online through the seven-day cleanup period.</p>
        {/if}
        {#if op.destination?.layout==="native"}{@render explanation(current.confidentiality)}{/if}
        {#if !online(op.destination?.pool)&&!(issue&&failedPool===op.destination?.pool)}<p class="op-warning">The destination is offline. Restore the connection before starting the move.</p>{/if}
      {:else if reversing&&op}
        <p>New uploads will go back to <b>{name(op.source)}</b> immediately. Sync will copy back files from {name(op.destination)} and verify each one. If that pool goes offline, restore its connection and resume the move to finish.</p>
        {#if op.source?.layout==="native"}<p>Sync will use managed storage. Your previous external folder will stay disconnected.</p>{/if}
      {:else if op?.stage==="copying"||op?.stage==="paused"||op?.stage==="failed"}
        <p>New uploads go to <b>{name(op.destination)}</b>. Pausing stops the background copies. Keep both pools online.</p>
        {#if !online(op.source?.pool)}<p class="op-warning">The previous pool is offline. Restore its connection before moving back.</p>{/if}
      {/if}
      {#if op?.stage==="ready" || reversing}
        {#if current.publication}
          {#if current.publication.server_sharing && current.publication.server_sharing.access!=="off"}
            <p class="op-warning">The owner must turn off server sharing in Drive before disconnecting this source.</p>
          {/if}
          <p class="op-warning">Stop outside writers and check pending changes. The old external files will stay in place with their existing permissions. Later changes there will no longer sync.</p>
          <label class="ack"><input type="checkbox" disabled={busy} bind:checked={consent}/>I have checked the external files and am ready to disconnect them.</label>
        {/if}
      {:else if !op || op.stage==="complete"}
        {#if options.length}
          <label>Destination pool
            <select bind:value={destination} disabled={busy||!page.workers}>
              <option value="">Choose a destination</option>
              {#each options as pool}<option disabled={pool.available===false} value={pool.name}>{pool.name} · {medium[pool.medium]}{pool.available===false?" · Offline":""}</option>{/each}
            </select>
          </label>
          {#if destination}
            <label>Destination layout
              <select bind:value={layout} disabled={busy||!page.workers}>
                <option value="managed">Managed · Sync objects</option>
                <option value="native">Native · {current.confidentiality==="plaintext"?"Ordinary files":"Protected files"}</option>
              </select>
            </label>
            {#if layout==="native" && !unchanged}{@render explanation(current.confidentiality)}{/if}
          {/if}
          <p>{unchanged ? "Change the layout to keep using this pool." : "Review the estimated transfer before starting. You can keep using the space during the move."}</p>
        {:else}
          <p>Measure the stored objects referenced by this space. This includes history and staged uploads. Account quotas also cover signed records.</p>
        {/if}
      {/if}
      {#if options.some(pool=>pool.available===false)}
        <Button disabled={busy} onclick={()=>void load()}>Refresh pool status</Button>
      {/if}
      {#if issue&&failedPool&&online(failedPool)}
        <p role="status">{failedPool} is back online. Review the move before trying again.</p>
        <details><summary>Last attempt</summary>{issue}</details>
      {:else if issue}
        <div role="alert" class="op-error">{issue}</div>
      {/if}
      {#if problem&&problem!==issue}<div role="alert" class="op-error">{problem}</div>{/if}
      <div class="modal-actions">
        {#if op?.stage==="ready"||op?.stage==="reviewing"}
          <Button disabled={busy} onclick={()=>submit("dismiss")}>Discard review</Button>
          {#if op.stage==="ready"}<Button class="primary" disabled={busy||!page.workers||!online(op.destination?.pool)||blocked} onclick={()=>submit("start")}>{op.source?.layout==="native"?"Disconnect and move":"Start move"}</Button>{/if}
        {:else if op?.stage==="copying"}
          <Button disabled={busy} onclick={()=>submit("pause")}>Pause move</Button>
          <Button class="primary" disabled={busy} onclick={close}>Close</Button>
        {:else if reversing && op}
          <Button disabled={busy} onclick={()=>{returning="";consent=false;}}>Cancel</Button>
          <Button class="primary" disabled={busy||!page.workers||!online(op.source?.pool)||blocked} onclick={()=>submit("reverse")}>Confirm move back</Button>
        {:else if op?.stage==="failed"||op?.stage==="paused"}
          <Button disabled={busy||!page.workers||!online(op.source?.pool)} onclick={()=>{returning=op.revision;consent=false;issue="";}}>Move back</Button>
          <Button class="primary" disabled={busy||!page.workers||!online(op.destination?.pool)} onclick={()=>submit("resume")}>Resume move</Button>
        {:else}
          <Button disabled={busy||!page.workers} onclick={()=>submit("measure")}>Measure usage</Button>
          {#if options.length}
            <Button class="primary" disabled={busy||!destination||!online(destination)||unchanged||!page.workers} onclick={()=>submit("review")}>Review move</Button>
          {:else}
            <Button class="primary" disabled={busy} onclick={close}>Close</Button>
          {/if}
        {/if}
      </div>
    </div>
  </Modal>
{/if}

<style>
  .storage-form label.ack { display:flex; align-items:flex-start; gap:10px; line-height:1.45 }
  .ack input { flex:none; width:16px; height:16px; margin-top:2px; accent-color:var(--blue) }
  .storage-list { padding:0 20px }
  .space-row { display:grid; align-items:center; width:100%; gap:14px; text-align:left; grid-template-columns:34px minmax(120px,1fr) minmax(160px,.8fr) minmax(120px,.6fr) 16px; padding:16px 2px; color:var(--ink); font-size:13px; border-bottom:1px solid var(--line); overflow-wrap:anywhere }
  .space-row:last-child { border-bottom:0 }
  .space-row:hover .name strong,.space-row:focus-visible .name strong { color:var(--blue) }
  .space-icon { background:#edf3ff; color:var(--blue); width:34px; height:34px; border-radius:10px; display:grid; place-items:center }
  .name,.location { display:grid; gap:4px }
  .visibility,.route { display:flex; align-items:center; gap:6px; font-size:12px; font-weight:520; color:#326555 }
  .visibility.readable,.attention { color:#916018 }
  .visibility :global(svg),.route :global(svg) { flex:none }
  small,.storage-form p { color:var(--muted); line-height:1.5 }
  small { font-size:12px }
  .storage-form,.storage-form label,.identity,.report,dl { display:grid; gap:14px; min-width:0 }
  .storage-form { font-size:14px; color:var(--ink); overflow-wrap:anywhere }
  .storage-form label { gap:6px; font-size:13px }
  .storage-form .op-warning { color:#87510f; margin:0 }
  .identity { gap:5px }
  .identity>div { display:flex; justify-content:space-between; align-items:center; gap:8px; flex-wrap:wrap }
  .directory { display:grid;gap:3px;min-width:0 }
  .identity code,.directory code { font-size:12px; user-select:all; overflow-wrap:anywhere }
  .report { background:#f6f8fb; border:1px solid var(--line); border-radius:13px; padding:15px; gap:10px }
  .route { color:var(--blue); font-size:14px; gap:9px }
  dl { gap:7px; margin:0; font-size:13px }
  dl>div { display:flex; gap:12px; justify-content:space-between }
  dd { margin:0; text-align:right; font-variant-numeric:tabular-nums }
  progress { width:100%; height:6px; accent-color:var(--blue) }
  @media(max-width:1020px) {
    .space-row { grid-template-columns:32px minmax(0,1fr) minmax(0,.6fr) 16px; gap:8px 10px }
    .visibility { grid-column:2/4; grid-row:2 }
    .location { text-align:right }
  }
  @media(max-width:490px) {
    .storage-list { padding:0 14px }
    .space-row { grid-template-columns:minmax(0,1fr) minmax(0,.8fr) 16px }
    .space-icon { display:none }
    .visibility { grid-column:1/3 }
    .modal-actions { flex-wrap:wrap }
  }
</style>
