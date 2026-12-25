<script lang="ts">
  import { onMount } from "svelte";
  import { ArrowDownWideNarrow, ChevronRight, CloudUpload, HardDrive, ListFilter, LockKeyhole, Shapes, ShieldCheck } from "@lucide/svelte";
  import { message } from "./bridge";
  import { readable } from "./common";
  import type { SheetProps } from "./content";
  import { writable } from "./model";
  import type { FileIndexPage, FilePublication, IndexMode, IndexRow, Item, Space, SyncStatus } from "./types";
  import Button from "./ui/Button.svelte";
  import FileIcon from "./ui/FileIcon.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let { bridge, close, changed, open, space, status }: SheetProps & {
    space: Space; status: SyncStatus | null; open: (item: Item) => void;
  } = $props();

  const modes = [
    { id: "type", label: "File type", icon: Shapes },
    { id: "size", label: "Size", icon: ArrowDownWideNarrow },
  ] as const;
  const groups: Record<IndexMode, Record<string, string>> = {
    type: { document: "Documents", image: "Images", audio: "Audio", video: "Video", other: "Other" },
    size: { 0: "10 MB+", 1: "1–10 MB", 2: "100 KB–1 MB", 3: "Under 100 KB" },
  };
  let mode = $state<IndexMode>("type");
  let group = $state("");
  let page = $state.raw<FileIndexPage>();
  let published = $state.raw<FilePublication>();
  let busy = $state<"" | "load" | "publish" | "verify" | "open">("");
  let error = $state("");
  let refreshError = $state("");
  let updating = $state(false);
  let generation = 0;
  let list = $state<HTMLDivElement>();
  let refresh: ReturnType<typeof setTimeout> | undefined;
  let alive = false;
  let shown = 32;

  const encrypted = $derived(space.confidentiality==="e2ee");
  const verified = $derived(page?.source === "verified");
  const remote = $derived(verified || page?.source === "published");
  const canPublish = $derived(writable(space) && status?.online && !status.blocked);
  const title = $derived(verified ? "Verified index" : remote ? "Published index" : "Local view");

  function description(p: FileIndexPage) {
    if (verified) return encrypted ? "The encrypted index matches the full local view." : "The published index matches the full local view.";
    if (remote) {
      if (published && p.publishedSeq === published.seq) {
        return readable(published.bytes) + (encrypted
          ? " encrypted · Only devices with access can read it."
          : " · The host can read this index.");
      }
      return "Read " + p.pages + (encrypted ? " encrypted " : " ") + (p.pages === 1 ? "page" : "pages") + ". Verify to compare the full index with your files.";
    }
    if (p.source === "rebuilt") return "The published index couldn’t be verified. Showing your local files.";
    if (p.source === "incompatible") return "This index was made with a different app version. Showing your local files.";
    if (p.source === "outdated") return "This space has changed since the last publication. Showing your local files.";
    if (!writable(space)) return "Only editors can publish a view for this space.";
    if (!status?.online) return encrypted ? "Reconnect to publish an encrypted index of these files." : "Reconnect to publish an index of these files.";
    if (status.blocked) return "Resolve blocked changes in Sync details before publishing.";
    if (!encrypted) return "Publish a server-readable index for this space.";
    return "Publish an encrypted index for devices that already have access to this space.";
  }

  async function read(verify = false, append = false) {
    const request = generation;
    if (append) shown += 32;
    let result = append ? page : undefined;
    let restarted = false;
    // Keep the visible window when pending uploads are acknowledged. A cursor
    // can never combine two different snapshots or different trust modes.
    do {
      const after = result?.next ?? undefined;
      const next = await bridge.call("viewIndex", { space: space.id, mode, group: group || undefined, verify, after });
      if (!alive || request !== generation) return;
      if (result && (result.seq !== next.seq || result.source !== next.source)) {
        if (restarted) {
          // A burst of changes is still arriving. The coalesced refresh will
          // retrieve the requested number of rows once it settles.
          return;
        }
        result = undefined;
        restarted = true;
        continue;
      }
      result = result
        ? { ...next, rows:[...result.rows, ...next.rows], pages:result.pages + next.pages }
        : next;
    } while (!result || (result.next && result.rows.length < shown));
    page = result;
  }

  async function run(action: Exclude<typeof busy, "">, job: () => Promise<void>) {
    if (busy) return;
    generation++;
    busy = action;
    refreshError = error = "";
    try { await job(); }
    catch (e) { error = message(e); }
    finally { busy = ""; }
  }

  function load() {
    return run("load", () => read(verified));
  }

  // A sync notification can arrive between pointer-down and click. Keep the
  // current view interactive. Any explicit action supersedes this snapshot,
  // including a reply that arrives in the middle of reading a second page.
  async function update() {
    if (!page) return load();
    const request = generation;
    updating = true;
    try {
      await read(verified);
      if (request === generation) refreshError = "";
    } catch (e) {
      if (request === generation) refreshError = message(e);
    } finally {
      updating = false;
    }
  }

  function choose(preset: IndexMode, filter: string) {
    if (busy || (mode === preset && group === filter)) return;
    const verify = mode === preset && verified;
    if (mode !== preset) published = undefined;
    mode = preset;
    group = filter;
    shown = 32;
    if (list) list.scrollTop = 0;
    page = undefined;
    void run("load", () => read(verify));
  }

  function publish() {
    return run("publish", async () => {
      published = await bridge.call("publishIndex", {space:space.id, mode});
      changed();
      clearTimeout(refresh);
      shown = 32;
      if (list) list.scrollTop = 0;
      await read();
    });
  }

  function preview(row: IndexRow) {
    return run("open", async () => {
      const current = await bridge.call("entry", { space: space.id, node: row.id });
      if (!alive) return;
      if (current.deleted || current.moved || current.kind !== "file" || current.version !== row.version || current.name !== row.name) {
        await read(true);
        error = "This file changed. Open it again from the updated view.";
        return;
      }
      open({...current, space:space.id});
    });
  }

  onMount(() => {
    alive = true;
    void load();
    const schedule = () => {
      clearTimeout(refresh);
      refresh = setTimeout(() => { if (busy || updating) schedule(); else void update(); }, 200);
    };
    const off = bridge.on(e => { if (e.type === "changed") schedule(); });
    return () => { alive = false; off(); clearTimeout(refresh); };
  });
</script>

<Modal title="File views" class="file-views" onClose={close} busy={busy === "publish"}>
  <div class="scope inline">
    <div class="inline location">
      <HardDrive size={17}/><bdi title={space.root?.name}>{space.root?.name}</bdi>
      {#if page}
        <span aria-live="polite">· {group ? page.matching + " of " : ""}{page.total} {page.total === 1 ? "file" : "files"}</span>
      {/if}
    </div>
    <div class="modes inline" role="group" aria-label="Group by">
      {#each modes as preset}
        <button class="inline" aria-pressed={mode === preset.id} disabled={!!busy} onclick={() => choose(preset.id, "")}>
          <preset.icon size={16}/>{preset.label}
        </button>
      {/each}
    </div>
  </div>
  <div class="filters inline" role="group" aria-label="Filter files">
    <button aria-pressed={!group} disabled={!!busy} onclick={() => choose(mode, "")}>All files</button>
    {#each Object.entries(groups[mode]) as [id, name]}
      <button aria-pressed={group === id} disabled={!!busy} onclick={() => choose(mode, id)}>{name}</button>
    {/each}
  </div>

  <div bind:this={list} class="results" aria-busy={!!busy || updating}>
    {#if !page && busy}
      <div class="empty inline"><Spinner/>Reading files…</div>
    {:else if page && !page.rows.length}
      <div class="empty inline"><ListFilter size={22}/>{group ? "No files match this filter." : "No files in this space yet."}</div>
    {:else if page}
      {#each page.rows as row, i}
        {#if i === 0 || row.group !== page.rows[i-1].group}
          <h3>{groups[mode][row.group] ?? "Other"}</h3>
        {/if}
        <button class="row inline" aria-label={"Open " + row.name} onclick={() => preview(row)} disabled={!!busy}>
          <FileIcon entry={{ name:row.name, media:row.media, kind:"file" }} size={25}/>
          <bdi title={row.name}>{row.name}</bdi><span>{readable(row.size)}</span><ChevronRight size={15}/>
        </button>
      {/each}
      {#if page.next}
        <button class="more text-button" disabled={!!busy} onclick={() => run("load", () => read(verified, true))}>Load more files</button>
      {/if}
    {/if}
  </div>

  {#if error || refreshError}
    <div class="notice error" role="alert">{error || refreshError} <button class="text-button" onclick={load}>Reload</button></div>
  {/if}
  {#if page}
    <div class="publication inline">
      <div class="summary" aria-live="polite">
        <div class={["inline", {verified}]}>
          {#if verified}<ShieldCheck size={17}/>{:else}<LockKeyhole size={15}/>{/if}<strong>{title}</strong>
        </div>
        <p>{description(page)}</p>
      </div>
      {#if verified}
        <Button onclick={close}>Done</Button>
      {:else if remote}
        <Button icon={ShieldCheck} disabled={!!busy} onclick={() => run("verify", () => read(true))}>
          {busy === "verify" ? "Verifying…" : "Verify index"}
        </Button>
      {:else if writable(space) && page.total}
        <Button class="primary" icon={CloudUpload} disabled={!!busy || !canPublish} onclick={publish}>
          {busy === "publish" ? "Publishing…" : page.publishedSeq == null ? "Publish index" : "Update index"}
        </Button>
      {/if}
    </div>
  {/if}
</Modal>

<style>
  :global(.modal.file-views) { width:min(618px,calc(100vw - 28px)) }
  .scope,.publication { justify-content:space-between; gap:16px }
  .location { min-width:0; color:var(--muted); font-size:13px; gap:7px }
  bdi { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; min-width:0 }
  .location bdi { font-weight:570; color:var(--ink) }
  .location span,.row span { white-space:nowrap }
  .modes { flex:none; background:var(--hover); padding:3px; border-radius:10px; gap:2px }
  .modes button,.filters button { font-size:12px; font-weight:550; color:var(--muted); padding:7px 12px; gap:6px }
  .modes button[aria-pressed=true] { color:var(--ink); background:white; box-shadow:0 1px 4px #18284e1c }
  .filters { flex-wrap:wrap; gap:7px }
  .filters button { border:1px solid #dce1eb; border-radius:24px; padding:6px 12px }
  .filters button:hover { background:var(--hover) }
  .filters button[aria-pressed=true] { color:var(--blue); border-color:#c9daff; background:var(--selected) }
  .results { min-height:160px; max-height:min(410px,44dvh); overflow-y:auto; overscroll-behavior:contain; border:1px solid var(--line); border-radius:12px }
  .empty { justify-content:center; color:var(--muted); font-size:13px; min-height:158px }
  .results h3 { position:sticky; top:0; padding:8px 13px; background:#f6f8fc; color:var(--muted); font:600 12px/1.5 Inter,sans-serif; letter-spacing:0 }
  .row { width:100%; gap:11px; font-size:13px; color:var(--quiet); padding:10px 12px; border-radius:0; outline-offset:-3px }
  .row:hover { background:var(--hover); color:var(--blue) }
  .row+.row { border-top:1px solid #eff2f7 }
  .row bdi { flex:1; font-weight:500; color:var(--ink) }
  .row span { color:var(--muted); font-size:12px; font-variant-numeric:tabular-nums }
  .more { display:flex; margin:10px auto }
  .summary .inline { gap:6px; font-size:13px }
  .verified { color:var(--green) }
  .summary p { font-size:12px; line-height:1.5; margin-top:5px }
  @media(max-width:520px) {
    .scope,.publication { flex-direction:column; align-items:stretch; gap:12px }
    .modes button { flex:1; justify-content:center }
    .filters button { padding:6px 10px }
    .results { max-height:38dvh }
    .row { gap:8px }
  }
</style>
