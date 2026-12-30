<script lang="ts">
  import { Check, CircleCheck, CloudAlert, Ellipsis, History, Star, UsersRound } from "@lucide/svelte";
  import type { Bridge } from "./bridge";
  import { date, readable } from "./common";
  import { itemKey, type View } from "./model";
  import { ROOT, type Confidentiality, type Item } from "./types";
  import Thumbnail from "./Thumbnail.svelte";
  import FileIcon from "./ui/FileIcon.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Privacy from "./ui/Privacy.svelte";

  let {bridge, file:f, files, grid, selected, toggle, open, menu, view, profile}: {
    profile: Confidentiality | null | undefined;
    bridge: Bridge; file: Item; files: Item[]; grid: boolean; view: View | "search";
    selected: Set<string>; toggle: (f: Item, range: boolean, files: Item[]) => void;
    open: (f: Item) => void; menu: (e: MouseEvent, f: Item) => void;
  } = $props();
  const privacyId = $props.id();
  const checked = $derived(selected.has(itemKey(f)));
  const folder = $derived(f.kind === "folder");
  const name = $derived(f.name || "Shared item");
  const sub = $derived(f.discarded && f.mount ? "Shared only" : f.deleted ? "In trash" : f.kind === "mount" ? "Unavailable" :
    f.kind === "document" ? (grid ? "Collaborative document" : "Document") : folder ? "" : readable(f.size));

  function primary(e: MouseEvent) {
    if (!f.deleted && view !== "trash" && (selected.size || e.shiftKey || e.ctrlKey || e.metaKey)) toggle(f,e.shiftKey,files.filter(item => !item.deleted));
    else open(f);
  }
  function context(e: MouseEvent) {
    e.preventDefault();
    menu(e,f);
  }
</script>

<div class={["entry", folder ? "folder" : "file", {checked}]}>
  <button type="button" class="entry-main" aria-label={(f.deleted ? "Details for " : "Open ") + name}
    aria-describedby={profile ? privacyId : undefined} onclick={primary} oncontextmenu={context} title={f.name}>
    {#if grid && !folder}<Thumbnail {bridge} item={f}/>{/if}
    <span class="entry-line">
      <FileIcon entry={f} size={grid && folder ? 38 : grid ? 26 : 30}/>
      <span class="entry-name">
        <span class="entry-title"><bdi class="single-line">{name}</bdi>
          {#if f.starred}<Star class="starred" fill="currentColor" size={14}/>{/if}
          {#if f.pin && !f.deleted}
            {#if f.pin.state === "ready"}
              <CircleCheck size={15} color="var(--green)" aria-label={f.pin.direct ? "Available offline" : "Available offline with folder"}/>
            {:else}
              <CloudAlert size={16} color="#b6650a" aria-label="Offline copy needs updating"/>
            {/if}
          {/if}
          {#if f.mount || (f.id === ROOT && !f.homeRoot)}<UsersRound size={14} class="share-mark" aria-label="Shared"/>{/if}
          {#if f.conflict}<History size={15} class="conflict" aria-label="Conflicting versions"/>{/if}
        </span>
        {#if grid && sub}<span class="entry-sub">{sub}</span>{/if}
        {#if profile}<span id={privacyId}><Privacy {profile}/></span>{/if}
      </span>
    </span>
    {#if !grid}<span class="entry-date">{date(f.modified)}</span><span class="entry-size">{sub}</span>{/if}
  </button>
  <IconButton label={"More actions for " + name} class="kebab" aria-haspopup="menu"
    onclick={e => menu(e, f)} oncontextmenu={context}><Ellipsis size={19}/></IconButton>
  {#if view !== "trash" && !f.deleted}
    <button type="button" class="select-item" role="checkbox" aria-checked={checked} aria-label={"Select " + name}
      onclick={e => toggle(f,e.shiftKey,files.filter(item => !item.deleted))} oncontextmenu={context}>
      {#if checked}<Check size={13} strokeWidth={3}/>{/if}
    </button>
  {/if}
</div>
