<script lang="ts">
  import {LockKeyhole, Eye, CircleCheck} from "@lucide/svelte";
  import {layout,summaries} from "./envelope";
  import type {Operation} from "./security";
  import {quantity} from "./model";
  let {op,readable}:{op:Operation;readable:boolean}=$props();
  let spans=$derived(layout(op,readable));
  let fields=$derived(summaries(spans));
  let perRow=$derived(Math.max(64,2**Math.ceil(Math.log2(op.encoded_bytes/12))));
  let selected=$state("ct");
  let current=$derived(fields.find(f=>f.id===selected)??fields[0]);
  let hidden=$derived(spans.reduce((n,x)=>n+(x.type==="hidden"?x.end-x.start:0),0));
  let rows=$derived.by(()=>{
    const bars=[];
    for(let left=0;left<op.encoded_bytes;left+=perRow){
      const right=left+perRow;
      const row=spans.filter(x=>x.end>left&&x.start<right).map(x=>({
        ...x,left:Math.max(left,x.start),right:Math.min(right,x.end)
      }));
      bars.push({left,row});
    }
    return bars;
  });
  const label=(id:string)=>id==="tag"?"ct · tag":id==="prefix"?"ct · prefix":id==="format"?"CBOR":id;
  const range=(left:number,right:number)=>left+1===right?"Byte "+left:"Bytes "+left+"–"+(right-1);
</script>

<div class="envelope" role="group" aria-label="Bytes in this operation">
  <div class="stats">
    <strong>{op.kind} · {quantity(op.encoded_bytes,"byte")}</strong>
    <span>{#if hidden}<LockKeyhole size={13}/>{hidden} hidden{:else}<Eye size={14}/>Server can read{/if}</span>
  </div>
  <div class="map">
    {#each rows as row}
      <div class="line"><code>{row.left}</code>
        <div class="track">
          {#each row.row as segment}
            {const hint=$derived(range(segment.left,segment.right)+" · "+segment.title)}
            <button tabindex="-1" title={hint} aria-label={hint} class={[segment.type,{on:current.id===segment.id}]}
              style:width={100*(segment.right-segment.left)/perRow+"%"} onclick={()=>selected=segment.id}></button>
          {/each}
        </div>
      </div>
    {/each}
  </div>
  <div class="legend">
    {#if !readable}<span><i class="hidden"></i>Hidden</span><span><i class="check"></i>Check</span>{/if}
    <span><i class="public"></i>Readable</span>
    <span><i class="format"></i>Format</span>
    <span>{perRow} bytes per line</span>
  </div>
  <div class="fields" role="group" aria-label="Fields in this operation">
    {#each fields as field}
      <button aria-pressed={field===current} onclick={()=>selected=field.id}>
        <i class={field.type}></i><code>{label(field.id)}</code><span>{field.size}</span>
      </button>
    {/each}
  </div>
  {#if current}
    <div class="readout" aria-live="polite">
      <div><strong>{current.title}</strong><span>{#if current.id!=="format"}{range(current.start,current.end)} · {/if}{quantity(current.size,"byte")}</span></div>
      {#if current.value}<code>{current.value}</code>{/if}
      <p>{current.detail}</p>
    </div>
  {/if}
  {#if !readable}
    <details>
      <summary><CircleCheck size={14}/>What else does the phone check?</summary>
      <p>The phone checks {op.ad_bytes} bytes along with the hidden contents. It uses a fixed label, the space ID and a copy of all the fields except <code>ct</code>. Sync calls these bytes the associated data. The phone can put them together without a second download.</p>
    </details>
  {/if}
</div>

<style>
  .envelope{container-type:inline-size;text-align:left;line-height:1.45;min-width:0;color:#272e49}
  .stats,.stats span,.line,.track,.legend,.legend span,.fields,.fields button,.readout div,summary{display:flex;align-items:center}
  .stats,.readout div{justify-content:space-between;gap:6px;flex-wrap:wrap;font-size:13px;font-weight:500}
  .stats span{color:#5447ba;font-size:12px;gap:5px}
  .map{padding:10px 0 4px;display:grid;gap:3px}
  .line code{width:3.8em;font-size:10px;text-align:right;margin-right:11px;color:var(--secondary)}
  .track{background:#f0f2f8;flex:1;height:13px;border-radius:3px;overflow:hidden}
  .track button{height:100%;position:relative;opacity:.57;transition:opacity .13s}
  .track .on,.track button:hover{opacity:1}
  .hidden{background:#6549e6}
  .public{background:#029e89}
  .check{background:#eb9334}
  .format{background:#a3aec6}
  .legend{gap:5px 13px;flex-wrap:wrap;color:#626b85;font-size:11px;margin:7px 0 14px}
  .legend span{gap:5px}
  .legend span:last-child{margin-left:auto}
  i{border-radius:2px;width:8px;height:8px;flex-shrink:0}
  .fields{gap:5px;flex-wrap:wrap}
  .fields button{border:1px solid var(--border);border-radius:6px;gap:6px;padding:4px 7px;font-weight:560;background:white}
  .fields button:hover{border-color:#9887e5}
  .fields button[aria-pressed=true]{border-color:#876ffd;color:#4f33bb;background:#f1edff}
  .fields code{font-size:11px}
  .fields button span{font-size:11px;color:#6b748f;font-variant-numeric:tabular-nums}
  .readout{border-left:3px solid #8873e8;padding:3px 0 3px 12px;margin-top:14px}
  .readout div span{font-size:11px;color:#636b88;font-weight:480}
  .readout code{font-size:11px;color:#5b48be}
  p{font-size:13px;line-height:1.55;color:#46506b;margin:5px 0 0}
  summary{font-weight:540;gap:5px;cursor:pointer;color:#5442c7;font-size:12px}
  summary:after{content:"+"}
  details[open] summary:after{content:"−"}
  details{margin-top:10px}
  @container(max-width:380px){.line code{font-size:9px;width:3em;margin-right:6px}.readout div{gap:3px}.track{height:10px}.legend{gap:4px 9px}}
</style>
