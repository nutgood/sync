<script lang="ts">
  import { Download } from "@lucide/svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { packageSize } from "./assets";
  import type { Runtime } from "./runtime.svelte";
  let { runtime }:{runtime:Runtime}=$props();
  const done=$derived(runtime.downloaded);
  const mib=(n:number)=>Math.ceil(n/1048576);
</script>

<div class="progress">
  {#if done!==undefined}
    <Download size={16}/>
    <div class="summary">
      <div class="labels">
        <span>Downloading Office</span>
        <span class="count">{Math.floor(done/1048576)} of {mib(packageSize)} MiB</span>
      </div>
      <progress aria-label="Office download" max={packageSize} value={done}></progress>
    </div>
    <button type="button" aria-label="Cancel Office download" onclick={()=>runtime.cancel()}>Cancel download</button>
  {:else}
    <Spinner size={15}/><span role="status">{runtime.phase || "Checking browser support…"}</span>
  {/if}
</div>

<style>
  .progress,.labels{display:flex;align-items:center;gap:10px}
  .progress{min-width:0;flex:1;max-width:430px;justify-content:center;color:#344f7a;font-size:12px;padding:7px 0}
  .progress :global(svg){flex:none;color:var(--blue)}
  .summary{flex:1;min-width:0}
  .labels{justify-content:space-between;font-weight:590;flex-wrap:wrap;gap:1px 8px}
  .count{font-variant-numeric:tabular-nums;font-weight:460;color:var(--muted);white-space:nowrap}
  progress{display:block;width:100%;height:5px;border:none;appearance:none;border-radius:9px;overflow:hidden;margin-top:5px;background:#d9e3f7;accent-color:var(--blue)}
  progress::-webkit-progress-bar{background:#d9e3f7}
  progress::-webkit-progress-value{background:var(--blue);border-radius:9px}
  progress::-moz-progress-bar{background:var(--blue);border-radius:9px}
  button{font-weight:610;color:var(--blue);padding:7px 3px}
  button:hover{text-decoration:underline}
  @media(max-width:440px){.progress :global(svg){display:none}.progress{gap:6px}}
</style>
