<script lang="ts">
  import {ArrowRight, ArrowUpRight, CircleCheck, Database,  Fingerprint, KeyRound, LockKeyhole, ShieldCheck, UserRound} from "@lucide/svelte";
  import {useKeyMap} from "./guide/dictionary";
  import Visibility from "./Visibility.svelte";
  import Envelope from "./Envelope.svelte";
  import KeyLayout from "./KeyLayout.svelte";
  import {publicKeys,deviceCopy,spaceCopies,signature} from "./key-layout";
  import Epochs from "./Epochs.svelte";
  import Calls from "./Calls.svelte";
  import Source from "./Source.svelte";
  import SignatureTree from "./SignatureTree.svelte";
  import type {HashNode} from "./security";
  import {brief, quantity, type Row} from "./model";
  import {signedBatches,access,accountChain,isReadable,keysInUse} from "./security";
  import type {Lab} from "./lab.svelte";
  let {lab}:{lab:Lab}=$props();

  const openMap=useKeyMap();
  const tabs=[["access","Who can read"],["visibility","Compare views"],["signature","Who signed"],["envelope","Inside a change"],["secrets","What each key does"],["calls","Encryption calls"]] as const;
  let snapshot=$derived(lab.shown!);
  let tables=$derived(snapshot.tables);
  let spaces=$derived(tables.space.rows);
  let chosen=$derived(spaces.find(r=>r.key===lab.keySpace)??spaces.find(r=>r.key===snapshot.home)??spaces[0]);
  let sid=$derived(chosen?.key??"");
  let readable=$derived(isReadable(chosen));
  let batches=$derived(signedBatches(snapshot,sid));
  let current=$derived(batches.find(b=>b.seq===lab.keySeq)??batches.at(-1));
  let fields=$derived(current?.fields);
  let rules=$derived(access(snapshot,sid));
  let members=$derived(tables.member.rows.filter(m=>m.key.startsWith(sid)));
  let author=$derived(fields?.account_id??String(chosen?.fields?.owner??""));
  let history=$derived(accountChain(snapshot,author));
  let epochs=$derived(rules.filter(k=>k.fields.kind==="Epoch"));
  let joined=$derived(history.filter(row=>["create","enroll-device"].includes(String(row.fields?.kind))));
  let signer=$derived(joined.find(row=>row.fields?.device_id===fields?.device_id));
  let pickedDevice=$state("");
  let enrollment=$derived(joined.find(row=>row.key===pickedDevice)??joined.at(-1));
  let grant=$derived(enrollment&&deviceCopy(enrollment));
  let lastEpoch=$derived(epochs.at(-1));
  let spaceCopy=$derived(lastEpoch?.fields.wraps?.[0]);
  let proof=$derived.by(()=>{
    // History is newest first. A result from a later action (or a later
    // command in this action) cannot be part of this frame yet.
    for (const run of lab.history.slice(lab.index)) {
      const through=run===lab.activeRun&&!lab.end ? lab.frame?.end??0 : Infinity;
      const match=run.values.find(v=>Number(v.through)<=through&&v.space===sid&&v.seq===current?.seq&&v.head===fields?.head);
      if(match)return match;
    }
  });
  let tree=$derived(proof?.tree as HashNode|undefined);
  let fieldIndex=$state(0);
  let rowSelected=$state(0);
  let sequence=$derived(batches.filter(b=>b.seq<=(current?.seq??0)).slice(-4));
  const id=(v:unknown,n=10)=>brief(String(v??""),n);
  function display(key:string){
    return snapshot.devices.flatMap(d=>d.spaces).find(s=>s.id===key)?.name??"Space "+id(key);
  }
  function actor(device?:unknown){
    return snapshot.devices.find(d=>d.id&&d.id===device)?.label??id(device);
  }
  function name(account?:unknown){
    const index=snapshot.devices.findIndex(d=>d.account&&d.account===account);
    return index===2?"Sam":index>=0?"Your account":id(account);
  }
  function inspect(table:string,row?:Row){
    lab.inspect(table,row?.key);
  }
  async function confirmSignature(){
    if(!current||lab.busy)return;
    const seq=current.seq;
    const space=sid;
    const value=await lab.one("Check the signed change",{op:"admin-verify",space,seq},false);
    if(value)lab.keys(space,"signature",seq);
  }
</script>

<div class="stack inspector-keys">
  <div class="row between">
    <div class="segments" role="group" aria-label="Keys and signatures">
      {#each tabs as [tab,title]}<button aria-pressed={lab.keyView===tab} onclick={()=>{if(tab==="calls")lab.calls();else lab.keyView=tab}}>{title}</button>{/each}
    </div>
    {#if chosen&&lab.keyView!=="calls"}
      <label class="row small">Space
        <select aria-label="Space for keys" value={sid} onchange={e=>lab.keys(e.currentTarget.value,lab.keyView)}>
          {#each spaces as s}
            <option value={s.key}>{display(s.key)} · {id(s.key,6)}</option>
          {/each}
        </select>
      </label>
      <button class={["badge",{gray:readable}]} onclick={()=>inspect("space",chosen)}>
        {#if readable}Server can read{:else}<LockKeyhole size={12}/>End-to-end encrypted{/if}<ArrowUpRight size={12}/>
      </button>
    {/if}
  </div>

  {#if lab.keyView==="calls"}
    <Calls {lab}/>
  {:else if lab.keyView==="visibility"}
    <p class="captioned">Pick a version and switch between devices and the server. The guide gets names from the devices. Select a value to find its source.</p>
    {#key sid}
      <Visibility snapshot={snapshot} space={sid} open={target=>{
        if(target.pane==="database")lab.inspect(target.table,target.key);
        if(target.pane==="clients")lab.pane="clients";
        if(target.pane==="objects"){lab.objectKey=target.key??"";lab.pane="objects"}
      }}/>
    {/key}
  {:else if lab.keyView==="secrets"}
    <div class="row"><button class="btn" onclick={openMap}><KeyRound size={15}/>Key map<ArrowUpRight size={14}/></button></div>
    <p class="captioned">In an encrypted space, a device uses a different key for each job. Select a key to see its role. The short names come from the protocol.</p>
    <div class="directory">
      <div class="key-list">
        {#each keysInUse as key,i}
          <button aria-pressed={i===rowSelected} onclick={()=>rowSelected=i}><span>{key[0]}</span><code>{key[1]}</code></button>
        {/each}
      </div>
      <div class="stack">
        <article class="key-info">
          <KeyRound size={20}/>
          <h2>{keysInUse[rowSelected][0]}</h2>
          <p>{keysInUse[rowSelected][2]}</p>
        </article>
        <h3>How a phone opens an encrypted file</h3>
        <ol class="ladder">
          <li>The phone uses its private device key to open its copy of an account key.</li>
          <li>The account key opens a copy of the space key. The space key lets the phone make a key for this file.</li>
          <li>The phone uses that key to open the key for one version of the file.</li>
          <li>The version key opens a list of parts. The list holds the keys for the parts. For a small file, the list can contain the whole file.</li>
        </ol>
        <p class="hint">The example follows a device that joined an existing account. A shared link or a folder inside another space can give a client a different way in.</p>
      </div>
    </div>
  {:else if !chosen}
    <p class="hint">No space exists at this point. Move the slider forward to see the first space.</p>
  {:else if lab.keyView==="access"}
    <p class="captioned">A space is a group of items with the same access rules. {#if readable}The server can read this space. The devices still sign their changes.{:else}Members can read a space when their devices have the right keys. The server keeps encrypted copies of those keys.{/if}</p>
    <div class="connections">
      {#each [[history.length,"Account history","chain",history.at(-1)], [rules.length,"Access history","keyring",rules.at(-1)], [batches.length,"Saved changes","log",current?.row]] as block,i}
        {#if i}<ArrowRight size={16}/>{/if}
        <button onclick={()=>inspect(String(block[2]),block[3] as Row)}>
          {#if i===0}<UserRound size={18}/>{:else if i===1}<KeyRound size={18}/>{:else}<Database size={18}/>{/if}
          <span>{block[1]}</span><strong>{block[0]}</strong><ArrowUpRight size={13}/>
        </button>
      {/each}
    </div>
    <div class="three">
      <div class="stack">
        <h3>Which devices joined?</h3>
        <p class="hint">These records belong to {name(author)==="Your account"?"your account":name(author)}. Each record links to the one before it.</p>
        <div class="list">
          {#each history as row}
            <button onclick={()=>inspect("chain",row)}>
              <span><code>#{row.fields?.n}</code> {row.fields?.kind}</span>
              <span class="muted">{actor(row.fields?.device_id??row.fields?.signer)} <ArrowUpRight size={12}/></span>
            </button>
          {:else}<p class="hint">No device records here yet.</p>{/each}
        </div>
      </div>
      <div class="stack">
        <h3>When did access change?</h3>
        <p class="hint">The space keeps a signed history called a keyring. A new key starts a period called an epoch.</p>
        <div class="list">
          {#each rules as row}
            <button onclick={()=>inspect("keyring",row)}>
              <span><code>#{row.fields.n}</code> {row.fields.kind} {row.fields.epoch??""}</span>
              <span class="muted">{actor(row.fields.device_id)}<ArrowUpRight size={12}/></span>
            </button>
          {:else}<p class="hint">No access records here yet.</p>{/each}
        </div>
      </div>
      <div class="stack">
        <h3>Who belongs to the space?</h3>
        <p class="hint">Select a member to see the access the server allows. A member can also get access through a parent folder.</p>
        <div class="list">
          {#each members as m}
            <button onclick={()=>inspect("member",m)}>
              <span>{name(m.key.slice(sid.length))} · {m.fields?.role}</span>
              <span class="muted">{m.fields?.inherited?"Via parent":m.fields?.kind}<ArrowUpRight size={12}/></span>
            </button>
          {:else}<p class="hint">No members here yet.</p>{/each}
        </div>
      </div>
    </div>
    {#if enrollment}
      <details class="fold">
        <summary>Compare the public keys and protected copies</summary>
        <div class="directory">
          <div class="stack">
            <label class="row small">Device on the account
              <select aria-label="Device on the account" value={enrollment.key} onchange={e=>pickedDevice=e.currentTarget.value}>
                {#each joined as row}
                  <option value={row.key}>#{row.fields?.n} · {actor(row.fields?.device_id)}</option>
                {/each}
              </select>
            </label>
            <p class="hint">These are the public keys from the day the device joined the account. That record stays in the history even if the device leaves.</p>
            <KeyLayout items={publicKeys(enrollment)}/>
            <button class="text-btn" onclick={()=>inspect("chain",enrollment)}>See the account record <ArrowUpRight size={12}/></button>
          </div>
          {#if lastEpoch&&spaceCopy&&!readable}
            <div class="stack">
              <h3>How much space does a copy take?</h3>
              <p class="hint">The space and file label keys come from epoch {lastEpoch.fields.epoch}. {#if grant?.size}The account copy comes from the day this device joined. {/if}These sizes let you compare formats. See the access history for who can open a copy today.</p>
              <KeyLayout items={[...grant?.size?[grant]:[],...spaceCopies(lastEpoch,spaceCopy)]}/>
              <Source topic="wrapping" title="How Sync protects copies of keys"/>
            </div>
          {:else}
            <div class="tip">{readable?"This space lets the server read its contents.":"This epoch has no encrypted copy for an account in the list."} Devices still sign their changes.</div>
          {/if}
        </div>
      </details>
    {/if}
    {#if epochs.length&&!readable}
      {#key sid}<Epochs {rules} {epochs} {name} open={row=>inspect("keyring",row)}/>{/key}
    {/if}
  {:else if current&&fields}
    <div class="row">
      <label class="row small">Saved change
        <select aria-label="Saved change" value={current.seq} onchange={e=>lab.keySeq=+e.currentTarget.value}>
          {#each batches as b}
            <option value={b.seq}>#{b.seq} · {actor(b.fields.device_id)} · {quantity(b.fields.op_count,"operation")}</option>
          {/each}
        </select>
      </label>
      <button class="text-btn" onclick={()=>inspect("log",current?.row)}>Open the row <ArrowUpRight size={12}/></button>
      <div class="spacer"></div>
      {#if !lab.guided&&lab.keyView==="signature"}
        <button class="btn compact primary" disabled={!!lab.busy||!lab.end||!!lab.index} onclick={confirmSignature}><ShieldCheck size={15}/>Check the signature</button>
      {/if}
    </div>
    {#if lab.keyView==="envelope"}
      <p class="captioned">A saved change can have several parts. Each part is an operation. Choose one to see how the device sent it. Select a field to find its bytes. The first byte is number 0.</p>
      <div class="selection" role="group" aria-label="Operations in the batch">
        {#each fields.ops as op,i}
          <button class="btn compact" aria-pressed={op===(fields.ops[fieldIndex]??fields.ops[0])} onclick={()=>fieldIndex=i}>{i+1} · {op.kind}</button>
        {/each}
      </div>
      {#if fields.op_count>fields.ops.length}<p class="hint">This view shows the first {fields.ops.length} operations of {fields.op_count}.</p>{/if}
      {#if fields.ops.length}
        <div class="envelope-view"><Envelope op={fields.ops[fieldIndex]??fields.ops[0]} {readable}/></div>
        <Source topic="envelope" title="How Sync writes and opens an operation"/>
      {/if}
    {:else}
    <p class="captioned">A change can include several actions, such as creating a file and saving its text. Sync calls each action an operation. The device signs the group of operations as one batch.</p>
    <div class="receipt">
      <section class="stack">
        <h3>1. What did the device send?</h3>
        <p class="hint">A hash is a short value that depends on the data. Each operation has one. Sync combines them into a single hash called the Merkle root.</p>
        <div class="leaves">
          {#each fields.ops as op}
            <span><span>{op.kind} <code>{id(op.leaf,9)}</code></span><small>{op.payload_bytes} bytes · Epoch {op.epoch}</small></span>
          {/each}
        </div>
        {#if fields.op_count>fields.ops.length}<p class="muted">Showing {fields.ops.length} of {fields.op_count} operations.</p>{/if}
        <span class="value"><Fingerprint size={14}/>Root <code title={fields.root}>{id(fields.root,16)}</code></span>
      </section>
      <section class="stack">
        <h3>2. Who signed the batch?</h3>
        <p class="hint">The signature covers the root, the device’s own change number and the last change it saw. A device can use the public signing key to check the signature.</p>
        <dl>
          <dt>Account</dt><dd>{name(fields.account_id)}</dd>
          <dt>Device</dt><dd>{actor(fields.device_id)}</dd>
          <dt>Change on device</dt><dd>#{fields.device_seq}</dd>
          <dt>Last change seen</dt><dd>#{fields.seen_seq}</dd>
          <dt>Access records seen</dt><dd>{fields.keyring_len}</dd>
          <dt>Signature size</dt><dd>{fields.signature_bytes} bytes</dd>
        </dl>
        <button class="text-btn" onclick={()=>inspect("chain",history.find(r=>r.fields?.device_id===fields?.device_id))}>Find the signing device <ArrowUpRight size={13}/></button>
      </section>
      <section class="stack">
        <h3>3. Where does it fit?</h3>
        <p class="hint">The server numbers each batch. It combines the previous hash with the ID of this batch to get the next hash. This links the changes in order.</p>
        <div class="chain">
          {#each sequence as item}
            <button aria-pressed={current.seq===item.seq} onclick={()=>lab.keySeq=item.seq}>#{item.seq}<code title={item.fields.head}>{id(item.fields.head,13)}</code></button>
          {/each}
        </div>
        <p class="hint">The sender saw change {fields.seen_seq}. The server put this change at {current.seq}.</p>
      </section>
    </div>
    <details class="fold">
      <summary>Inside the signature on change {current.seq}</summary>
      <div class="stack">
        <KeyLayout items={[signature(fields.signature_bytes,fields.suite),...signer?[publicKeys(signer)[1]]:[]]}/>
        <Source topic="signatures" title="How Sync makes and checks a signature"/>
      </div>
    </details>
    {#if tree&&fields.ops.length>1}
      <details class="fold">
        <summary>Follow the hashes to the signed root</summary>
        {#key tree}<SignatureTree {tree} ops={fields.ops}/>{/key}
      </details>
    {/if}
    {#if proof}
      <div class="tip ok row" role="status"><CircleCheck size={16}/>The device signature matches. Sync read {quantity(Number(proof.chain),"account record")} to find the signing key. {proof.linked===true?"The link to the previous change matches.":proof.linked===false?"The link to the previous change differs.":"The previous record is no longer available."}</div>
    {:else if !lab.guided&&(lab.index||!lab.end)}
      <p class="hint">Go back to the live server to check a saved signature.</p>
    {/if}
    {/if}
    <p class="hint">This check covers the stored batch and its link to the previous record. Sync also checks membership and access when the devices sync. An old signature can still match after the writer loses access.</p>
  {:else}
    <p class="hint">The selected space has no saved changes at this point.</p>
  {/if}
</div>
<style>
  .selection{display:flex;gap:6px;flex-wrap:wrap}
  .selection [aria-pressed=true]{background:var(--tint);border-color:#c2b4ff;color:#5636ca}
  .envelope-view{max-width:740px;border:1px solid var(--border);border-radius:11px;padding:16px}

 .inspector-keys{padding:18px;gap:15px;font-size:13px;color:#454e69}
 .segments{margin-right:auto}
 select{height:33px;max-width:min(51cqw,300px);font-size:12px}
 .directory{display:grid;grid-template-columns:minmax(280px,1fr) 1.42fr;gap:18px}
 .key-list,.list,.chain,.leaves{display:flex;flex-direction:column;max-height:210px;overflow:auto;scrollbar-width:thin}
 .key-list{max-height:410px}
 .key-list button,.list button,.chain button,.leaves>span{display:flex;align-items:center;justify-content:space-between;gap:4px 10px;flex-wrap:wrap;line-height:1.5;overflow-wrap:anywhere;border-block-end:1px solid var(--border);padding:9px 8px;font-size:12px;color:#48516f}
 .leaves>span{background:#fafafa;border-radius:6px;border:1px solid var(--border)}
 .leaves{gap:5px}
 .list span,.value{display:inline-flex;align-items:center;gap:5px;flex-wrap:wrap;overflow-wrap:anywhere}
 .key-list button:hover,.list button:hover,.chain button:hover,.connections button:hover{background:#f5f3ff;color:var(--primary)}
 .key-list button[aria-pressed=true],.chain button[aria-pressed=true]{color:var(--primary);background:#eeebff;font-weight:590;border-radius:7px}
 .key-info{display:grid;gap:10px;background:#efedff;padding:19px 22px;color:#514293;border-radius:10px;line-height:1.65;min-height:130px}
 .ladder{padding-left:21px;line-height:1.65}
 .ladder li+li{margin-top:7px}
 .ladder li::marker{color:var(--primary);font-weight:640}
 .connections,.connections button{display:flex;align-items:center;gap:9px}
 .connections button{background:#fbfcff;border-radius:10px;border:1px solid var(--border);padding:12px;font-size:12.5px;flex:1;color:#524991;flex-wrap:wrap}
 .connections strong{font-size:17px;line-height:1.15;margin-left:auto}
 .three,.receipt{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:12px}
 .three>div,.receipt>section{border:1px solid var(--border);padding:15px;border-radius:10px;gap:10px}
 .value{color:#554a9a;background:#efedff;border-radius:7px;padding:8px 10px;font-size:12px}
 .value code{overflow-wrap:anywhere}
 dl{margin:0;display:grid;gap:6px 8px;grid-template-columns:1fr auto;align-items:center;font-size:12px}
 dd{margin:0;color:var(--ink);font-weight:550;text-align:right}
 h3{color:var(--ink)}
 .text-btn{align-self:flex-start}
 @container workspace (max-width:830px){
   .three,.receipt,.directory{grid-template-columns:1fr}
   .key-list{max-height:195px}
   .connections{gap:4px}
   .connections button{font-size:11px;line-height:1.45;gap:4px;padding:8px;flex-direction:column;text-align:center}
   .connections strong{margin:0}
   .connections button :global(svg:last-child){display:none}
   .inspector-keys{padding:12px}
 }
</style>
