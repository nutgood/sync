<script lang="ts">
  import type {ChunkFrame} from "./model";
  let {items,segment=0}:{items:{name:string;frame:ChunkFrame}[];segment?:number}=$props();
  const digits=(n:number)=>n.toLocaleString("en-US");
  const count=(n:number)=>digits(n)+(n===1?" byte":" bytes");
  let choice=$state(0);
  let selected=$state<number>();
  let file=$derived(items[choice]??items[0]);
  let f=$derived(file.frame);
  let size=$derived(f.file+f.length+f.padding);
  let segments=$derived(Array.from({length:f.segments},(_,i)=>{
    const start=i*f.limit;
    const end=Math.min(size,start+f.limit);
    const length=i===0?f.length:0;
    const padding=Math.max(0,end-Math.max(start,f.file+f.length));
    const data=end-start-length-padding;
    const stored=end-start+f.tag;
    return {i,length,padding,data,stored};
  }));
  let part=$derived(segments[selected??segment]??segments[0]);
  let contents=$derived(new Intl.ListFormat("en").format([
    count(part.data)+" from the file",
    ...(part.length?[count(part.length)+" for the length"]:[]),
    ...(part.padding?[count(part.padding)+" of padding"]:[])
  ]));
</script>

<div class="framing">
  {#if items.length>1}
    <div class="files" role="group" aria-label="File sizes">
      {#each items as item,i}
        <button aria-pressed={file===item} onclick={()=>{choice=i;selected=0}}>
          <b>{item.name}</b><span>{count(item.frame.file)}</span>
        </button>
      {/each}
    </div>
  {:else}
    <div class="name">{file.name}</div>
  {/if}
  <div class="totals">
    <div>
      <span>File<b>{digits(f.file)}</b></span>
      <span>Length field<b>+ {f.length}</b></span>
      <span>Padding<b>+ {digits(f.padding)}</b></span>
      <span>Before encryption<b>{count(size)}</b></span>
    </div>
    <div>
      <span>Hidden data<b>{digits(size)}</b></span>
      <span>Checks<b>+ {f.segments} × {f.tag}</b></span>
      <span>Header<b>+ {f.header}</b></span>
      <span>On the server<b>{count(f.total)}</b></span>
    </div>
  </div>
  <div class="segments-list" role="group" aria-label="Segments in the file part">
    {#each segments as s}
      <button aria-pressed={part===s} onclick={()=>selected=s.i}>
        <span>Segment {s.i+1}</span>
        <span class="bar" aria-hidden="true">
          <i class="filled" style:width={100*(s.stored-f.tag)/f.limit+"%"}>
            <i style:flex={s.data+s.length}></i>
            <i class="extra" style:flex={s.padding}></i>
          </i>
        </span>
        <b>{count(s.stored)}</b>
      </button>
    {/each}
  </div>
  <div class="note">Segment {part.i+1} holds {contents}. Its check adds {count(f.tag)}.</div>
</div>

<style>
  .framing{display:grid;grid-template-columns:minmax(0,1fr);gap:10px;font-size:12px;color:#434966;text-align:left;font-variant-numeric:tabular-nums;container-type:inline-size}
  .files,.totals{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(115px,100%),1fr));gap:6px}
  .framing button{display:grid;min-width:0;gap:3px;padding:7px 9px;border-radius:7px;border:1px solid var(--border);background:white;text-align:left}
  .framing button[aria-pressed=true]{background:#f5f2ff;border-color:#967cfa;color:#5335b3}
  .framing button:hover{border-color:#967cfa}
  b,.name{font-weight:600;overflow-wrap:anywhere}
  .totals{gap:16px;grid-template-columns:1fr 1fr}
  .totals>div{display:grid;gap:5px}
  .totals span{display:flex;flex-wrap:wrap;justify-content:space-between;gap:3px 5px}
  .totals b{white-space:nowrap}
  .totals span:last-child{border-top:1px solid var(--border);padding-top:6px;color:#171c3b;font-size:12px}
  .segments-list{display:grid;gap:4px}
  .segments-list button{grid-template-columns:max-content 1fr 83px;gap:7px;align-items:center}
  .segments-list b{text-align:right}
  .bar{background:#eeeef6;height:10px;border-radius:3px;overflow:hidden}
  .filled{display:flex;height:100%;background:#7964dc}
  .extra{background:#e9ab43}
  .note{line-height:1.52}
  @container(max-width:448px){.totals{grid-template-columns:1fr;gap:12px}}
  @container(max-width:275px){
    .segments-list button{grid-template-columns:1fr auto;gap:5px}
    .bar{grid-row:2;grid-column:1/-1}
    .files{grid-template-columns:1fr}
    .files button{grid-template-columns:minmax(0,1fr) auto}
  }
</style>
