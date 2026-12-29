<script lang="ts">
  import { ShieldCheck, Tablet, KeyRound, Server, Fingerprint, ChevronRight } from "@lucide/svelte";
  import type {Lab} from "./lab.svelte";
  import {brief} from "./model";
  import TableLinks from "./TableLinks.svelte";
  import Journey from "./Journey.svelte";
  import Service from "./Service.svelte";

  let {lab}:{lab:Lab}=$props();
  const modes=[["Devices",Tablet],["Recovery",KeyRound],["Service accounts",Server]] as const;
  let view=$state("Devices");
  let owner=$derived(lab.current?.devices[0]?.account);
  let roster=$state<{label:string;id:string;keys:number;enrolled:number;current:boolean}[]>();
  let pairing=$state<{code:string;fingerprint:string;key:string}>();
  let enrolled=$state(false);
  let own=$state(false);
  let spaces=$state(0);
  let result=$state("");
  let backup=$state("");
  let pending=$state(false);
  let restored=$state(false);
  let recovery=$state("");
  async function identity(op:string,title:string){
    const out=await lab.run(title,[{op:"id-"+op,own},...(["devices","session"].includes(op)?[]:[{op:"id-devices"}])]);
    if(!out)return;
    const [value]=out;
    if(op==="session"){
      result=value.email+" · "+value.plan+" · Same account after sign-out and fresh session proof.";
      lab.reveal("session");
      return;
    }
    roster=out.at(-1)!.devices as typeof roster;
    result="";
    if(op==="request")pairing=value as typeof pairing;
    if(op==="approve"){
      spaces=Number(value.spaces);
      enrolled=true;
      pairing=undefined;
    }
    if(op==="decline"){
      result="The tablet received the decline. It has no access.";
      pairing=undefined;
    }
    if(op==="revoke"){
      result="Tablet revoked. "+value.incomplete+" incomplete spaces · "+value.unrotated+" unrotated keys.";
      if (value.unrecoverable) result+=" Your recovery key could not open some app data. Keep a device that can open it.";
      enrolled=false;
    }
    if(op==="request"||op==="decline")lab.reveal("enrollment");
    else lab.reveal("chain",owner);
  }
  async function tabletRead(){
    const resultOnTablet=await lab.one("Read the meeting note on the tablet",{op:"id-tablet-read"});
    if(resultOnTablet){
      result="The tablet read “"+String(resultOnTablet.text)+"”";
      lab.keys(lab.current!.home);
    }
  }
  async function recover(op:string,title:string){
    const value=await lab.one(title,{op:"id-"+op});
    if(!value)return;
    if(op==="backup"){
      backup=String(value.account);
      recovery="The original device sent “"+value.saved+"” to the server. It kept “"+value.local+"” on the device. This demo keeps the recovery key in memory.";
    }
    if(op==="recover"){
      restored=true;
      pending=false;
      recovery="The new device opened “"+value.text+"” with the same account. Sync removed the old device and gave the new one a fresh recovery key.";
    }
    if(op==="replace")recovery="The device now has a new recovery key.";
    if("reset" in value){
      pending=!!value.reset;
      recovery=pending?"Reset pending. Cancel it to keep this account.":"Reset cancelled. Your recovery key still works.";
    }
    lab.reveal(op==="recover"?"chain":"account",backup);
  }
</script>
<div class="stack">
  <div class="row between">
    <div class="segments">
      {#each modes as [label,Icon]}
        <button aria-pressed={view===label} onclick={()=>view=String(label)}><Icon size={14}/>{label}</button>
      {/each}
    </div>
    {#if view==="Devices"}<button class="btn compact" onclick={()=>identity("session","Renew laptop session")}>Sign out & reconnect</button>{/if}
  </div>
  {#if view==="Devices"}
    <div class="split">
      <div class="boxed stack">
        <div class="row between"><h3>Trusted devices</h3><button class="text-btn" onclick={()=>identity("devices","Read device chain")}>List from SDK</button></div>
        {#if roster}
          {#each roster as item}
            <div class="row"><ShieldCheck size={16}/><strong>{item.label}</strong><span class="muted grow">Added at #{item.enrolled} · {item.keys} key{item.keys===1?"":"s"}</span><code title={item.id}>{brief(item.id)}</code></div>
          {/each}
        {:else}
          {#each lab.current!.devices.slice(0,2) as d}
            <div class="row"><ShieldCheck size={16}/><strong class="grow">{d.label}</strong><code title={d.id}>{brief(d.id!)}</code></div>
          {/each}
        {/if}
        {#if result}<div class="tip">{result}</div>{/if}
      </div>
      <div class="boxed stack">
        <Journey stages={["Request","Confirm","Trusted"]} step={enrolled?3:pairing?1:0}/>
        {#if pairing}
          <div class="proof">
            <span><Tablet size={15}/>Pairing code <code>{pairing.code}</code></span>
            <span><Fingerprint size={15}/>Fingerprint <code>{pairing.fingerprint}</code></span>
          </div>
          <p class="hint">Laptop and tablet report matching details. The tablet requested {pairing.key==="own"?"its own key":"the primary key"}.</p>
          <div class="row"><button class="btn primary" onclick={()=>identity("approve","Approve tablet")}>Approve tablet</button><button class="btn danger" onclick={()=>identity("decline","Decline tablet")}>Decline</button></div>
        {:else if enrolled}
          <div class="tip ok">The tablet joined {spaces} space{spaces===1?"":"s"}. {own?"It uses a separate key.":"It shares the primary account key."}</div>
          <div class="row">
            {#if !own}<button class="btn" onclick={tabletRead}>Read welcome.txt on tablet</button>{/if}
            <button class="btn danger" onclick={()=>identity("revoke","Revoke tablet and update keys")}>Revoke tablet</button>
          </div>
        {:else}
          <p class="hint">Pair a new tablet. A separate key starts without access to existing encrypted spaces.</p>
          <div class="row"><label class="row grow"><input type="checkbox" bind:checked={own}/> Create separate key</label>
          <button class="btn primary" onclick={()=>identity("request","Request tablet enrollment")}>Pair tablet <ChevronRight size={14}/></button></div>
        {/if}
      </div>
    </div>
    <TableLinks {lab} tables={[["chain",owner],"enrollment","session","keyring"]}/>
  {:else if view==="Recovery"}
    <div class="split">
      <div class="boxed stack">
        <Journey stages={["Backup","Recover","Rotate key"]} step={restored?3:backup?1:0}/>
        <p class="hint">The playground creates a separate account. Its device keys and master key stay in the worker. Try recovering on a replacement device or rotating the key in place.</p>
        <div class="row">
          {#if !backup}
            <button class="btn primary" onclick={()=>recover("backup","Create recovery account")}>Create recovery account</button>
          {:else}
            <button class="btn primary" disabled={pending} onclick={()=>recover("recover","Restore account on a new device")}>Recover on new device</button>
            <button class="btn" disabled={pending} onclick={()=>recover("replace","Replace master key")}>Replace key</button>
          {/if}
        </div>
      </div>
      <div class="boxed stack">
        <div class="row between"><h3>Account reset</h3>{#if backup}<code title={backup}>{brief(backup,12)}</code>{/if}</div>
        <p class="hint">A reset starts a waiting period for an account that has lost its keys. The original device can still cancel it.</p>
        <div class="row">
          {#if pending}
            <button class="btn" onclick={()=>recover("cancel-reset","Cancel account reset")}>Cancel reset</button>
          {:else}
            <button class="btn danger" disabled={!backup} onclick={()=>recover("start-reset","Request account reset")}>Request reset</button>
          {/if}
        </div>
      </div>
    </div>
    {#if recovery}<div class={["tip",{warn:pending,ok:!pending}]}>{recovery}</div>{/if}
    <TableLinks {lab} tables={[["account",backup],["chain",backup],"identity_reset","session"]}/>
  {/if}
  <div hidden={view!=="Service accounts"}><Service {lab}/></div>
</div>

<style>
 .proof{display:flex;align-items:stretch;gap:8px;flex-wrap:wrap}
 .proof span{display:flex;gap:5px;flex-wrap:wrap;align-items:center;flex:1;min-width:125px;font-size:12px;color:var(--secondary)}
 .proof code{flex-basis:100%;font-size:21px;font-weight:630;letter-spacing:.07em;color:#3f3989}
 @container workspace (max-width:500px){.segments :global(svg){display:none}}
</style>
