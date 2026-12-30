<script lang="ts">
  import { ArrowUp, Pencil, Plus, X } from "@lucide/svelte";
  import { maxText, textBytes } from "./document";
  import type { DocumentState, Edit } from "./types";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";

  let { value, edit, busy = false }: {
    value: DocumentState; edit?: (...changes:Edit[]) => Promise<boolean>; busy?: boolean;
  } = $props();
  let key = $state("");
  let field = $state("");
  let item = $state("");
  const fields = $derived(Object.entries(value.fields));
  const chosen = $derived(Object.hasOwn(value.fields,key.trim()));
  const long = $derived(new TextEncoder().encode(key.trim()).length > 255);
  const large = $derived(textBytes(field) > maxText);
  const largeItem = $derived(textBytes(item) > maxText);

  // WebKit truncates single-line inputs at 524,288 characters before
  // validation. Keep the whole paste, including the part over our limit.
  function submitOnEnter(event: KeyboardEvent & { currentTarget: HTMLTextAreaElement }) {
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing && event.keyCode !== 229) {
      event.preventDefault();
      event.currentTarget.form?.requestSubmit();
    }
  }

  async function save() {
    if (!edit || busy || !key.trim() || long || large) return;
    const name = key, content = field;
    if (!await edit({op:"field",key:name.trim(),value:content})) return;
    // A slow local write can finish after the next draft has already started.
    if (key === name && field === content) { field = ""; key = ""; }
  }

  async function add() {
    if (!edit || busy || !item.trim() || largeItem) return;
    const text = item;
    if (await edit({op:"insertItem",at:value.items.length,value:text.trim()}) && item === text) item = "";
  }
</script>

<div class="data">
  {#if edit || fields.length}
    <h3>Fields</h3>
    {#each fields as [name,content] (name)}
      <div class="row">
        <div class="grow"><strong><bdi>{name}</bdi></strong><div class="value"><bdi>{content}</bdi></div></div>
        {#if edit}
          <IconButton label={"Edit field " + name} disabled={busy} onclick={() => { key = name; field = content; }}><Pencil size={15}/></IconButton>
          <IconButton label={"Remove field " + name} disabled={busy} onclick={() => edit?.({op:"field",key:name,value:null})}><X size={16}/></IconButton>
        {/if}
      </div>
    {/each}
    {#if edit}
      <form onsubmit={e => { e.preventDefault(); void save(); }}>
        <input aria-label="Field name" placeholder="Field name" autocomplete="off" required bind:value={key}/>
        <textarea aria-label="Field value" placeholder="Value" rows="1" autocomplete="off"
          onkeydown={submitOnEnter} bind:value={field}></textarea>
        {#if long}<p>Field names can be up to 255 bytes.</p>{/if}
        {#if large}<p>A document can hold up to 512 KB. Shorten this value.</p>{/if}
        <Button type="submit" class="small" disabled={busy || !key.trim() || long || large}>{chosen ? "Update field" : "Add field"}</Button>
      </form>
    {/if}
  {/if}
  {#if edit || value.items.length}
    <h3>List</h3>
    {#each value.items as entry,i}
      <div class="row">
        <span class="num">{i+1}.</span><bdi class="grow">{entry}</bdi>
        {#if edit}
          {#if i > 0}
            <IconButton label={"Move item " + (i+1) + " up"} disabled={busy} onclick={() =>
              edit?.({op:"deleteItem",at:i},{op:"insertItem",at:i-1,value:entry})}><ArrowUp size={15}/></IconButton>
          {/if}
          <IconButton label={"Remove item " + (i+1)} disabled={busy} onclick={() => edit?.({op:"deleteItem",at:i})}><X size={16}/></IconButton>
        {/if}
      </div>
    {/each}
    {#if edit}
      <form class="row" onsubmit={e => {e.preventDefault(); void add();}}>
        <textarea aria-label="List item" placeholder="New list item" rows="1" autocomplete="off" required
          onkeydown={submitOnEnter} bind:value={item}></textarea>
        <IconButton label="Add item" type="submit" disabled={busy || !item.trim() || largeItem}><Plus size={18}/></IconButton>
      </form>
      {#if largeItem}<p>A document can hold up to 512 KB. Shorten this item.</p>{/if}
    {/if}
  {/if}
  {#if !edit && !fields.length && !value.items.length}<p>No fields or list items.</p>{/if}
</div>

<style>
  .data { display:flex; flex-direction:column; gap:10px; font-size:13px; overflow-wrap:anywhere }
  .row { display:flex; align-items:center; gap:6px; min-width:0 }
  form { display:grid; gap:8px }
  form.row { flex-direction:row }
  .data input,.data textarea { padding:9px 10px; font-size:13px }
  .value,bdi.grow { white-space:pre-wrap }
  .value,.num { color:var(--muted) }
  .num { align-self:flex-start }
  h3:not(:first-child) { border-top:1px solid var(--line); padding-top:15px; margin-top:8px }
</style>
