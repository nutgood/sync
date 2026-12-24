<script lang="ts">
  import { fileType } from "./common";
  import type { Content } from "./preview.svelte";
  import type { Item } from "./types";
  import FileIcon from "./ui/FileIcon.svelte";
  import CsvPreview from "./CsvPreview.svelte";
  import TextView from "./reader/TextView.svelte";
  import { separator } from "./csv";
  import Spinner from "./ui/Spinner.svelte";

  let {file,data}: {file:Item; data:Content} = $props();
  const type = $derived(fileType(file));
  let failed = $state<string>();
</script>

<div class="preview-stage">
  {#if data.loading}
    <Spinner size={32}/>
  {:else if data.url && failed === data.url}
    <div class="no-preview" role="alert">
      <FileIcon entry={file} size={64}/>
      <p>Playback stopped. Reopen this file to try again or download it to use another player.</p>
    </div>
  {:else if data.url && type === "image"}
    <img alt={file.name} src={data.url}/>
  {:else if data.url && type === "video"}
    <!-- svelte-ignore a11y_media_has_caption (user-provided media may have embedded captions) -->
    <video src={data.url} aria-label={file.name} crossorigin="anonymous" controls playsinline
      preload={data.url.startsWith("blob:")?"auto":"metadata"} onerror={()=>failed=data.url}></video>
  {:else if data.url && type === "audio"}
    <audio src={data.url} aria-label={file.name} crossorigin="anonymous" controls
      preload={data.url.startsWith("blob:")?"auto":"metadata"} onerror={()=>failed=data.url}></audio>
  {:else if data.text && type === "sheet"}
    <CsvPreview name={file.name} text={data.text.body} delimiter={separator(file)}/>
  {:else if data.text}
    {#key file.id+"/"+file.version}<TextView {file} text={data.text.body}/>{/key}
  {:else}
    <div class="no-preview">
      <FileIcon entry={file} size={76}/>
      <p>{data.error || "Download this file to open it on your device."}</p>
    </div>
  {/if}
</div>
