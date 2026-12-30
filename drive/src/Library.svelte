<script lang="ts">
  import type { Bridge } from "./bridge";
  import { ordered, type Order } from "./library";
  import { itemKey, target, type View } from "./model";
  import type { Confidentiality, Item, Space, StagedFile } from "./types";
  import Button from "./ui/Button.svelte";
  import Card from "./Card.svelte";
  import PreparingFile from "./PreparingFile.svelte";

  let {bridge, files, spaces, profile, order, grid, view, selected, toggle, open, menu, adding, prepared}: {
    profile: Confidentiality | null | undefined;
    adding?:StagedFile; prepared:number;
    bridge: Bridge; files: Item[]; spaces: Map<string, Space>; order: Order; grid: boolean; view: View | "search";
    selected: Set<string>; toggle: (f: Item, range: boolean, files: Item[]) => void;
    open: (f: Item) => void; menu: (e: MouseEvent, f: Item) => void;
  } = $props();

  let limit = $state(120);
  const sorted = $derived(ordered(files, order));
  const groups = $derived(view === "shared" ? [
    {name:"Shared with me", items:sorted.filter(f => !spaces.get(f.mount ?? f.space)?.owned)},
    {name:"Shared by me", items:sorted.filter(f => spaces.get(f.mount ?? f.space)?.owned)},
  ] : [
    {name:"Folders", items:sorted.filter(f => f.kind === "folder")},
    {name:"Files", items:sorted.filter(f => f.kind !== "folder")},
  ]);
  const all = $derived(groups.flatMap(group => group.items));
  const visible = $derived.by(() => {
    let remaining = limit;
    return groups.map(({name, items}) => {
      const slice = items.slice(0, remaining);
      remaining -= slice.length;
      return {name, items:slice};
    });
  });
</script>

<div class={grid ? "library grid" : "library list"}>
  {#if !grid}
    <div class="list-head"><span>Name</span><span>Last modified</span><span>Size</span><span></span></div>
  {/if}
  {#each visible as {name, items} (name)}
    {#if items.length || name==="Files" && adding}
      <section class="file-section" aria-label={name}>
        {#if grid || view === "shared"}<h2>{name}</h2>{/if}
        <div class="entries">
          {#if name==="Files" && adding}
            <PreparingFile file={adding} done={prepared} {grid}/>
          {/if}
          {#each items as file (itemKey(file))}
            {const storage = $derived(spaces.get(target(file).space)?.confidentiality)}
            <Card {bridge} {file} files={all} {grid} {selected} {toggle} {open} {menu} {view}
              profile={storage !== profile ? storage : undefined}/>
          {/each}
        </div>
      </section>
    {/if}
  {/each}
  {#if files.length > limit}
    <Button class="more-items" onclick={() => limit += 120}>Show more ({files.length - limit})</Button>
  {/if}
</div>
