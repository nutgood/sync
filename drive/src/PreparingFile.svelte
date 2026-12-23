<script lang="ts">
  import { readable } from "./common";
  import type { StagedFile } from "./types";
  import FileIcon from "./ui/FileIcon.svelte";

  let {file,done,grid}:{file:StagedFile;done:number;grid:boolean}=$props();
  const percent=$derived(file.size ? Math.min(100,Math.floor(done*100/file.size)) : 100);
  const status=$derived(percent===100 ? "Saving locally" : "Preparing · "+percent+"%");
</script>

<!-- This is a local selection. It has no node, revision or actions yet. -->
<div class="entry file preparing" role="group" aria-label={"Preparing "+file.name}>
  <div class="entry-main">
    {#if grid}
      <div class="thumb">
        <FileIcon entry={{...file,kind:"file"}} size={64}/>
        <progress aria-label="File preparation" max="100" value={percent}></progress>
      </div>
    {/if}
    <div class="entry-line">
      <FileIcon entry={{...file,kind:"file"}} size={grid?26:30}/>
      <div class="entry-name">
        <span class="entry-title"><bdi class="single-line">{file.name}</bdi></span>
        <span class="entry-sub">{status}</span>
      </div>
    </div>
    {#if !grid}
      <div class="entry-date"><progress aria-label="File preparation" max="100" value={percent}></progress></div>
      <span class="entry-size">{readable(file.size)}</span>
    {/if}
  </div>
</div>

<style>
  .preparing .thumb{background:#f0f5ff}
  .preparing .entry-line{padding-right:14px}
  .entry-sub{color:var(--blue);font-variant-numeric:tabular-nums}
  progress{display:block;appearance:none;border:none;border-radius:8px;height:5px;width:80%;overflow:hidden;background:#d8e3fa;accent-color:var(--blue)}
  progress::-webkit-progress-bar{background:#d8e3fa}
  progress::-webkit-progress-value{background:var(--blue);border-radius:8px}
  progress::-moz-progress-bar{background:var(--blue);border-radius:8px}
  .thumb progress{position:absolute;bottom:16%;width:58%}
</style>
