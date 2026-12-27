<script lang="ts">
  import { Send, FileText, Users, Link2, FolderOpen, ArrowRight, LockKeyhole, ArrowUpRight, MailCheck } from "@lucide/svelte";
  import {brief,bytes, type Output} from "./model";
  import type {Lab} from "./lab.svelte";
  import TableLinks from "./TableLinks.svelte";
  import Journey from "./Journey.svelte";

  import Safety from "./Safety.svelte";
  let {lab}:{lab:Lab}=$props();
  let links=$state(false);
  let step=$state(0);
  let role=$state("writer");
  let selected=$state("writer");
  let history=$state(false);
  let race=$state(false);
  let direct=$state(false);
  let comparison=$state<{first:string;second:string;labels:[string,string]}>();
  let limit=$state(1024);
  let reply=$state("See you at the station.");
  let id=$state(""),space=$state(""),recipient=$state("");
  let notice=$state("");
  let info=$state<{text:string;privateVisible:boolean;versions:number;ownerVersions:number}>();
  let sent=$state(0);
  let trace=$derived(lab.history.find(r=>r.events[0]?.id===sent));
  let conflicts=$derived(trace?.events.filter(e=>e.code==="head_conflict")??[]);
  let lease=$derived(trace?.events.find(e=>e.path?.endsWith("/lease")));
  let note=$state("The next train leaves at 9:00.");
  let link=$state("");
  let revoked=$state(false);
  let read=$state("");
  let denied=$state(false);
  const roles=["writer","reader","admin"];
  let blocked=$derived(!lab.current!.up||lab.current!.devices.some((d,i)=>!d.online&&(i!==2||d.id)));
  function follow(eid:number){
    if(!trace)return;
    lab.show(lab.history.indexOf(trace));
    lab.locate(eid);
    lab.go("traffic");
  }
  function browse(i:number){
    lab.device=i;
    lab.chosen=space;
    lab.modal="files";
  }
  async function send(op:string,title:string){
    const value=await lab.one(title,{op:"share-"+op,history,race,direct,role:op==="role"?selected:role,text:reply,bytes:limit?limit*1024:undefined});
    if(!value)return;
    if(op==="invite"){
      sent=lab.activeRun.events[0].id;
      id=String(value.id);
      recipient=String(value.recipient);
      space=String(value.space);
      selected=role;
      info=undefined;
      step=1;
      comparison=undefined;
      notice=direct?"The guide passed a link with a secret to Sam’s client.":value.delivered?"Invite delivered to Sam’s local inbox. The folder now has its own space.":"Invitation created. Check the guest’s inbox.";
    }
    if(op==="inspect"){
      step=2;
      notice="Sam inspected the invitation as a "+value.role+". "+(value.found?"Found in the inbox.":"The invite is available by link.");
    }
    if(op==="accept"){
      step=3;
      comparison={first:String(value.checked),second:String(value.present),labels:["From the signed reply","From the two accounts here"]};
      notice="The laptop checked the signature on Sam’s reply. Compare all 12 groups with Sam before you share.";
    }
    if(op==="safety"){
      comparison={first:String(value.laptop),second:String(value.sam),labels:["Laptop’s member list","Sam’s member list"]};
      notice="Both devices made the number again from the accounts in the folder.";
    }
    if(op==="complete"||op==="role"||op==="check"){
      step=4;
      comparison=undefined;
      info=value as typeof info;
      const members=value.members as {role:string;inherited:boolean}[];
      role=members.find(m=>!m.inherited)!.role;
      selected=role;
      notice="Sam is a "+role+". The shared space has "+members.length+" members.";
    }
    if(op==="budget"){
      const writers=value.writers as {account_id:string;bytes:number;limit:number|null}[];
      const w=writers.find(w=>w.account_id===recipient);
      notice=w?"Sam used "+bytes(w.bytes)+" · "+(w.limit==null?"Unlimited":bytes(w.limit)+" limit"):"Writer limit saved.";
    }
    if(op==="reply")notice="The laptop received reply.txt. Sam wrote “"+value.received+"”";
    if(op==="remove"||op==="cancel"){
      notice=op==="remove"?"Removed Sam. "+value.members+" member remains. Existing local copies may still be readable.":"Cancelled the invitation.";
      step=0;info=undefined;sent=0;comparison=undefined;
    }
    if(op==="reply")lab.reveal("log",space);
    else if(step===4||op==="remove")lab.reveal("member",space+recipient);
    else lab.reveal("invite",id);
  }
  async function publicLink(op:string,title:string){
    const result=await lab.one(title,{op:"share-link"+op,text:note});
    if(!result){
      if(revoked&&op==="-read"&&lab.activeRun.events.some(e=>e.status===401||e.status===403)){
        denied=true;
        read="";
        lab.error="";
        lab.pane="traffic";
      }
      return;
    }
    denied=false;
    read="";
    if(op===""){
      link=String(result.space);
      revoked=false;
    }
    if(op==="-read")read=String(result.text)+" · "+bytes(Number(result.bytes));
    if(op==="-revoke")revoked=true;
    lab.reveal("link_token");
  }
</script>
<div class="stack">
  <div class="row between">
    <div class="segments">
      <button aria-pressed={!links} onclick={()=>links=false}><Users size={14}/>Folder invite</button>
      <button aria-pressed={links} onclick={()=>links=true}><Link2 size={14}/>Read-only link</button>
    </div>
    {#if !links}<Journey stages={["Invite","Inspect","Accept","Approve"]} {step}/>{/if}
  </div>
  {#if links}
    <div class="split">
      <div class="boxed stack">
        <h3>Owner · welcome.txt</h3>
        <label class="control">File contents<input bind:value={note} maxlength={8192} disabled={!!link&&!revoked}/></label>
        <div class="row">
          {#if !link||revoked}
            <button class="btn primary" onclick={()=>publicLink("","Create a read-only link")}>Create read-only link</button>
          {:else}
            <button class="btn danger" onclick={()=>publicLink("-revoke","Remove link access")}>Revoke link</button>
          {/if}
        </div>
      </div>
      <div class="boxed stack">
        <div class="row between"><h3>Anonymous visitor</h3>{#if link}<code>{brief(link)}</code>{/if}</div>
        <p class="hint">Open in a fresh SDK client each time. The URL stays in the worker and works only on this server.</p>
        <div class="row"><button class="btn" disabled={!link} onclick={()=>publicLink("-read","Open as anonymous visitor")}>Open as visitor <ArrowUpRight size={14}/></button></div>
        {#if read}<div class="tip ok">{read}</div>{:else if denied}<div class="tip ok">The server denied the visitor after revocation.</div>{:else if revoked}<div class="tip warn">Access revoked. Try opening the link again.</div>{/if}
      </div>
    </div>
    <TableLinks {lab} tables={["link_token","link_token_by_space",["member",link],["keyring",link]]}/>
  {:else}
    {#if blocked}
      <div class="tip warn">This sequence uses the laptop, phone, guest and server. Reconnect them to continue.
        <button class="text-btn" onclick={()=>lab.run("Reconnect participants",[{op:"server",on:true},...lab.connections(true),{op:"online",device:2,on:true}])}>Reconnect all</button>
      </div>
    {/if}
    <div class="split">
      <div class="stack boxed">
        <div class="row between"><h3>Trip plans / team</h3>{#if space&&step}<code title={space}>{brief(space)}</code>{/if}</div>
        <div class="tree">
          <div class="row"><FolderOpen size={16}/>team <ArrowRight size={13}/><span>{step?"Separate space":"Share this folder"}</span></div>
          <div class="row"><FileText size={15}/>plan.txt <span class="muted">{info?"Day two":"Day one"}</span></div>
          {#if info&&lab.current!.devices[0].spaces.find(s=>s.id===space)?.nodes.some(n=>n.name==="reply.txt")}<div class="row"><FileText size={15}/>reply.txt</div>{/if}
        </div>
        <div class="row"><LockKeyhole size={15}/>private.txt <span class="muted">Parent space only</span></div>
        {#if comparison}<Safety {...comparison}/>{/if}
        {#if info}
          <div class="row tight"><button class="btn" onclick={()=>browse(0)}>Open as owner</button><button class="btn" onclick={()=>browse(2)}>Open as Sam</button></div>
          <div class="tip">{info.versions} of {info.ownerVersions} versions visible to Sam. {info.privateVisible?"Private file visible.":"Private file absent."}</div>
        {:else if step}
          <div class="row small"><MailCheck size={15}/><span class="muted">Recipient</span><code title={recipient}>{brief(recipient,12)}</code><span class="chip">{role}</span></div>
        {:else}
          <p class="hint">Each invitation creates a new sample trip. The SDK moves the team folder into a child space and leaves private files behind.</p>
        {/if}
      </div>
      <div class="stack boxed">
        <div class="row between"><h3>Sam · sam@example.org</h3>{#if step===4}<span class="chip">{role}</span>{/if}</div>
        {#if step===0}
          <div class="row">
            <label class="control grow">Role<select bind:value={role}>{#each roles as r}<option value={r}>{r}</option>{/each}</select></label>
            <label class="row"><input type="checkbox" bind:checked={history}/> Include history</label>
          </div>
          <label class="row"><input type="checkbox" bind:checked={direct}/> Give Sam the invitation link yourself</label>
          {#if direct}<p class="hint">The link adds a secret that both devices use to check the reply. It stays inside this page.</p>{/if}
          <label class="row"><input type="checkbox" bind:checked={race}/> Race three phone writes against sharing</label>
          {#if race}<p class="hint">Force repeated head conflicts so the SDK requests a short lease to finish the promotion.</p>{/if}
          <div class="row"><button class="btn primary" disabled={blocked} onclick={()=>send("invite","Send folder invitation")}><Send size={14}/> Invite Sam</button></div>
        {:else if step<4}
          <p class="hint">{step===1?"Check the invitation on the guest device before accepting.":step===2?"Accept as Sam to send the guest’s identity to the laptop.":"The owner will update plan.txt before granting access. Look at how much history reached the guest."}</p>
          <div class="row">
            {#if step===1}<button class="btn primary" disabled={blocked} onclick={()=>send("inspect","Inspect Sam’s inbox")}>Inspect invitation</button>
            {:else if step===2}<button class="btn primary" disabled={blocked} onclick={()=>send("accept","Accept as Sam")}>Accept as Sam</button>
            {:else}<button class="btn primary" disabled={blocked} onclick={()=>send("complete","Grant access to Sam")}>Approve access</button>{/if}
            <button class="text-btn danger" onclick={()=>send("cancel","Cancel invitation")}>Cancel invitation</button>
          </div>
        {:else}
          <div class="row">
            <select aria-label="New role" bind:value={selected}>{#each roles as r}<option value={r}>{r}</option>{/each}</select>
            <button class="btn compact" disabled={selected===role||blocked} onclick={()=>send("role","Update Sam’s role")}>Change role</button>
            <button class="text-btn danger" disabled={blocked} onclick={()=>send("remove","Remove Sam")}>Remove Sam</button>
          </div>
          {#if role!=="reader"}
            <div class="row bottom">
              <label class="control grow">reply.txt<input bind:value={reply} maxlength={8192}/></label>
              <button class="btn primary" disabled={blocked} onclick={()=>send("reply","Send reply from Sam")}>Reply as Sam</button>
            </div>
            <div class="row bottom">
              <label class="control grow">Writer limit in KiB · 0 for unlimited<input type="number" bind:value={limit} min="0" max="1048576"/></label>
              <button class="btn" disabled={blocked||!Number.isInteger(limit)||limit<0||limit>1048576} onclick={()=>send("budget","Set writer limit")}>Apply limit</button>
            </div>
          {:else}
            <p class="hint">Readers can read the current plan. Grant writer access to let Sam respond.</p>
          {/if}
          <div class="row"><button class="text-btn" disabled={blocked} onclick={()=>send("safety","Compare the numbers in both member lists")}>Compare safety numbers</button></div>
          <div class="row"><button class="text-btn" disabled={blocked} onclick={()=>send("check","Read shared plan")}>Read plan as Sam</button>{#if info}<span class="muted plan">{info.text}</span>{/if}</div>
        {/if}
      </div>
    </div>
    {#if notice}<div class="tip ok">{notice}</div>{/if}
    {#if conflicts.length}
      <div class="row small race">
        <strong>Folder promotion</strong>
        {#each conflicts as e,i}
          <ArrowRight size={12}/><button class="chip" onclick={()=>follow(e.id)}>#{i+1} · {e.status} conflict</button>
        {/each}
        {#if lease}<ArrowRight size={12}/><button class="chip ok" onclick={()=>follow(lease!.id)}>POST lease <ArrowUpRight size={12}/></button>{/if}
      </div>
    {/if}
    <TableLinks {lab} tables={[["invite",id],["member",space+recipient],["keyring",space],"space_child","lease"]}/>
  {/if}
</div>

<style>
  .tree{padding:12px;border-radius:8px;background:#eeecff;color:#5c42c2}
  .tree .row+.row{padding:8px 0 0 25px;color:#484e6f}
  .tree .row:first-child{font-size:13px;font-weight:570}
  .tree .row:first-child span{font-weight:460;font-size:12px}
  .race{font-size:12px;color:var(--secondary)}
  .race button{display:flex;align-items:center;gap:5px;background:#fff3e3;color:#a15518}
  .race button.ok{background:#e2faf3;color:#167764}
  .race button:hover{text-decoration:underline}
  .plan{overflow-wrap:anywhere}
</style>
