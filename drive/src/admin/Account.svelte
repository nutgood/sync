<script lang="ts">
  import { ArrowLeft, Ban, Bot, Boxes, ChevronRight, HardDrive, KeyRound, Laptop, LockKeyholeOpen, LogOut, ShieldCheck, SlidersHorizontal } from "@lucide/svelte";
  import { binarySize, short } from "../common";
  import { errorText, percent, status, timestamp, type Change, type Controls, type Detail, type Section } from "./api";
  import Button from "../ui/Button.svelte";
  import CopyButton from "../ui/CopyButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import Modal from "../ui/Modal.svelte";
  import Avatar from "./Avatar.svelte";
  import Storage from "./Storage.svelte";

  type Prompt={title:string;description:string;confirm:string;change:Change;danger?:boolean};
  let {api,summary,refresh,inform,id,section}:Controls & {id:string;section:Section}=$props();
  let data=$state.raw<Detail>();
  let prompt=$state.raw<Prompt>();
  let issue=$state("");
  let problem=$state("");
  let work=$state(false);
  let setting=$state(false);
  let isDefault=$state(true);
  let quota=$state<number|undefined>();
  let unit=$state(1024**3);
  const choices=[{name:"MiB",size:1024**2},{name:"GiB",size:1024**3},{name:"TiB",size:1024**4}] as const;
  const desired=$derived(isDefault ? (data?.user.planQuota??0) : Math.round((quota??0)*unit));
  const person=$derived(data?.user.kind==="person");
  const resetHold=$derived(data?.user.resetAt==null ? "" :
    "The reset scheduled for "+timestamp(data.user.resetAt)+" is on hold. After you restore access, the owner will have at least seven days to cancel it.");
  const locked=$derived(data?.user.revoked||data?.user.status==="reset");
  $effect(()=>{
    void summary.at;
    let active=true;
    problem="";
    void api.request<Detail>("/users/"+id).then(d=>{if(active)data=d;}).catch(e=>{if(active)problem=errorText(e);});
    return ()=>{active=false;};
  });
  function editQuota() {
    if (!data) return;
    const bytes=data.user.quota;
    unit=[...choices].reverse().find(u=>bytes>=u.size && bytes%u.size===0)?.size??1024**2;
    quota=bytes/unit;
    isDefault=!data.user.customQuota;
    issue="";
    setting=true;
  }
  function close(){prompt=undefined;setting=false;issue="";}
  async function submit(change:Change) {
    if (work) return;
    work=true;issue="";
    try{
      await api.request("/users/"+id,"PATCH",change);
      close();
      await refresh();
      inform(change.action==="quota"?"Storage quota updated":"Access updated");
    } catch(e){issue=errorText(e);}
    finally {work=false;}
  }
</script>

<a class="op-back" href={"#"+section}><ArrowLeft size={15}/>{section==="services"?"Service accounts":"Users"}</a>
{#if problem}<div class="op-error" role="alert">{problem}</div>{/if}
{#if data}
  {const u=$derived(data.user)}
  <section class="op-panel op-profile">
    <div class="op-profile-main">
      <Avatar user={u}/>
      <div class="op-grow">
        <div class="op-name"><h1><bdi>{u.name}</bdi></h1><span class={["op-status",{good:status(u)==="Active",warn:status(u).includes("uspended")}]}>{status(u)}</span></div>
        <p>{u.source} {person?"account":"identity"}{u.emailUnverified?" · Unverified email":""} · Created {timestamp(u.created)}{u.email && u.email!==u.name?" · "+u.email:""}</p>
      </div>
      <div class="op-actions">
        {#if !locked}
          {#if u.status==="suspended"}
            <Button icon={ShieldCheck} onclick={()=>prompt={title:"Restore access",description:"This account can sign in again. Device blocks and revoked keys stay in effect."+(resetHold?" "+resetHold:""),confirm:"Restore account",change:{action:"restore"}}}>Restore access</Button>
          {:else}
            <Button icon={LogOut} disabled={!person&&!u.sessions} onclick={()=>prompt={
              title:"End all sessions",description:person ?
                "End all open connections and require a fresh sign-in on each device. Unsynced edits stay on the devices." :
                "Disconnect this service. An authorized service can sign in again with its own keys. Suspend it to prevent this.",
              confirm:"End sessions",danger:true,change:{action:"endSessions"}}}>End sessions</Button>
            <Button icon={Ban} class="red" onclick={()=>prompt={
              title:"Suspend account",description:person?
                "Stop sign-in and disconnect every device and owned service. Shared copies and stored files remain intact. This action is reversible."+
                (u.resetAt!=null?" This will also pause the account reset scheduled for "+timestamp(u.resetAt)+".":"") :
                "Disconnect the service and prevent it from signing in. Access already granted by its owner will resume if you restore it.",
              confirm:"Confirm suspension",danger:true,change:{action:"suspend"}}}>Suspend</Button>
          {/if}
        {/if}
      </div>
    </div>
    <div class="op-id"><code>{u.id}</code><CopyButton class="small" label="Copy ID" text={u.id}/></div>
    {#if u.resetAt!=null}
      <div class="op-warning" role="status">
        {#if u.status==="suspended"}
          <span><strong>Account reset on hold.</strong> {resetHold}</span>
        {:else}
          <span><strong>Account reset pending.</strong> On {timestamp(u.resetAt)} the owner will lose access to their data. They can cancel the reset from a device with their primary key.</span>
        {/if}
      </div>
    {/if}
    {#if data.owner}<p>Owner <a class="op-link" href={"#users/"+data.owner.id}><bdi>{data.owner.name}</bdi></a></p>{/if}
  </section>

  {#if person}
    <section class="op-panel">
      <div class="op-panel-head"><h2><HardDrive size={18}/>Storage</h2>
        <Button icon={SlidersHorizontal} class="small" disabled={locked} onclick={editQuota}>Edit quota</Button>
      </div>
      <div class="op-quota">
        <div class="op-flex"><div><strong>{binarySize(u.used)}</strong><span> of {binarySize(u.quota)}</span></div>
          <span>{percent(u.used,u.quota)}% used</span>
        </div>
        <progress class={{over:u.used>=u.quota}} value={u.used} max={Math.max(u.quota,1)} aria-label="Storage quota"></progress>
        <div class="op-flex"><span>{u.plan} plan · {u.customQuota?"Custom quota":"Plan quota"}</span><span>{binarySize(u.reserved)} reserved · {binarySize(u.stored)} total stored</span></div>
        {#if u.used+u.reserved>=u.quota}<p class="op-warning">At or above quota. New writes may be blocked.</p>{/if}
        {#if summary.host.plans.length>1}
          <label>Storage plan<select value={u.plan} disabled={locked} onchange={e=>{
            const name=e.currentTarget.value;
            e.currentTarget.value=u.plan;
            if (name!==u.plan) prompt={title:"Change plan",description:"Apply the "+name+" plan. A custom quota takes precedence.",confirm:"Change plan",change:{action:"plan",name}};
          }}>{#each summary.host.plans as plan}<option value={plan.name}>{plan.name} · {binarySize(plan.quota)}</option>{/each}</select></label>
        {/if}
      </div>
    </section>
  {/if}

  <section class="op-panel">
    <div class="op-panel-head"><h2><Boxes size={18}/>Namespaces</h2><span>{data.namespaces.length}</span></div>
    {#if data.namespaces.length}
      <div class="op-scroll"><table class="op-list" aria-label="Account namespaces">
        <thead><tr><th>Namespace</th><th>Owned spaces</th><th>Shared with account</th><th>Used</th><th>Reserved</th><th>Limit</th></tr></thead>
        <tbody>{#each data.namespaces as item (item.name)}
          <tr><td><a class="op-link" href={"#"+(person?"users":"services")+"/"+item.name}>{item.name}</a>
            <p>{item.metered?"Account quota":"Unmetered"}{item.verified?" · Verified":""}</p></td>
            <td>{item.owned}</td><td>{item.shared}</td><td>{binarySize(item.used)}</td><td>{binarySize(item.reserved)}</td>
            <td>{item.limit===null?"—":binarySize(item.limit)}</td>
          </tr>
        {/each}</tbody>
      </table></div>
      <div class="op-footer"><span>Shared spaces count toward their owner’s storage.</span></div>
    {:else}<div class="op-empty">No active namespaces for this account.</div>{/if}
  </section>

  {#if person&&!locked}
    {#key id}<Storage {api} {id} {summary} {inform}/>{/key}
  {/if}

  {#if data.libraries?.length}
    <section class="op-panel">
      <div class="op-panel-head"><h2><HardDrive size={18}/>Filesystem libraries</h2>
        <span class="op-flex"><LockKeyholeOpen size={15}/>Unencrypted on server</span>
      </div>
      <div class="op-scroll"><table class="op-list" aria-label="Filesystem libraries">
        <thead><tr><th>Library</th><th>Access</th><th>Version history</th><th>Trash retention</th></tr></thead>
        <tbody>{#each data.libraries as library (library.id)}
          <tr>
            <td>{library.name}<p><code>{library.id}</code></p></td>
            <td>{({reader:"Reader",editor:"Editor",owner:"Owner"})[library.access]}</td>
            <td>{library.history==="full"?"All observed changes":"Sync replacements"}
              <p>{library.keep} prior {library.keep===1?"version":"versions"} per file</p></td>
            <td>{library.trashDays===undefined?"Until emptied":library.trashDays+(library.trashDays===1?" day":" days")}</td>
          </tr>
        {/each}</tbody>
      </table></div>
      <div class="op-footer"><span>Access is configured on the host. These files use the host filesystem and are outside the account quota.</span></div>
    </section>
  {/if}

  {#if !person}
    <section class="op-panel">
      <div class="op-panel-head"><h2>Service grants</h2><span>{data.grants.length}</span></div>
      {#if data.grants.length}
        <div class="op-scroll"><table class="op-list" aria-label="Service grants">
          <thead><tr><th>Space</th><th>Role</th><th>Writer limit</th><th>Checkpoint</th><th>Expires</th></tr></thead>
          <tbody>{#each data.grants as grant (grant.space)}
            <tr><td><code title={grant.space}>{short(grant.space)}</code><p>{grant.namespace}</p></td><td>{grant.role}{grant.inherited?" · Inherited":""}</td>
              <td>{binarySize(grant.limit)}</td><td>{grant.checkpoint?"Yes":"No"}</td><td>{timestamp(grant.expires)}</td></tr>
          {/each}</tbody>
        </table></div>
      {:else}<div class="op-empty">No current grants.</div>{/if}
      <div class="op-footer">Only the owner can change these signed permissions.</div>
    </section>
  {/if}
  <section class="op-panel">
    <div class="op-panel-head"><h2><Laptop size={18}/>Devices</h2><span>{data.devices.length}</span></div>
    <div class="op-rows">
      {#each data.devices as device (device.id)}
        <div>
          <span class="op-avatar tone-0"><Laptop size={17}/></span>
          <div class="op-grow"><strong><bdi>{device.label}</bdi>{device.primary?" · Primary":""}</strong>
            <span title={device.id}>{short(device.id)}{device.signin?" · Last sign-in "+timestamp(device.signin):""}</span></div>
          {#if device.blocked}<span class="op-status warn">Blocked</span>{/if}
          {#if !locked && person}
            <Button class="small" onclick={()=>prompt=device.blocked ?
              {title:"Allow device",description:"Allow this device to sign in again if its signed keys are still valid.",confirm:"Allow device",change:{action:"allowDevice",device:device.id}} :
              {title:"Block device",description:"End sessions on "+device.label+" and prevent it from reconnecting. The signed device chain is unchanged.",danger:true,confirm:"Confirm block",change:{action:"blockDevice",device:device.id}}}>
              {device.blocked?"Allow":"Block device"}
            </Button>
          {/if}
        </div>
      {:else}<div class="op-empty">No current devices.</div>{/each}
    </div>
  </section>
  <section class="op-panel">
    <div class="op-panel-head"><h2><KeyRound size={17}/>Active sessions</h2><span>{data.sessions.length}</span></div>
    <div class="op-rows">
      {#each data.sessions as session (session.id)}
        <div>
          <div class="op-grow"><strong><bdi>{data.devices.find(d=>d.id===session.device)?.label??short(session.device)}</bdi></strong>
            <span>Opened {timestamp(session.created)} · Expires {timestamp(session.expires)}</span>
          </div>
          <Button class="small" onclick={()=>prompt={title:"End session",description:"Close this session now. The device can reconnect if its sign-in is still valid.",
            confirm:"Confirm sign-out",danger:true,change:{action:"endSession",session:session.id}}}>End session</Button>
        </div>
      {:else}<div class="op-empty">No active sessions.</div>{/each}
    </div>
  </section>
  {#if person}
    <section class="op-panel">
      <div class="op-panel-head"><h2><Bot size={18}/>Service accounts</h2><span>{data.services.length}</span></div>
      <div class="op-ranking">
        {#each data.services as service (service.id)}
          <a href={"#services/"+service.id}><Avatar user={service}/><div class="op-grow"><strong><bdi>{service.name}</bdi></strong><span>{short(service.id)}</span></div>
            <span class={["op-status",{good:status(service)==="Active"}]}>{status(service)}</span><ChevronRight size={16}/></a>
        {:else}<div class="op-empty">No service accounts.</div>{/each}
      </div>
    </section>
  {/if}

  {#if prompt}
    <Modal title={prompt.title} onClose={close} busy={work}>
      <strong><bdi>{u.name}</bdi></strong>
      <p>{prompt.description}</p>
      {#if issue}<div role="alert" class="notice error">{issue}</div>{/if}
      <div class="modal-actions">
        <Button disabled={work} onclick={close}>Cancel</Button>
        <Button disabled={work} class={prompt.danger?"danger":"primary"} onclick={()=>submit(prompt!.change)}>{prompt.confirm}</Button>
      </div>
    </Modal>
  {:else if setting}
    <Modal title="Edit storage quota" onClose={close} busy={work}>
      <p><strong><bdi>{u.name}</bdi></strong> currently uses {binarySize(u.used)}. The {u.plan} plan includes {binarySize(u.planQuota)}.</p>
      <form class="op-form" onsubmit={e=>{e.preventDefault();void submit({action:"quota",bytes:isDefault?null:desired});}}>
        <label><input type="checkbox" bind:checked={isDefault} disabled={work}/>Use the plan quota</label>
        {#if !isDefault}
          <div class="op-pair">
            <label>Storage limit<input type="number" min="0.001" step="any" max={Number.MAX_SAFE_INTEGER/unit} bind:value={quota} required disabled={work}/></label>
            <label>Unit<select bind:value={unit} disabled={work}>{#each choices as c}<option value={c.size}>{c.name}</option>{/each}</select></label>
          </div>
        {/if}
        {#if desired<=u.used+u.reserved}<p class="op-warning">This limit can block new uploads. Existing files stay in place.</p>{/if}
        {#if issue}<div role="alert" class="notice error">{issue}</div>{/if}
        <div class="modal-actions"><Button disabled={work} onclick={close}>Cancel</Button>
          <Button type="submit" class="primary" disabled={work||desired<=0}>Save quota</Button>
        </div>
      </form>
    </Modal>
  {/if}
{:else if !problem}<div class="op-loading"><Spinner/>Loading account…</div>{/if}
