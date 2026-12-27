<script lang="ts">
  import Visibility from "../Visibility.svelte";
  import CompareSaves from "../CompareSaves.svelte";
  import KeyLayout from "../KeyLayout.svelte";
  import Framing from "../Framing.svelte";
  import Derivation from "../Derivation.svelte";
  import Safety from "../Safety.svelte";
  import CallBars from "../CallBars.svelte";
  import Rich from "../Rich.svelte";
  import Envelope from "../Envelope.svelte";
  import SignatureTree from "../SignatureTree.svelte";
  import {ArrowLeft,ArrowRight,ArrowDown,ArrowUpRight,XCircle} from "@lucide/svelte";
  import {brief} from "../model";
  import {object,type Target,type Illustration} from "./lesson";
  let {picture:p,open}:{picture:Illustration;open:(t:Target)=>void}=$props();
  let ids=$derived(p.kind==="chunks"?[...new Set(p.files.flatMap(f=>f.parts.map(part=>part.id)))]:[]);
</script>

<figure>
  {#if p.kind==="saves"}
    <CompareSaves first={p.first} second={p.second} labels={p.labels} {open}/>
  {:else if p.kind==="visibility"}
    <Visibility snapshot={p.snapshot} space={p.space} version={p.version} initial={p.initial} note={p.note} {open}/>
  {:else if p.kind==="derive"}
    <Derivation counts={p.counts} focus={p.focus}/>
  {:else if p.kind==="frame"}
    <Framing items={p.items} segment={p.segment}/>
  {:else if p.kind==="safety"}
    <Safety first={p.first} second={p.second} labels={p.labels}/>
  {:else if p.kind==="key-layout"}
    <KeyLayout items={p.items}/>
  {:else if p.kind==="calls"}
    <CallBars rows={p.rows} labels={p.labels} choose={op=>open({pane:"calls",op})}/>
  {:else if p.kind==="albums"}
    <div class="shared-photo">
      <div>
        <img src={"data:image/png;base64,"+p.image} alt="A lake between mountains"/>
        <code>{p.id}</code>
      </div>
      <div class="paths">
        {#each p.links as link}
          <button class={{denied:!link.open}} onclick={()=>open(link.target)}>
            <span>{link.name} <ArrowUpRight size={12}/></span>
            <small>{link.caption}</small>
            <b>{link.open?"Sam can open it":"No access here"}</b>
          </button>
        {/each}
      </div>
    </div>
  {:else if p.kind==="timeline"}
    <div class="history-line" role="group" aria-label="Saved log entries">
      {#each p.items as item}
        <button class={{point:item.checkpoint,pruned:!item.available}} onclick={()=>open(item.target)} aria-label={(item.available?"Open change ":"See stored hashes for change ")+item.n}>
          <b>{item.n}</b>
          <small>{item.available?"In log":"Hash"}</small>
          {#if item.checkpoint}<span>Saved</span>{/if}
        </button>
      {/each}
    </div>
    {#if p.items.some(i=>i.checkpoint)}<div class="key">Saved marks the last change in the checkpoint.</div>{/if}
  {:else if p.kind==="documents"}
    <div class="copies">
      {#each p.copies as copy}
        <div class="copy">
          <small>{copy.label}</small>
          <Rich content={copy.doc.content} peer={copy.peer} peerLabel="Laptop"/>
          {#if p.vector}
            <div class="vector">
              {#each Object.entries(copy.doc.content.frontier) as [peer,count]}
                <span title={peer}>…{peer.slice(-5)} <b>{count}</b></span>
              {/each}
            </div>
          {/if}
        </div>
      {/each}
    </div>
  {:else if p.kind==="envelope"}
    <Envelope op={p.op} readable={p.readable}/>
  {:else if p.kind==="hashes"}
    <SignatureTree tree={p.tree} ops={p.ops}/>
  {:else if p.kind==="path"}
    <ol>
      {#each p.items as item,i}
        <li>
          {#if i}<ArrowDown size={13}/>{/if}
          <button disabled={!item.target} onclick={()=>item.target&&open(item.target)}>
            <span>{item.title}</span><code>{item.name}</code>
            <small>{item.detail}</small>
            {#if item.target}<ArrowUpRight size={14}/>{/if}
          </button>
        </li>
      {/each}
    </ol>
  {:else if p.kind==="wire"}
    <div class="wire">
      <div class="ends"><span>{p.peer}</span><span>Server</span></div>
      {#each p.messages as msg}
        <button class={{lost:msg.lost,reverse:!msg.right}} disabled={!msg.target} onclick={()=>msg.target&&open(msg.target)}>
          <span class="line"></span>
          {#if msg.right}<ArrowRight size={15}/>{:else}<ArrowLeft size={15}/>{/if}
          <span class="words">{msg.caption}{#if msg.lost}<XCircle size={14}/>Lost{/if}</span>
        </button>
      {/each}
    </div>
  {:else if p.kind==="fork"}
    <div class={["fork",{joined:!!p.resolved}]}>
      <div class="version">Start<span>#{p.base}</span></div>
      <svg viewBox="0 0 64 100" preserveAspectRatio="none" aria-hidden="true"><path d="M0 50 C34 50 30 19 64 19 M0 50 C34 50 30 81 64 81"/></svg>
      <div class="branches">
        {#each p.branches as item}<div class="version">{item.label}<span>#{item.seq}</span></div>{/each}
      </div>
      {#if p.resolved}
        <svg viewBox="0 0 64 100" preserveAspectRatio="none" aria-hidden="true"><path d="M0 19 C36 19 30 50 64 50 M0 81 C36 81 30 50 64 50"/></svg>
        <div class="version chosen">Choice<span>#{p.resolved}</span></div>
      {/if}
    </div>
  {:else if p.kind==="chunks"}
    {#each p.files as file}
      <div class="chunks">
        <span>{file.name}</span>
        {#each file.parts as part,i}
          {const n=$derived(ids.indexOf(part.id))}
          <button title={"Part "+(i+1)+" · "+brief(part.id)+(part.read?" · Read by the phone":"")}
            aria-label={"Inspect "+file.name+" part "+(i+1)+(part.read?" read by the phone":"")}
            class={{hit:part.read}} style:--hue={(248+n*83)%360} onclick={()=>open(object(part.id))}>{n+1}</button>
        {/each}
      </div>
    {/each}
    <figcaption>Matching numbers mean the files use the same part. Click a part to see its bytes.</figcaption>
  {:else if p.kind==="rows"}
    <div class="table"><table>
      <thead><tr>{#each p.columns as label}<th scope="col">{label}</th>{/each}</tr></thead>
      <tbody>{#each p.rows as items}<tr>{#each items as v}<td>{v}</td>{/each}</tr>{/each}</tbody>
    </table></div>
  {/if}
</figure>

<style>
  .shared-photo{display:grid;grid-template-columns:minmax(70px,42%) minmax(122px,1fr);gap:clamp(14px,2.2vw,40px);align-items:center;text-align:center}
  .shared-photo img{display:block;border-radius:9px;width:100%;margin-bottom:4px}
  .shared-photo code{font-size:11px;color:var(--secondary);overflow-wrap:anywhere}
  .paths{display:grid;gap:11px}
  .paths button{display:grid;gap:3px;text-align:left;border:1px solid #cfd5ec;border-radius:9px;padding:9px 12px;position:relative;background:white}
  .paths button:hover{border-color:#705ade}
  .paths button:before{position:absolute;content:"";height:55%;width:clamp(8px,1vw,17px);right:100%;border:solid #7c65de;border-width:2px 0 0 2px;border-radius:6px 0 0;top:50%}
  .paths button+button:before{transform:scaleY(-1);top:-5%}
  .paths button.denied:before{border-style:dashed;border-color:#c2c7d6}
  .paths span{display:flex;align-items:center;justify-content:space-between;font-size:13px;font-weight:620}
  .paths small{color:#616a81;font-size:12px}
  .paths b{font-size:11px;color:#057551;font-weight:590}
  .paths .denied b{color:#965627}
  @media(max-width:520px){.paths button{padding:7px}.shared-photo code{font-size:9px}}

  .history-line{display:flex;align-items:flex-start;gap:clamp(3px,.65vw,9px);padding:4px 0}
  .history-line button{min-width:0;flex:1;display:flex;flex-direction:column;align-items:center;gap:3px}
  .history-line b{width:100%;height:40px;font-size:14px;border-radius:7px;background:#ebe7ff;color:#6245d6;display:grid;place-items:center;border:1px solid #cbc2fb}
  .history-line small{font-size:10px;white-space:nowrap;color:#586082}
  .history-line button:hover b{box-shadow:0 2px 5px #362d7b29}
  .history-line .pruned b{color:#656f88;background:#f5f6f9;border-style:dashed;border-color:#aab4cc}
  .history-line .point b{border:2px solid #049675;color:#007458}
  .history-line span{font-size:10px;font-weight:650;color:#087451}
  .key{margin-top:6px;font-size:11px;color:#546081}

  .copies{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(160px,100%),1fr));gap:10px;text-align:left}
  .copy{display:flex;flex-direction:column;gap:8px;background:white;border:1px solid var(--border);border-radius:9px;padding:12px;min-width:0}
  .copy small{font-weight:570;font-size:12px;color:var(--secondary)}
  .copy :global(.content){font-size:16px;min-height:0}
  .vector{display:flex;flex-wrap:wrap;gap:6px;font:11px var(--mono);margin-top:auto}
  .vector span{padding:4px 5px;border-radius:4px;background:#f0edff;color:#614caf}
  .vector b{font-weight:650}

  figure{margin:12px 0;padding:12px 13px;background:white;border:1px solid var(--border);border-radius:10px;font-size:12px;font-variant-numeric:tabular-nums}
  ol{margin:0;padding:0;list-style:none}
  li{display:grid;justify-items:center;gap:2px;color:#958dd6}
  li+li{margin-top:2px}
  li button{display:grid;grid-template-columns:1fr auto auto;gap:2px 9px;align-items:center;width:100%;padding:7px 9px;background:#f6f5fe;color:#464064;opacity:1;border:1px solid transparent;border-radius:7px;font-weight:580}
  li button:enabled:hover{background:#f1efff;border-color:#c8b7f4}
  li small{grid-column:1 / -1;grid-row:2;font-size:11.5px;line-height:1.5;font-weight:430;color:#626a86}
  li code{color:#5c45bc;font-weight:500;font-size:11px}
  li :global(button svg){color:#7057c2}
  .wire{padding-bottom:2px}
  .ends{display:flex;align-items:center;justify-content:space-between;font-weight:570;color:#495075}
  .wire button{position:relative;display:flex;align-items:center;justify-content:center;width:calc(100% - 40px);margin:0 20px;min-height:28px;border-inline:1px dashed #d4d4eb;color:#6749de;opacity:1}
  .wire button:enabled:hover{background:#f6f3ff}
  .wire .reverse{color:#067669}
  .wire .lost{color:#be4738}
  .line{border-top:1.5px solid currentColor;position:absolute;inset:calc(50% - .5px) 10px auto}
  .lost .line{border-top-style:dashed}
  .words{z-index:1;display:inline-flex;align-items:center;gap:5px;font-weight:530;background:white;padding:3px 9px;border-radius:10px;max-width:80%}
  .wire button> :global(svg){position:absolute;right:2px}
  .wire button.reverse> :global(svg){left:2px}
  .fork{display:grid;grid-template-columns:auto 1fr auto;align-items:center;max-width:370px;margin:auto}
  .fork.joined{grid-template-columns:auto 1fr auto 1fr auto}
  .fork svg{width:100%;height:94px;stroke:#a29ae4;fill:none;min-width:0}
  .fork path{stroke-width:1.6;vector-effect:non-scaling-stroke}
  .version{padding:3px 13px;display:grid;background:#eceaff;border-radius:9px;color:#5945af;text-align:center;line-height:1.4;font-weight:560}
  .version span{font-size:11px}
  .branches{display:grid;gap:17px}
  .branches .version{background:#e6f2ff;color:#305c9f}
  .chosen{background:#dff5ee;color:#075f56}
  .chunks{display:flex;align-items:center;padding:5px 0;gap:4px}
  .chunks span{font-size:12px;width:56px;color:#585f7e;font-weight:560}
  .chunks button{min-width:0;flex:1;text-align:center;background:hsl(var(--hue) 70% 92%);color:hsl(var(--hue) 65% 31%);border-radius:6px;height:30px;font-weight:580}
  .chunks button:hover,.chunks button.hit{box-shadow:0 0 0 2px currentColor}
  figcaption{font-size:11.5px;line-height:1.55;color:var(--secondary);margin-top:7px}
  .table{overflow:auto}
  table{width:100%;border-collapse:collapse;text-align:left;color:#424a68}
  th,td{padding:7px;overflow-wrap:anywhere;min-width:5em}
  th{font-weight:560;font-size:11.5px;color:#666e85;padding-top:1px}
  td{border-top:1px solid var(--border)}
  tbody tr:last-child td{padding-bottom:1px}
  @container workspace (max-width:450px){
    .version{padding-inline:7px;font-size:11px}
    .table th,.table td{padding-inline:3px;font-size:11px}
    .chunks{gap:3px}
    .chunks span{font-size:10px;width:44px}
    .chunks button{font-size:10px}
  }
</style>
