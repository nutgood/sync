<script lang="ts">
  import { untrack } from "svelte";
  import { ArrowUpRight, Laptop, LockKeyhole, Server, Smartphone } from "@lucide/svelte";
  import { brief, quantity, type Snapshot } from "./model";
  import { compareViews, storedVersions, type NoteRead } from "./visibility";
  import { versionRecords } from "./versions";
  import CompareSaves from "./CompareSaves.svelte";
  import { isReadable } from "./security";
  import { client, object, table, type Target } from "./guide/lesson";

  let { snapshot, space, version, initial = -1, note, open }: {
    snapshot: Snapshot;
    space: string;
    version?: string;
    initial?: number;
    note?: NoteRead;
    open: (t: Target) => void;
  } = $props();

  let viewer = $state(untrack(() => initial));
  let selected = $state("");
  let comparing = $state(false);
  let comparison = $state("");
  let list = $derived(storedVersions(snapshot, space));
  let file = $derived(list.find(f => f.version === (version ?? selected)) ?? (version ? undefined : list[0]));
  let records = $derived(comparing ? versionRecords(snapshot, space) : []);
  let current = $derived(records.find(r => r.row.key === file?.row.key));
  let others = $derived(records.filter(r => r !== current));
  let other = $derived(others.find(r => r.row.key === comparison) ??
    others.find(r => r.tag === current?.tag) ?? others[0]);
  let views = $derived(file && compareViews(snapshot, space, file));
  let copy = $derived(views?.copies.find(d => d.index === viewer));
  let readable = $derived(isReadable(snapshot.tables.space.rows.find(r => r.key === space)));
  let actors = $derived(views ? [
    ...views.copies.filter(c => c.index === 0),
    { index: -1, label: "Server" },
    ...views.copies.filter(c => c.index !== 0),
  ] : []);
</script>

{#snippet pair(name: string, value: string, target?: Target, code = false)}
  <div class="pair">
    <span>{name}</span>
    {#if target}
      <button class={{ code }} onclick={() => open(target)}>{value}<ArrowUpRight size={13}/></button>
    {:else}
      <strong class={{ code }}>{value}</strong>
    {/if}
  </div>
{/snippet}

<div class="visibility">
  {#if readable}
    <p>This space lets the server read names and contents. Pick an encrypted space to compare what stays private.</p>
  {:else if file && views}
    {#if !version}
      <label>Stored version
        <select value={file.version} onchange={e => { selected = e.currentTarget.value; comparison = ""; }}>
          {#each list as f}
            <option value={f.version}>Change {f.seq} · {brief(f.version, 16)}</option>
          {/each}
        </select>
      </label>
    {/if}
    <div class="actors" role="group" aria-label="Whose view of the file">
      {#each actors as actor}
        {const Icon = $derived(actor.index === -1 ? Server : actor.index === 1 ? Smartphone : Laptop)}
        <button aria-pressed={actor.index === (copy?.index ?? -1)} onclick={() => viewer = actor.index}>
          <Icon size={15}/>{actor.label}
        </button>
      {/each}
    </div>
    <div class="screen">
      {#if copy}
        {#if copy.item && copy.path}
          {@render pair("Name and folder", copy.path, client)}
          {@render pair("File ID", brief(copy.item.id, 16), client, true)}
          {@render pair("Version ID", brief(file.version, 16), client, true)}
          {#if copy.item.size != null}
            {@render pair("File size", quantity(copy.item.size, "byte"))}
          {/if}
          {#if copy.item.metadata["playground.color"]}
            {@render pair("Color", copy.item.metadata["playground.color"].replace(/^Text\("(.*)"\)$/, "$1"))}
          {/if}
          {#if note?.device === copy.index}
            <div class="words">
              <small>{note.action === "wrote" ? "Text you saved" : note.action === "fetched" ? "Text from the first read" : "Text from the offline copy"}</small>
              <div>{note.text}</div>
            </div>
          {:else}
            <p>This list shows file details. A device can know the name before it gets the contents.</p>
          {/if}
        {:else}
          <p>{copy.label} has no file with this version in its current list.</p>
        {/if}
        {#if copy.seq !== undefined}
          {@render pair("Latest change on this device", String(copy.seq), client)}
        {/if}
      {:else}
        <div class="private"><LockKeyhole size={15}/>The name, folder and contents stay private.</div>
        {@render pair("File label", brief(file.tag, 16), table("version", file.row.key), true)}
        {@render pair("Version ID", brief(file.version, 16), table("version", file.row.key), true)}
        {#if views.namespace}
          {@render pair("App", String(views.namespace), table("space", space))}
        {/if}
        {#if views.author}
          {@render pair("Device ID", brief(views.author, 16), table("log", views.records.find(r => r.seq === file.seq)?.key), true)}
        {/if}
        {#if views.stored}
          {@render pair("Stored file record", quantity(views.stored.bytes, "byte"), object(views.stored.key))}
        {/if}
        {#if views.records.length}
          <div class="marks">
            <small>Actions with this label in the log</small>
            <div>
              {#each views.records as record}
                <button onclick={() => open(table("log", record.key))}>
                  <span>{record.seq}</span>{record.type}
                </button>
              {/each}
            </div>
          </div>
        {:else}
          <p>No action with this label appears in the part of the log on display.</p>
        {/if}
      {/if}
    </div>
    {#if !version && list.length > 1}
      <details class="compare" bind:open={comparing}>
        <summary>Compare stored versions</summary>
        {#if current && other}
          <label>Compare with
            <select value={other.row.key} onchange={e => comparison = e.currentTarget.value}>
              {#each others as candidate}
                <option value={candidate.row.key}>Change {candidate.seq} · {brief(candidate.version, 12)} · {candidate.tag === current.tag ? "Same file" : "Other file"}</option>
              {/each}
            </select>
          </label>
          <p>Select a row to see both values. Select a value to open the database.</p>
          <CompareSaves first={other} second={current} labels={["Compare · " + other.seq, "Selected · " + current.seq]} {open}/>
        {/if}
      </details>
    {/if}
  {:else}
    <p>Save a file in this space to compare the server’s records with each device’s copy.</p>
  {/if}
</div>

<style>
  .compare summary { cursor:pointer; font-weight:560; color:var(--primary); padding:6px 0 }
  .compare p { margin:6px 0 10px }
  .visibility { display:grid; gap:10px; min-width:0; font-size:13px; line-height:1.5; color:#434e69; container-type:inline-size }
  label, .pair, .private, button { display:flex; align-items:center; gap:7px }
  label { flex-wrap:wrap; font-weight:550 }
  select { max-width:100%; min-width:0; font:12px var(--mono); border-radius:7px; padding:7px; border:1px solid var(--border); color:var(--ink) }
  .actors { display:flex; gap:2px; padding:3px; flex-wrap:wrap; background:#eaeef7; border-radius:10px }
  .actors button { padding:6px 8px; justify-content:center; flex:1; color:#4b5674; border-radius:7px; font-weight:540 }
  .actors button[aria-pressed="true"] { background:white; color:var(--primary); box-shadow:0 1px 3px #333d721e }
  .screen { background:white; border:1px solid var(--border); border-radius:11px; padding:4px 14px; min-width:0; text-align:left }
  .private { padding:10px 0; color:#08715d; font-weight:570 }
  .pair { align-items:baseline; justify-content:space-between; padding:7px 0; flex-wrap:wrap; column-gap:14px; row-gap:1px }
  .screen > :not(:first-child) { border-top:1px solid #ecedf4 }
  .pair button, strong { font-weight:560; color:var(--ink); min-width:0; overflow-wrap:anywhere; text-align:left }
  .pair button { min-height:24px; color:var(--primary); gap:4px }
  .screen :global(svg) { flex:none }
  .code { font:12px var(--mono) }
  .words, .marks, p { padding:9px 0 }
  .words div { white-space:pre-wrap; overflow-wrap:anywhere; font-size:14px; color:var(--ink); margin-top:4px }
  .marks div { display:flex; flex-wrap:wrap; gap:5px; margin:6px 0 2px }
  .marks button { border-radius:7px; background:#f1effe; color:#5135bc; padding:5px 8px; font-size:12px }
  .marks span { font-family:var(--mono); color:#71638a }
  .screen button:hover { text-decoration:underline }
  small { font-size:12px }
  @container (max-width:340px) {
    .actors button { font-size:12px; padding:7px 5px }
    .actors :global(svg) { display:none }
    .screen { padding-inline:10px }
    .pair { flex-direction:column }
  }
</style>
