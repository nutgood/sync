<script lang="ts">
  import { onMount } from "svelte";
  import { fileType } from "./common";
  import { csvTable } from "./csv";
  import { preview } from "./preview.svelte";
  import FileIcon from "./ui/FileIcon.svelte";
  import type { Bridge } from "./bridge";
  import type { Item } from "./types";

  let {bridge,item}: {bridge:Bridge; item:Item} = $props();
  let box: HTMLDivElement;
  let visible = $state(false);
  const content = preview(() => bridge, () => item, true, () => visible);
  const data = $derived(content());
  const text = $derived(data.text?.body);
  const rows = $derived(fileType(item) === "sheet" && text ? csvTable(text,7,4)?.rows : null);
  onMount(() => {
    const observer = new IntersectionObserver(([e]) => visible = e.isIntersecting);
    observer.observe(box);
    return () => observer.disconnect();
  });
</script>

<div class="thumb" bind:this={box} aria-hidden="true">
  {#if data.url}
    <img src={data.url} alt="" draggable="false"/>
  {:else if rows}
    <div class="sheet-mini">
      {#each rows as row}
        <div>{#each row as cell}<span>{cell}</span>{/each}</div>
      {/each}
    </div>
  {:else if text}
    <div class="text-mini"><b>{text.split("\n")[0]}</b>{text.split("\n").slice(1).join("\n").trim()}</div>
  {:else}
    <FileIcon entry={item} size={68}/>
  {/if}
</div>
