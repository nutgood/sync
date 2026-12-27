<script lang="ts">
  import { FileText, FolderLock, FolderOpen, ShieldCheck, Bot } from "@lucide/svelte";
  import {brief,bytes} from "./model";
  import type {Lab} from "./lab.svelte";
  import Journey from "./Journey.svelte";
  import TableLinks from "./TableLinks.svelte";

  let {lab}:{lab:Lab}=$props();
  let id=$state("");
  let share=$state("");
  let revoked=$state(false);
  let expires=$state(0);
  let parentVisible=$state(false);
  let role=$state("writer");
  let ttl=$state(60);
  let limit=$state(1024);
  let history=$state(false);
  let checkpoint=$state(true);
  let text=$state("Indexed the meeting agenda.");
  let outcome=$state("");
  let expired=$derived(expires>0&&lab.current!.now>=expires);
  let writable=$derived(role==="writer");
  async function run(op:string,title:string){
    const value=await lab.one(title,{op:"machine-"+op,minutes:ttl,role,bytes:writable&&limit?Math.round(limit*1024):undefined,history,text,checkpointer:writable&&checkpoint});
    if(!value)return;
    id=String(value.id);
    revoked=Boolean(value.revoked);
    switch(op){
      case "register":
        expires=0;share="";
        outcome="Registered the indexer with its own identity and signing key.";
        break;
      case "grant":
        share=String(value.space);
        parentVisible=!!value.parentVisible;
        expires=Number(value.expires);
        outcome="Granted "+role+" access to /Team until "+new Date(expires).toLocaleString()+".";
        break;
      case "read":outcome="Indexer read agenda.txt — "+value.text;break;
      case "write":outcome="Laptop received report.txt from "+brief(String(value.author))+" — "+value.text;break;
      case "checkpoint":outcome="Indexer signed checkpoint #"+value.checkpoint+".";break;
      case "revoke":outcome="Removed "+value.removed+" grants. Indexer session "+(value.signedIn?"still active.":"denied.");break;
      case "list":outcome=revoked?"This service is revoked.":"This service is registered.";break;
    }
    if(op==="grant")lab.reveal("member",share+id);
    else if(op==="write")lab.reveal("writer_used",share+id);
    else if(op==="checkpoint")lab.reveal("checkpoint",share);
    else lab.reveal("account",id);
  }
</script>

<div class="stack">
  <div class="split">
    <div class="boxed stack">
      <Journey stages={["Register","Grant","Run","Revoke"]} step={revoked?4:share?2:id?1:0}/>
      <div class="row"><Bot size={17}/><strong>Indexer</strong>
        {#if id}<code title={id}>{brief(id,10)}</code><button class="text-btn" onclick={()=>run("list","Read service registry")}>Check status</button>{/if}
      </div>
      {#if !id||revoked}
        <p class="hint">Create a service account that can sign in on its own. Give it a folder, a time limit and a budget, then check the results from the owner’s laptop.</p>
        <div class="row"><button class="btn primary" onclick={()=>run("register","Register indexer")}>{revoked?"Register new service":"Register indexer"}</button></div>
      {:else if !share}
        <div class="row bottom">
          <label class="control grow">Role<select bind:value={role}><option value="writer">Writer</option><option value="reader">Reader</option></select></label>
          <label class="control grow">Minutes<input type="number" min="1" max="10080" bind:value={ttl}/></label>
          {#if writable}<label class="control grow">Limit in KiB<input type="number" min="0" max="1048576" bind:value={limit}/></label>{/if}
        </div>
        <div class="row"><label class="row"><input type="checkbox" bind:checked={history}/> Past versions</label>
          {#if writable}<label class="row"><input type="checkbox" bind:checked={checkpoint}/> Sign checkpoints</label>{/if}
        </div>
        <div class="row">
          <button class="btn primary" disabled={!Number.isInteger(ttl)||ttl<1||ttl>10080||writable&&(!Number.isInteger(limit)||limit<0||limit>1048576)} onclick={()=>run("grant","Delegate Reports / Team")}>Grant access</button>
          {#if writable}<span class="muted">{limit?bytes(limit*1024):"No writer limit"}</span>{/if}
        </div>
      {:else}
        {#if expired}<div class="tip warn">The grant has expired. The service may still hold local copies.</div>{/if}
        <div class="row">
          <span class="chip">{role}</span>
          <button class="btn compact" onclick={()=>run("read","Read agenda as indexer")}>Read agenda</button>
          {#if writable&&checkpoint}<button class="btn compact" onclick={()=>run("checkpoint","Sign checkpoint as indexer")}>Sign checkpoint</button>{/if}
        </div>
        {#if writable}
          <div class="row bottom"><label class="control grow">report.txt<input bind:value={text} maxlength={8192}/></label>
          <button class="btn primary" onclick={()=>run("write","Write a report as indexer")}>Write report</button></div>
        {/if}
      {/if}
      {#if id&&!revoked}<div class="row"><button class="text-btn danger" onclick={()=>run("revoke","Revoke indexer and test access")}>Revoke service</button></div>{/if}
    </div>
    <div class="boxed stack">
      <h3>Reports</h3>
      <div class={["branch",{enabled:!!share&&!revoked&&!expired}]}>
        <div class="row"><FolderOpen size={16}/><strong class="grow">Team</strong>
          {#if share&&!revoked}<span>{expired?"Expired":role}</span>{:else}<span>{revoked?"Revoked":"Proposed scope"}</span>{/if}
        </div>
        <div class="row indent"><FileText size={15}/>agenda.txt</div>
        {#if lab.current!.devices[0].spaces.find(s=>s.id===share)?.nodes.some(n=>n.name==="report.txt")}<div class="row indent"><FileText size={15}/>report.txt</div>{/if}
      </div>
      <div class="row"><FolderLock size={16}/><strong class="grow">private.txt</strong>
        <span class="muted">{share&&!revoked?(parentVisible?"Parent visible":"Parent inaccessible"):"Outside scope"}</span>
      </div>
      <p class="hint">The SDK promotes Team into its own space. Watch the member and writer records as the service operates.</p>
    </div>
  </div>
  {#if outcome}<div class="tip row"><ShieldCheck size={16}/><span class="grow">{outcome}</span></div>{/if}
  <TableLinks {lab} tables={[["account",id],["member",share+id],["writer_used",share+id],["checkpoint",share]]}/>
</div>
<style>
 .branch{border-radius:8px;background:#eeeff6;color:#5b607a;padding:12px;font-size:12px}
 .branch.enabled{background:#e2faf3;color:#167764}
 .indent{padding-left:26px;margin-top:10px}
</style>
