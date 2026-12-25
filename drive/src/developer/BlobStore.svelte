<script lang="ts">
  import { onMount } from "svelte";
  import { Boxes, Download, FileUp, LockKeyhole, Server } from "@lucide/svelte";
  import { message, type Bridge } from "../bridge";
  import { readable } from "../common";
  import { saveDownload } from "../content";
  import { writable } from "../model";
  import type { RawBlob, Space } from "../types";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { onChange } from "./live";

  let { bridge, space, changed, busy = $bindable(false) }: {
    bridge: Bridge; space: Space; changed: () => void; busy: boolean;
  } = $props();
  const encrypted = $derived(space.confidentiality==="e2ee");
  let rows = $state.raw<RawBlob[]>();
  let error = $state("");
  let selected = $state<HTMLInputElement>();
  let action = $state("");
  let request = 0;

  async function load() {
    const id = ++request;
    try {
      const result = await bridge.call("blobList", {space:space.id});
      if (id === request) rows = result;
    } catch (e) { if (id === request) error = message(e); }
  }

  onMount(() => {
    void load();
    return onChange(bridge, load);
  });

  async function run(label: string, fn: () => Promise<void>) {
    if (busy) return;
    error = "";
    busy = true;
    action = label;
    try { await fn(); }
    catch (e) { if (!(e instanceof Error && e.name === "AbortError")) error = message(e); }
    finally { busy = false; action = ""; }
  }

  function put(input: HTMLInputElement) {
    const file = input.files?.[0];
    input.value = "";
    if (!file || !writable(space)) return;
    void run((encrypted ? "Encrypting " : "Preparing ") + file.name, async () => {
      await bridge.call("putBlob", { space:space.id, name:file.name, media:file.type }, file);
      changed();
      await load();
    });
  }

  function download(row: RawBlob) {
    return run("Downloading " + row.name, () => saveDownload(row.name, row.bytes,
      stream => bridge.call("getBlob", { space:space.id, id:row.id }, undefined, stream)));
  }
</script>

<div class="heading-row inline">
  <div>
    <strong>{encrypted ? "Encrypted blobs" : "Server-readable blobs"}</strong>
    <p>Store binary data by manifest ID, outside the file tree.</p>
  </div>
  {#if writable(space)}
    <input type="file" hidden aria-label="Select a blob" bind:this={selected} onchange={e => put(e.currentTarget)} disabled={busy}/>
    <Button class="primary" icon={FileUp} disabled={busy} onclick={() => selected?.click()}>Upload blob</Button>
  {/if}
</div>
{#if error}
  <div class="notice error" role="alert">{error} <button class="text-button" onclick={() => { error = ""; void load(); }}>Reload</button></div>
{/if}
{#if busy}<div class="inline activity" role="status"><Spinner/>{action}</div>{/if}
{#if rows}
  <div class="objects">
    {#each rows as row}
      <div class="object">
        <div class="inline">
          <div class="symbol"><Boxes size={19}/></div>
          <div class="name"><bdi>{row.name}</bdi><small>{readable(row.bytes)} · {row.media}</small></div>
          <IconButton label={"Download " + row.name} disabled={busy} onclick={() => download(row)}><Download size={18}/></IconButton>
        </div>
        <code title="Manifest ID">{row.id}</code>
      </div>
    {:else}
      <div class="empty-state"><Boxes size={30}/><p>No blobs stored in this space.</p></div>
    {/each}
  </div>
  <div class="foot inline">
    {#if encrypted}<LockKeyhole size={15}/>Blobs use this space’s encryption keys.
    {:else}<Server size={15}/>The host can read blobs stored in this space.{/if}
  </div>
{:else if !error}<div class="inline"><Spinner/>Reading blobs…</div>{/if}

<style>
  .heading-row { justify-content:space-between; gap:12px; flex-wrap:wrap }
  .heading-row p { margin-top:3px }
  .objects { max-height:42dvh; overflow:auto; overscroll-behavior:contain; border:1px solid var(--line); border-radius:12px }
  .object { padding:14px }
  .object+.object { border-top:1px solid var(--line) }
  .object .inline { gap:12px }
  .object .symbol { padding:9px; border-radius:10px }
  .name { flex:1; min-width:0; display:grid; gap:2px; font-size:13px; font-weight:550 }
  .name bdi,.name small { overflow:hidden; text-overflow:ellipsis; white-space:nowrap }
  .name small,.foot { font-weight:400; color:var(--muted); font-size:12px }
  .object code { display:block; margin-top:10px; color:#44506d; font-size:12px; background:#f6f8fc; padding:8px 10px;
    border-radius:7px; overflow-wrap:anywhere; user-select:all }
  .empty-state { text-align:center; color:var(--quiet); padding:42px 10px }
  .empty-state p { margin-top:12px }
  .activity { font-size:13px; color:var(--blue); overflow-wrap:anywhere }
</style>
