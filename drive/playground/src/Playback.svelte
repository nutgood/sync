<script lang="ts">
  import { ChevronDown, Pause, Play, StepBack, StepForward, SkipForward, History } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  let {lab}:{lab:Lab}=$props();
  let n=$derived(lab.frames.length);
</script>

<div class="playback">
  <label class="history" title="Choose an action to replay">
    <History size={15}/><span>{lab.activeRun.title}</span><ChevronDown size={13}/>
    <select aria-label="Action history" value={lab.index} onchange={e=>lab.show(Number(e.currentTarget.value))}>
      {#each lab.history as r,i}<option value={i}>{i===0?"Latest · ":""}{r.title} · {new Date(r.state.now).toLocaleTimeString()}</option>{/each}
    </select>
  </label>
  <label class="unit" title="Step by request or individual event">
    {lab.fine?"Events":"Requests"}<ChevronDown size={12}/>
    <select aria-label="Playback detail" value={lab.fine?"fine":"request"} onchange={e=>lab.detail(e.currentTarget.value==="fine")}><option value="request">Requests</option><option value="fine">Individual events</option></select>
  </label>
  <div class="controls">
    <button title="Previous step" aria-label="Previous step" disabled={!lab.cursor||!!lab.activeRun.dropped} onclick={()=>lab.seek(lab.cursor-1)}><StepBack size={15} fill="currentColor"/></button>
    <button class="play" title={lab.playing?"Pause playback":"Play trace"} aria-label={lab.playing?"Pause playback":"Play trace"} disabled={!n||!!lab.activeRun.dropped} onclick={()=>lab.playing?lab.pause():lab.play()}>
      {#if lab.playing}<Pause size={14} fill="currentColor"/>{:else}<Play size={13} fill="currentColor"/>{/if}
    </button>
    <button title="Next step" aria-label="Next step" disabled={lab.end||!!lab.activeRun.dropped} onclick={()=>lab.seek(lab.cursor+1)}><StepForward size={15} fill="currentColor"/></button>
  </div>
  <div class="scrub">
    <input type="range" aria-label="Trace position" min="0" max={n} disabled={!!lab.activeRun.dropped} value={lab.cursor}
      style:--pos={100*lab.cursor/Math.max(n,1)+"%"} oninput={e=>lab.seek(+e.currentTarget.value)} />
  </div>
  <span class="pos">{lab.cursor} / {n}</span>
  <label class="speed" title="Playback speed">{lab.speed}×<ChevronDown size={12}/>
    <select aria-label="Playback speed" bind:value={lab.speed}>{#each [.25,.5,1,2,4] as s}<option value={s}>{s}×</option>{/each}</select>
  </label>
  <button class="skip" title="Jump to latest state" aria-label="Jump to latest state" onclick={()=>lab.show(0)} disabled={lab.end&&!lab.index}><SkipForward size={15}/></button>
</div>

<style>
  .playback,.history,.controls,.speed{display:flex;align-items:center}
  .playback{gap:14px;min-height:48px;padding:7px 18px;border-bottom:1px solid var(--border);background:#fbfbfe;color:var(--secondary);font-size:12px}
  label{cursor:pointer;position:relative;gap:6px;font-weight:550;color:#484966}
  .unit{display:flex;align-items:center;gap:5px}
  .history{max-width:28%;width:210px}
  .history span{white-space:nowrap;text-overflow:ellipsis;overflow:hidden}
  .history :global(svg:first-child){color:var(--muted)}
  select{position:absolute;inset:0;width:100%;opacity:0;cursor:pointer}
  label:focus-within{outline:2px solid var(--primary)}
  .controls{gap:3px}
  button{display:grid;place-items:center;width:26px;height:26px;color:#565a76;border-radius:6px}
  button:hover:enabled{background:#eeedf8}
  .play,.play:hover:enabled{background:#eae6ff;color:var(--primary);border-radius:50%;width:27px;height:27px}
  .play:hover:enabled{background:#dcd4ff}
  .scrub{flex:1;min-width:50px}
  input{cursor:pointer;display:block;width:100%;height:18px;appearance:none;margin:0;background:linear-gradient(to right,#8067ed var(--pos),#dfdfed var(--pos)) center/100% 4px no-repeat}
  input::-webkit-slider-thumb{appearance:none;width:12px;height:12px;border-radius:50%;background:var(--primary);border:2px solid white;box-shadow:0 0 0 1px #9887e7}
  input::-moz-range-thumb{width:9px;height:9px;background:var(--primary);border:2px solid white;box-shadow:0 0 0 1px #9887e7}
  .pos{font-size:11px;font-variant-numeric:tabular-nums;white-space:nowrap}
  @container workspace (max-width:700px){.playback{gap:6px;padding:6px 10px;flex-wrap:wrap}.history{max-width:65%;width:65%}.unit{margin-left:auto}.speed{margin-left:4px}.skip{display:none}}
</style>
