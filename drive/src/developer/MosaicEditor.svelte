<script lang="ts">
  import { onMount } from "svelte";
  import { Check, Eraser, RotateCcw, Save, Sunset, Trash2 } from "@lucide/svelte";
  import { message, type Bridge } from "../bridge";
  import { writable } from "../model";
  import type { Mosaic, PixelEdit, Space } from "../types";
  import Button from "../ui/Button.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { onChange } from "./live";

  let { bridge, space, changed, busy = $bindable(false), draft = $bindable() }: {
    bridge: Bridge; space: Space; changed: () => void; busy: boolean; draft: Record<number, string>;
  } = $props();

  const width = 12, height = 8;
  const white = "#ffffff";
  const colors = [
    ["Cobalt", "#315fe7"], ["Sky", "#72c0ff"], ["Navy", "#203568"],
    ["Violet", "#8761e9"], ["Rose", "#e34b77"], ["Peach", "#ff966a"],
    ["Gold", "#ffd052"], ["Leaf", "#7bd180"], ["Teal", "#0daf9f"],
  ];
  const sunset = [
    "111111111111", "111111166111", "555555666655", "555355566555",
    "553235555335", "332223353223", "000000066000", "222000006600",
  ].join("");

  let color = $state(colors[0][1]);
  let board = $state.raw<Mosaic>();
  let error = $state("");
  let focus = $state(0);
  let grid = $state<HTMLDivElement>();
  let pointer: number | undefined;
  let request = 0;
  let reload = false;
  const editable = $derived(writable(space));
  const pixels = $derived(board?.pixels.map((base, i) => draft[i] ?? base) ?? []);
  const dirty = $derived(Object.keys(draft).length);

  function check(data: Mosaic) {
    if (data.pixels.length !== width * height || !data.pixels.every(c => /^#[a-f0-9]{6}$/i.test(c))) {
      throw new Error("This mosaic uses an unsupported format.");
    }
    return data;
  }

  async function load() {
    const id = ++request;
    try {
      const data = await bridge.call("mosaic", { space:space.id });
      if (id !== request) return;
      board = check(data);
      // Preserve local brush strokes while other devices change untouched pixels.
      draft = Object.fromEntries(Object.entries(draft).filter(([i, c]) => board?.pixels[Number(i)] !== c));
    } catch (e) { if (id === request) error = message(e); }
  }

  onMount(() => {
    void load();
    return onChange(bridge, () => {
      if (busy) reload = true;
      else void load();
    });
  });

  function paint(i: number) {
    if (!editable || busy || !board || pixels[i] === color) return;
    const copy = { ...draft };
    if (board.pixels[i] === color) delete copy[i];
    else copy[i] = color;
    draft = copy;
  }

  function replace(art?: string) {
    if (!editable || !board || busy) return;
    const next: Record<number,string> = {};
    for (const [i, old] of board.pixels.entries()) {
      const c = art ? colors[Number(art[i])][1] : white;
      if (old !== c) next[i] = c;
    }
    draft = next;
  }

  function start(e: PointerEvent, i: number) {
    if (e.button || !e.isPrimary || busy || !editable) return;
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    pointer = e.pointerId;
    paint(i);
  }

  function drag(e: PointerEvent) {
    if (pointer !== e.pointerId || !e.buttons) return;
    const hit = document.elementFromPoint(e.clientX, e.clientY)?.closest<HTMLButtonElement>("[data-pixel]");
    if (hit && grid?.contains(hit)) paint(Number(hit.dataset.pixel));
  }

  function move(e: KeyboardEvent, i: number) {
    const offset: Record<string,number> = { ArrowUp:-width, ArrowDown:width, ArrowLeft:-1, ArrowRight:1 };
    if (!(e.key in offset)) return;
    e.preventDefault();
    const next = Math.max(0, Math.min(width * height - 1, i + offset[e.key]));
    grid?.querySelector<HTMLButtonElement>('[data-pixel="' + next + '"]')?.focus();
  }

  async function save() {
    if (busy || !editable || !dirty) return;
    busy = true;
    error = "";
    ++request;
    const edits: PixelEdit[] = Object.entries(draft).map(([i, c]) => ({
      x:Number(i) % width, y:Math.floor(Number(i) / width), color:c,
    }));
    try {
      board = check(await bridge.call("mosaic", { space:space.id, edits }));
      draft = {};
      changed();
    } catch (e) { error = message(e); }
    finally {
      busy = false;
      if (reload) { reload = false; void load(); }
    }
  }
</script>

<div>
  <strong>Shared mosaic</strong>
  <p>A custom reducer combines pixel edits from every device in this space.</p>
</div>
{#if error}
  <div class="notice error" role="alert">{error} <button class="text-button" onclick={() => { error = ""; void load(); }}>Reload</button></div>
{/if}

{#if board}
  <div class={["workspace", { editable }]}>
    <div class="frame">
      <div class="board" bind:this={grid} role="group" aria-label="12 by 8 mosaic" onpointermove={drag}>
        {#each pixels as pixel, i}
          <button class="pixel" disabled={busy || !editable} tabindex={focus === i ? 0 : -1}
            data-pixel={i} aria-label={"Column " + (i % width + 1) + ", row " + (Math.floor(i / width) + 1)}
            onpointerdown={e => start(e,i)} onlostpointercapture={() => pointer = undefined}
            onkeydown={e => move(e,i)} onfocus={() => focus = i} onclick={e => { if (e.detail === 0) paint(i); }}>
            <svg viewBox="0 0 10 10" aria-hidden="true"><rect fill={pixel} width="10" height="10"/></svg>
          </button>
        {/each}
      </div>
    </div>
    {#if editable}
      <div class="tools">
        <div class="palette" role="group" aria-label="Brush color">
          {#each colors as [name, hex]}
            <button class="swatch" aria-pressed={hex === color} aria-label={name} title={name} onclick={() => color = hex} disabled={busy}>
              <svg width="28" height="28" viewBox="0 0 28 28" aria-hidden="true"><circle fill={hex} cx="14" cy="14" r="14"/></svg>
              {#if hex === color}<Check size={16} color="white" strokeWidth={3}/>{/if}
            </button>
          {/each}
        </div>
        <div class="actions">
          <button class="inline" aria-pressed={color === white} disabled={busy} onclick={() => color = white}><Eraser size={16}/>Eraser</button>
          <button class="inline" disabled={busy} onclick={() => replace(sunset)}><Sunset size={16}/>Try sunset</button>
          <button class="inline" disabled={busy} onclick={() => replace()}><Trash2 size={16}/>Clear</button>
        </div>
      </div>
    {/if}
  </div>
  <div class="footer inline">
    <div class="counts" aria-live="polite">
      <strong>{board.changes} {board.changes === 1 ? "change" : "changes"} · {board.authors.length} {board.authors.length === 1 ? "device" : "devices"}</strong>
      {#if dirty}<span>{dirty} unsaved {dirty === 1 ? "pixel" : "pixels"}</span>
      {:else if board.pending}<span>{board.pending} waiting to sync</span>
      {:else if editable}<span>{board.changes ? "Paint to add a change." : "Paint here or try a sunset."}</span>{/if}
    </div>
    {#if editable}
      <div class="inline">
        {#if dirty}<Button icon={RotateCcw} disabled={busy} onclick={() => draft = {}}>Reset</Button>{/if}
        <Button class="primary" icon={Save} disabled={busy || !dirty} onclick={save}>{busy ? "Saving…" : "Save mosaic"}</Button>
      </div>
    {/if}
  </div>
{:else if !error}<div class="inline"><Spinner/>Opening mosaic…</div>{/if}

<style>
  p { margin-top:3px }
  .workspace { display:grid; gap:18px; justify-items:center; align-items:center }
  .workspace.editable { grid-template-columns:minmax(0,1fr) 146px }
  .frame { padding:8px; border:1px solid var(--line); background:#f6f8fc; border-radius:13px; width:100%; max-width:470px }
  .board { display:grid; grid-template-columns:repeat(12,minmax(0,1fr)); padding:1px; background:#dbe2ee; gap:1px; border-radius:6px; user-select:none }
  .editable .board { touch-action:none }
  .pixel { cursor:crosshair; border-radius:0; display:block; aspect-ratio:1; opacity:1; touch-action:inherit }
  .pixel:disabled { cursor:default }
  .pixel svg { width:100%; display:block; pointer-events:none }
  .pixel:focus-visible,.pixel:enabled:hover { outline:2px solid var(--ink); outline-offset:-2px; z-index:1 }
  .tools,.actions { width:100%; display:grid; gap:13px }
  .palette { display:grid; grid-template-columns:repeat(3,1fr); gap:5px; justify-items:center }
  .swatch { width:36px; height:36px; border-radius:50%; display:grid; place-items:center; position:relative }
  .swatch:hover { background:var(--hover) }
  .swatch[aria-pressed=true] { box-shadow:0 0 0 2px var(--blue) inset }
  .swatch :global(svg+svg) { position:absolute; filter:drop-shadow(0 1px 1px #0003) }
  .actions { padding-top:12px; border-top:1px solid var(--line); gap:2px }
  .actions button { font-size:13px; font-weight:510; color:var(--muted); padding:8px 12px }
  .actions button:hover { background:var(--hover) }
  .actions button[aria-pressed=true] { color:var(--blue); background:var(--selected) }
  .footer { justify-content:space-between; flex-wrap:wrap; gap:13px }
  .counts { display:grid; gap:3px; font-size:12px; color:var(--muted) }
  .counts strong { color:var(--ink); font-size:13px }
  @media(max-width:560px) {
    .workspace.editable { grid-template-columns:minmax(0,1fr); gap:10px }
    .palette { display:flex; flex-wrap:wrap; justify-content:center; gap:2px }
    .swatch { width:32px; height:32px }
    .swatch svg { width:24px; height:24px }
    .actions { display:flex; flex-wrap:wrap; justify-content:space-between; padding-top:4px }
    .actions button { padding:8px 6px; font-size:12px; gap:5px }
    .tools { gap:5px }
    .footer { display:grid; grid-template-columns:1fr; gap:10px }
    .footer > .inline :global(.primary) { flex:1 }
    .counts { display:flex; justify-content:space-between; align-items:center; flex-wrap:wrap }
  }
</style>
