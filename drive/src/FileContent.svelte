<script lang="ts">
  import { fileType } from "./common";
  import type { Content } from "./preview.svelte";
  import type { Item } from "./types";
  import FileIcon from "./ui/FileIcon.svelte";
  import CsvPreview from "./CsvPreview.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let {file,data}: {file:Item; data:Content} = $props();
  const type = $derived(fileType(file));
</script>

<div class="preview-stage">
  {#if data.loading}
    <Spinner size={32}/>
  {:else if data.url && type === "image"}
    <img alt={file.name} src={data.url}/>
  {:else if data.url && type === "video"}
    <!-- svelte-ignore a11y_media_has_caption (user-provided media may have embedded captions) -->
    <video src={data.url} controls></video>
  {:else if data.url && type === "audio"}
    <audio src={data.url} controls></audio>
  {:else if data.text && type === "sheet"}
    <CsvPreview name={file.name} text={data.text.body}/>
  {:else if data.text}
    <pre>{data.text.body}</pre>
  {:else}
    <div class="no-preview">
      <FileIcon entry={file} size={76}/>
      <p>{data.error || "Download this file to open it on your device."}</p>
    </div>
  {/if}
</div>
