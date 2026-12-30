<script lang="ts">
  import { LockKeyhole, ArrowRight, Database, ArrowUpRight, FileText, ShieldCheck, HardDrive, Eye } from "@lucide/svelte";
  import {bytes,brief,space,type Snapshot} from "./model";
  import type {Lab} from "./lab.svelte";
  import TableLinks from "./TableLinks.svelte";

  let {lab}:{lab:Lab}=$props();
  let view=$state("Compare storage");
  let input=$state("Meet at Riverside at 9:00.");
  let files=$state<{node:string;space:string}[]>([]);
  let sentence=$state("");
  let name=$state("Library");
  let profile=$state("plain");
  let created=$state<string[]>([]);
  let confirming=$state("");
  let selected=$state("");
  let quota=$state(4);
  let validLimit=$derived(Number.isFinite(quota)&&quota>=0&&quota<=1048576);
  let current=$derived(lab.current!);
  let laptop=$derived(current.devices[0]);
  let chosen=$derived(space(laptop,selected)??space(laptop,current.home)!);
  let target=$derived(chosen.id);
  let used=$derived(current.tables.ns_used.rows.find(r=>r.key.startsWith(laptop.account!))?.count??0);
  let reserved=$derived(current.tables.acct_reserved.rows.find(r=>r.key===laptop.account)?.count??0);
  let usage=$state<{account:{quota:number;used:number;reserved:number;plan:string};namespaces:{namespace:string;used:number;metering:string}[]}>();
  let writers=$state<{account_id:string;bytes:number;limit:number|null}[]>([]);
  let writerSpace=$state("");
  let note=$state("");
  let failure=$state(0);
  let aborted=$derived(lab.history.findIndex(r=>r.events.some(e=>e.id===failure)));
  let cost=$derived(used+reserved);
  let fraction=$derived(usage?100*cost/Math.max(1,usage.account.quota):0);
  let length=$derived(new TextEncoder().encode(input).length);
  function inspectFile(s:Snapshot,f:{space:string;node:string}){
    const home=space(s.devices[0],f.space);
    const node=home?.nodes.find(n=>n.id===f.node);
    const version=s.tables.version.rows.find(row=>row.fields?.version_id===node?.version);
    const object=s.objects.find(o=>o.key===version?.fields?.manifest_id);
    if(!object||!home)return;
    const raw=new Uint8Array(object.hex.match(/../g)!.map(pair=>parseInt(pair,16)));
    const text=new TextDecoder().decode(raw);
    const index=text.indexOf(sentence);
    const print=(part:string)=>part.replace(/[^\x20-\x7e]/g,"·");
    return {object,home,version,found:index>=0,start:print(index<0?text:text.slice(0,index)),end:index<0?"":print(text.slice(index+sentence.length))};
  }
  async function compare(){
    const out=await lab.run("Store identical files in two spaces",[{op:"compare",text:input},...lab.syncOrder(0)]);
    if(!out)return;
    files=out[0].files as typeof files;
    created.push(...files.map(f=>f.space));
    sentence=input;
    lab.objectKey="";
    lab.reveal("version",files[1].space);
  }
  async function create(home=false){
    const out=await lab.run(home?"Verify the Studio home":"Create "+name,[{op:home?"home":"new-space",text:home?"Studio":name.trim(),profile},...lab.syncOrder(0)]);
    if(!out)return;
    const id=String(out[0].space);
    if(!home)created.push(id);
    select(id);
    note=home?"Verified the Studio root in this application namespace.":"Created a new "+(profile==="plain"?"server-readable":"encrypted")+" space.";
  }
  function select(id:string){
    selected=id;
    lab.device=0;
    lab.chosen=id;
    confirming="";
    note="";
    lab.reveal("space",id);
  }
  async function remove(){
    const id=target;
    const out=await lab.run("Delete "+chosen.name,[{op:"delete-space",space:id},...lab.syncOrder(0)]);
    if(!out)return;
    files=files.filter(f=>f.space!==id);
    select(current.home);
    note="Deleted space "+brief(id)+". Maintenance will purge the remaining records after the grace period.";
    lab.reveal("space",id);
  }
  async function inspectUsage(op:"usage"|"admin-quota"|"admin-rollback"|"reset"|"retry",title:string,device=0){
    if((op==="admin-quota"||op==="admin-rollback")&&!validLimit)return;
    const limit=Math.round(quota*1048576);
    const space=target;
    const reading=op==="usage";
    note="";
    failure=0;
    // The operator changes the database directly. A client then asks for the
    // usage over the network. That can fail after the change is in place.
    const out=await lab.run(title,[
      ...(reading?[]:op==="retry"?[
        {op:"online",device,on:true},{op:"retry-blocked",device},{op:"sync",device}
      ]:[{op:op==="reset"?"admin-quota":op,bytes:op==="reset"?undefined:limit}]),
      {op:"usage",optional:!reading},
      {op:"space-usage",space,optional:!reading}
    ]);
    if(!out)return;
    const [report,detail]=out.slice(-2);
    const problem=report.error??detail.error;
    usage=report.error?undefined:report as typeof usage;
    writers=detail.error?[]:detail.writers as typeof writers;
    writerSpace=space;
    if(op==="admin-rollback"){
      failure=lab.activeRun.events.find(e=>e.kind==="tx"&&!e.ok)?.id??0;
      note="Rolled back the attempted "+bytes(limit)+" limit. "+(usage?"The server still reports "+bytes(usage.account.quota)+".":"The saved limit did not change.");
    }else if(op==="retry"){
      note=current.devices[device].outbox?.some(w=>w.blocked==="quota_exceeded")
        ?"There is still too little space. Raise the limit and try again."
        :"The quota no longer blocks these changes.";
    }else if(problem){
      note=op==="reset"?"Restored the limit from the plan.":"Saved the new limit of "+bytes(limit)+".";
    }
    if(problem)note+=" Could not read the usage ("+problem+"). Check the connection, then choose Read usage.";
    lab.reveal(reading||op==="retry"?"ns_used":"account",laptop.account);
  }
</script>
<div class="stack">
  <div class="row between">
    <div class="segments">
      {#each ["Compare storage","Spaces","Quotas"] as v}<button aria-pressed={view===v} onclick={()=>{view=v;note="";confirming="";failure=0}}>{v}</button>{/each}
    </div>
    <span class="muted">{laptop.spaces.length} {laptop.spaces.length===1?"space":"spaces"} on laptop · {bytes(used)} used</span>
  </div>
  {#if view==="Compare storage"}
    <div class="row bottom">
      <label class="control grow">Write the same receipt.txt to a new vault and library<input bind:value={input} maxlength={140}/></label>
      <button class="btn primary" disabled={!length||length>140} onclick={compare}>Compare bytes <ArrowRight size={14}/></button>
    </div>
    {#if length>140}<span class="hint">Use at most 140 UTF-8 bytes for this sample.</span>{/if}
    <div class="split">
      {#each ["Vault","Library"] as label,i}
        {const data=$derived(files[i]?inspectFile(current,files[i]):undefined)}
        <div class="boxed stack">
          <div class="row between">
            <div class="row">{#if i}<Eye size={16}/>{:else}<LockKeyhole size={16}/>{/if}<h3>{label}</h3></div>
            <span class="chip">{i?"Server-readable":"End-to-end encrypted"}</span>
          </div>
          {#if data}
            <div class="row small">
              <button class="text-btn" onclick={()=>lab.reveal("space",data.home.id,true)}>Space {brief(data.home.id)}</button>
              <ArrowRight size={12}/>
              <button class="text-btn" onclick={()=>{lab.show(0);lab.inspect("version",data.version?.key);lab.go("database")}}>Version</button>
              <ArrowRight size={12}/>
              <button class="text-btn" onclick={()=>{lab.show(0);lab.objectKey=data.object.key;lab.go("objects")}}>Object · {bytes(data.object.bytes)} <ArrowUpRight size={12}/></button>
            </div>
            <pre class="payload">{data.start}{#if data.found}<mark>{sentence}</mark>{/if}{data.end}</pre>
            <span class="hint">{data.found?"The original text is visible in the stored object.":"The original text does not appear in these bytes."}</span>
          {:else}
            <p class="hint">{i?"The server stores readable content. Useful when server applications also need the data.":"The clients encrypt content before sending it. Look at the raw bytes visible to the server."}</p>
          {/if}
        </div>
      {/each}
    </div>
    <p class="hint">Small files fit inside their manifest. The preview uses actual server bytes and marks a matching UTF-8 string. Both spaces still require authenticated access.</p>
    <TableLinks {lab} tables={["space","version","mstate","blob"]}/>
  {:else}
    <div class="row bottom">
      <label class="control grow">Laptop space<select value={target} onchange={e=>select(e.currentTarget.value)}>{#each laptop.spaces as s}<option value={s.id}>{s.name} · {brief(s.id)}</option>{/each}</select></label>
      <span class="chip">{chosen.mode==="E2ee"?"Encrypted":"Server-readable"}</span>
      <button class="btn" onclick={()=>{lab.device=0;lab.chosen=target;lab.modal="files"}}>Browse space</button>
    </div>
    {#if view==="Spaces"}
      <div class="split">
        <div class="boxed stack">
          <div class="row between"><h3>{chosen.name}</h3><code>{brief(target,12)}</code></div>
          <p class="hint">{chosen.role} · Sequence {chosen.seq} · Keyring #{chosen.keyring} · {chosen.nodes.filter(n=>n.parent&&!n.deleted).length} items</p>
          <div class="row">
            <button class="btn compact" onclick={()=>create(true)}>Verify Studio home</button>
            {#if created.includes(target)}
              {#if confirming===target}
                <button class="btn danger compact" onclick={remove}>Confirm delete</button><button class="text-btn" onclick={()=>confirming=""}>Cancel</button>
              {:else}<button class="text-btn danger" onclick={()=>confirming=target}>Delete space</button>{/if}
            {/if}
          </div>
        </div>
        <div class="boxed stack">
          <h3>New space</h3>
          <div class="row bottom">
            <label class="control grow">Space name<input bind:value={name} maxlength={80}/></label>
            <label class="control grow">Confidentiality<select bind:value={profile}><option value="e2ee">Encrypted</option><option value="plain">Server-readable</option></select></label>
            <button class="btn primary" disabled={!name.trim()} onclick={()=>create()}>Create space</button>
          </div>
        </div>
      </div>
      {#if note}<div class="tip">{note}</div>{/if}
      <TableLinks {lab} tables={[["space",target],["space_head",target],["member",target],["keyring",target]]}/>
    {:else}
      <div class="split">
        <div class="boxed stack">
          <div class="row between"><h3>Account usage</h3><button class="text-btn" onclick={()=>inspectUsage("usage","Read account and writer usage")}>Read usage</button></div>
          <div class="row"><strong>{bytes(used)}</strong> charged <span class="muted">+ {bytes(reserved)} reserved</span></div>
          {#if usage}
            <div class="meter"><div style:width={Math.min(100,fraction)+"%"} class={{over:fraction>100}}></div></div>
            <div class="row between"><span>{fraction.toFixed(2)}% of {bytes(usage.account.quota)}</span><span class="muted">{usage.account.plan}</span></div>
            {#each usage.namespaces as ns}<span class="hint">{ns.namespace} · metered by {ns.metering}</span>{/each}
            {#if target===writerSpace}
              {#each writers as w}<div class="row small"><code>{w.account_id===laptop.account?"Laptop owner":brief(w.account_id)}</code> <span class="muted">{bytes(w.bytes)} at last read · {w.limit==null?"No writer limit":bytes(w.limit)+" limit"}</span></div>{/each}
            {/if}
          {:else}<p class="hint">Read the server’s usage report to compare its account limit with the live byte counters.</p>{/if}
        </div>
        <div class="boxed stack">
          <h3>Server quota transaction</h3>
          <label class="control">Limit in MiB<input type="number" min="0" max="1048576" step="0.01" bind:value={quota}/></label>
          <div class="row tight">
            <button class="btn primary" disabled={!validLimit} onclick={()=>inspectUsage("admin-quota","Commit new account quota")}>Commit</button>
            <button class="btn" disabled={!validLimit} onclick={()=>inspectUsage("admin-rollback","Abort quota transaction")}>Try rollback</button>
            <button class="text-btn" onclick={()=>inspectUsage("reset","Restore plan quota")}>Use plan default</button>
          </div>
          <p class="hint">Set a low limit to see what happens when a file is too large. Raise the limit or use the plan default. Then retry the blocked changes.</p>
          {#each current.devices as device,i}
            {#if device.outbox?.some(w=>w.blocked==="quota_exceeded"&&!w.recovery)}
              <button class="btn" disabled={!current.up} onclick={()=>inspectUsage("retry","Retry blocked changes on "+device.label,i)}>Retry blocked changes on {device.label}</button>
            {/if}
          {/each}
        </div>
      </div>
      {#if note}<div class="tip warn row" role="status">{note}
        {#if aborted>=0}<button class="text-btn" onclick={()=>{lab.show(aborted);lab.locate(failure);lab.go("traffic")}}>Inspect rollback #{failure} <ArrowUpRight size={13}/></button>{/if}
      </div>{/if}
      <TableLinks {lab} tables={[["account",laptop.account],["ns_used",laptop.account],["writer_used",target],"reservation","acct_reserved"]}/>
    {/if}
  {/if}
</div>

<style>
  .payload{white-space:pre-wrap;overflow-wrap:anywhere;color:#637280;font:12px/1.65 var(--mono);padding:10px 12px;min-height:76px;border:1px solid #dfe6ef;border-radius:8px;background:white}
  mark{color:#03614e;background:#bff9df;border-radius:2px}
  .meter{background:#e9ebf5;height:9px;border-radius:50px;overflow:hidden}
  .meter div{height:100%;min-width:1px;background:#7860ff}
  .meter .over{background:#ce5b41}
  code,h3{overflow-wrap:anywhere}
</style>
