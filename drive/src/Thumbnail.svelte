<script lang="ts">
  import { cache, key, readCover } from "./office/covers";
  import { supported } from "./office/formats";
  import { onMount, untrack } from "svelte";
  import { fileType } from "./common";
  import { csvTable, separator } from "./csv";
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
  const rows = $derived(fileType(item) === "sheet" && text ? csvTable(text,7,4,separator(item))?.rows : null);
  let image=$state("");
  const office=$derived(visible && supported(item) && !!item.version);
  const address=$derived(key(item));
  // Create the shared map outside the first lookup. Otherwise a missing
  // key can be read in the same reaction that created the map and its
  // later insertion would not invalidate that first thumbnail.
  const covers=cache(untrack(()=>bridge));
  const cover=$derived(office && covers.get(address)?.image);
  $effect(()=>{
    if(!office || cover) return;
    const abort=new AbortController();
    // A refresh can bring a preview written after the file itself.
    const current=item;
    const client=bridge;
    untrack(()=>void readCover(client,current,abort.signal).catch(()=>{}));
    return ()=>abort.abort();
  });
  $effect(()=>{
    if(!cover){image="";return;}
    const url=URL.createObjectURL(cover);
    image=url;
    return ()=>URL.revokeObjectURL(url);
  });
  onMount(() => {
    const observer = new IntersectionObserver(([e]) => visible = e.isIntersecting);
    observer.observe(box);
    return () => observer.disconnect();
  });
</script>

<div class="thumb" bind:this={box} aria-hidden="true">
  {#if image}
    <img class="office-cover" src={image} alt="" draggable="false"/>
  {:else if data.url}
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
