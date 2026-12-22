<script lang="ts">
  import type { Bridge } from "./bridge";
  import { date, readable } from "./common";
  import FileContent from "./FileContent.svelte";
  import { preview } from "./preview.svelte";
  import type { Item } from "./types";
  import FileIcon from "./ui/FileIcon.svelte";

  let {bridge,file}: {bridge:Bridge; file:Item} = $props();
  const content = preview(() => bridge, () => file, false);
</script>

<section aria-label="File preview">
  <div class="file-meta">
    <FileIcon entry={file} size={19}/>
    <span>{readable(file.size)}</span>
    {#if file.modified}<span>Updated {date(file.modified)}</span>{/if}
  </div>
  <FileContent data={content()} {file}/>
</section>

<style>
  .file-meta { display:flex; align-items:center; gap:9px; margin:14px 0 24px; font-size:13px; color:var(--muted) }
  .file-meta span + span::before { content:"·"; margin-right:9px }
  section :global(.preview-stage) { min-height:min(440px,55dvh); max-height:none; overflow:visible }
  section :global(.preview-stage pre) {
    min-height:min(490px,60dvh); max-height:none; padding:clamp(22px,5vw,60px);
    font-size:clamp(15px,1.4vw,17px); line-height:1.8; box-shadow:0 3px 16px #12397106;
  }
  section :global(.preview-stage img), section :global(.preview-stage video) {
    max-height:calc(100dvh - 290px); border-radius:10px;
  }
  @media (max-width:660px) {
    .file-meta { margin:12px 0 17px }
    section :global(.preview-stage img), section :global(.preview-stage video) { max-height:74dvh }
  }
</style>
