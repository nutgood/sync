<script lang="ts">
  import {BookOpen} from "@lucide/svelte";
  import {useDictionary} from "./guide/dictionary";
  import {split, type Encoding} from "./key-layout";
  let {items}:{items:Encoding[]}=$props();
  const define=useDictionary();
  let chosen=$state(0);
  let item=$derived(items[chosen]??items[0]);
  let rows=$derived(items.map(x=>({item:x,parts:split(x)})));
  let sections=$derived(split(item));
  let index=$state(1);
  let current=$derived(sections[index]??sections[0]);
  let largest=$derived(Math.max(...items.map(x=>x.size)));
  const digits=(n:number)=>n.toLocaleString("en-US");
  const count=(n:number)=>digits(n)+(n===1?" byte":" bytes");
  function choose(i:number){
    chosen=i;
    index=1;
  }
</script>

<div class="key-layout">
  <div class="formats" role="group" aria-label="Compare sizes in bytes">
    {#each rows as row,i}
      <button aria-pressed={item===row.item} onclick={()=>choose(i)}>
        <span>{row.item.name}</span>
        <span class="scale" aria-hidden="true">
          <span class="fill" style:width={100*row.item.size/largest+"%"}>
            {#each row.parts as p}<span class={p.color} style:flex={p.size}></span>{/each}
          </span>
        </span>
        <b>{count(row.item.size)}</b>
      </button>
    {/each}
  </div>
  {#if current}
    <div class="caption">Select a part of the {item.name.toLowerCase()}.</div>
    <div class="parts" role="group" aria-label={"Parts of the "+item.name.toLowerCase()}>
      {#each sections as part,i}
        <button aria-pressed={part===current} onclick={()=>index=i}>
          <i class={part.color}></i>{part.name}<span>{count(part.size)}</span>
        </button>
      {/each}
    </div>
    <div class="describe">
      <div class="field"><b>{current.name}</b>
        <code>{current.size===1?"Byte "+current.start:"Bytes "+digits(current.start)+"–"+digits(current.end-1)}</code>
      </div>
      <div>{current.explanation}</div>
      <button class="text-btn" onclick={()=>define(current.term)}><BookOpen size={13}/>{current.term}</button>
    </div>
  {:else}
    <div class="caption">The guide has no diagram for this format. You can still see the size of the record.</div>
  {/if}
</div>

<style>
  .key-layout{display:grid;grid-template-columns:minmax(0,1fr);gap:10px;font-size:12px;text-align:left;letter-spacing:0;color:var(--text);font-variant-numeric:tabular-nums;container-type:inline-size}
  .formats{display:grid;gap:4px}
  .formats button,.parts button{min-width:0;background:white;border:1px solid var(--border);border-radius:7px;padding:8px;color:#343752;font-weight:560}
  .formats button{display:grid;grid-template-columns:112px minmax(0,1fr) 76px;gap:8px;align-items:center;text-align:left}
  .formats b{text-align:right;font-size:12px;font-weight:650}
  .formats button[aria-pressed=true],.parts button[aria-pressed=true]{border-color:#9075eb;background:#f7f5ff;color:#5132b9}
  .formats button:hover,.parts button:hover{border-color:#977ce8}
  .scale{height:11px;background:#eeedf4;border-radius:3px;overflow:hidden}
  .fill{height:100%;display:flex;overflow:hidden;border-radius:3px}
  .suite{background:#64748b}
  .first{background:#7964dc}
  .second{background:#3b95c5}
  .secret{background:#16866c}
  .tag{background:#dd8f28}
  .parts{display:flex;gap:5px;flex-wrap:wrap}
  .parts button{display:grid;grid-template-columns:auto 1fr;align-items:center;gap:2px 5px;text-align:left;flex-grow:1;padding:6px 8px}
  .parts span{grid-column:2;color:#676978;font-size:11px}
  i{height:8px;width:8px;border-radius:2px}
  .caption{color:var(--secondary);margin-bottom:-3px}
  .describe{display:grid;gap:6px;line-height:1.55;font-size:13px}
  .describe button{justify-self:start;font-size:12px}
  .field{display:flex;gap:6px 12px;align-items:baseline;flex-wrap:wrap}
  code{font-size:11px;color:var(--secondary)}
  @container(max-width:370px) {
    .formats button{grid-template-columns:minmax(0,1fr) auto;gap:6px}
    .scale{grid-column:1/-1;grid-row:2}
    .parts button{flex-basis:calc(50% - 3px)}
  }
</style>
