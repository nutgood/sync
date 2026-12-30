<script lang="ts">
  import { warnBeforeLeaving } from "./release";
  import { onMount, untrack } from "svelte";
  import {
    Bold, Check, Code, Download, FileText, Highlighter, History, Italic, List, Share2, Tag,
    Underline, UsersRound, WifiOff, X,
  } from "@lucide/svelte";
  import { saveBlob } from "./common";
  import { liveCursor, type Ends } from "./liveCursor";
  import type { SheetProps } from "./content";
  import { DialogTask } from "./dialogTask.svelte";
  import { documentBlob, documentName, scalarLength, selectedStyle, type Span } from "./document";
  import { DocumentSession } from "./document-session.svelte";
  import { trackDraft } from "./draft";
  import type { DocumentState, Edit, Item, Participant, Style, SyncStatus } from "./types";
  import DocumentData from "./DocumentData.svelte";
  import DocumentSurface from "./DocumentSurface.svelte";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let { bridge, file, close, changed, canEdit, status, share, writerCopy }:
    SheetProps & { file:Item; canEdit:boolean; status:SyncStatus|null; share?:()=>void;
      writerCopy?:(state:DocumentState)=>Promise<void> } = $props();
  const doc = untrack(() => new DocumentSession(bridge,file,changed));
  const task = new DialogTask();
  const register = trackDraft();
  const tools = [
    {style:"bold",icon:Bold,label:"Bold"}, {style:"italic",icon:Italic,label:"Italic"},
    {style:"underline",icon:Underline,label:"Underline"}, {style:"code",icon:Code,label:"Inline code"},
    {style:"highlight",icon:Highlighter,label:"Highlight"},
  ] as const;
  let sheet = $state<DocumentSurface>();
  let selection = $state.raw<Span>({start:0,end:0});
  let ends = $state.raw<Ends | null>(null);
  let cursors = $state.raw<ReturnType<typeof liveCursor>>();
  let cursorVersion = $state(0);
  let foreground = $state(!document.hidden);
  let panel = $state<"versions" | "data">();
  let name = $state("");
  let preview = $state.raw<{name:string; state:DocumentState}>();
  let restoring = $state(false);
  let discard = $state(false);
  let active = false;
  const latest = $derived(doc.state);
  const visible = $derived(preview?.state ?? latest);
  const updateRequired = $derived(status?.updateRequired.includes(doc.address.space));
  const editable = $derived(canEdit && !updateRequired && !preview && !task.busy);
  const selected = $derived(selection.start !== selection.end);
  const online = $derived(!!status?.online && !!status.realtime);
  const stateText = $derived(doc.failure ? (doc.dirty ? "Save interrupted" : "Document unavailable") :
    updateRequired ? "Update Drive to resume sync" :
    status?.documentErrors?.includes(doc.address.space) ? "Document sync paused" :
    status?.waitingForMemory?.includes(doc.address.space) ? "Sync needs more memory" :
    !canEdit ? "View only" : doc.saving || doc.dirty ? "Saving…" :
    !status?.online ? "Offline · Saved locally" : status.pending ? "Saved locally" : "Synced");

  const show = $derived(canEdit && !updateRequired && !!latest && !preview && online && foreground);
  $effect(() => {
    if (!show) return;
    const channel = liveCursor({
      share: true,
      exchange: update => bridge.call("docPresence", {...doc.address, update}),
      redraw: () => cursorVersion++,
    });
    cursors = channel;
    const off = bridge.on(e => {
      if (e.type === "live" && e.space === doc.address.space) channel.changed();
    });
    return () => {
      off();
      channel.stop();
      cursors = undefined;
    };
  });
  $effect(() => {
    const draft = doc.draft;
    cursors?.update(draft, () => draft, doc.composing ? null : ends);
  });
  const length = $derived(scalarLength(doc.draft));
  const people = $derived.by((): Participant[] => {
    void cursorVersion;
    return show && cursors ? cursors.peers(length, doc.composing) : [];
  });

  function refresh() {
    if (active && !task.busy && !preview && !document.hidden) void doc.refresh();
  }
  onMount(() => {
    active = true;
    const rescue = register(() => doc.dirty ? {name:documentName(file.name),contents:doc.draft} : null);
    void doc.refresh();
    let remote: ReturnType<typeof setTimeout> | undefined;
    const off = bridge.on(e => {
      if (e.type === "changed" && !remote) remote = setTimeout(() => { remote = undefined; refresh(); },120);
    });
    const poll = setInterval(refresh,4500);
    return () => {
      active = false;
      rescue(); off(); doc.stop();
      clearTimeout(remote); clearInterval(poll);
    };
  });

  function dismiss(after:()=>void = close) {
    if (doc.failure && doc.dirty) { discard = true; return; }
    if (!doc.dirty) { after(); return; }
    void task.run(async () => {
      if (await doc.save()) after();
      else discard = true;
    });
  }

  function format(style: Style) {
    if (!editable || !latest || !selected) return;
    const enabled = !selectedStyle(latest.runs, selection, style);
    doc.enqueue({op:"format",...selection,style,enabled},true);
    sheet?.focus();
  }
  async function structure(...changes: Edit[]) {
    // List positions refer to the document as it is displayed.
    if (!editable || doc.dirty || doc.stale) return false;
    for (const change of changes) doc.enqueue(change);
    return await doc.save() && !doc.notice;
  }
  function saveTag() {
    const label = name.trim();
    if (!label) return;
    void task.run(async () => { if (await doc.version("tagDocument",label)) name = ""; });
  }
  function look(label:string) {
    void task.run(async () => {
      if (!await doc.save()) return;
      preview = {name:label,state:await bridge.call("document",{...doc.address,tag:label})};
    });
  }
  function current() {
    preview = undefined;
    restoring = false;
    void doc.refresh();
  }
  function restore() {
    if (!preview || !canEdit) return;
    const tag = preview.name;
    restoring = false;
    void task.run(async () => {
      if (await doc.version("restoreDocument",tag)) preview = undefined;
    });
  }
  function copyDocument() {
    void task.run(async () => {
      if (!writerCopy || !await doc.save()) return;
      if (doc.stale) await doc.refresh();
      if (!active || !doc.state || doc.stale) return;
      await writerCopy(doc.state);
    });
  }
  function download() {
    if (!visible) return;
    saveBlob(documentBlob(visible,preview ? undefined : doc.draft),documentName(file.name));
  }
  function toggle(section:"versions" | "data") {
    panel = panel === section ? undefined : section;
  }
</script>

<svelte:window onbeforeunload={e => {if (doc.dirty) warnBeforeLeaving(e);}}/>
<svelte:document onvisibilitychange={() => {foreground = !document.hidden; refresh();}}/>
<Modal title={file.name} class="document-editor" busy={task.busy} onClose={() => dismiss()}>
  {#if task.error || doc.failure || doc.notice}
    <div role="alert" class="notice error">
      {task.error || doc.failure || doc.notice+" The change wasn’t saved."}
      {#if doc.failure}
        <Button class="small" disabled={task.busy} onclick={() => doc.dirty ? doc.save() : doc.refresh()}>Retry</Button>
      {/if}
    </div>
  {/if}
  {#if visible && latest}
    <div class="toolbar">
      {#if canEdit && !preview}
        <div class="formats" role="group" aria-label="Format selected text">
          {#each tools as tool}
            <IconButton label={tool.label} disabled={!selected || !editable || doc.composing}
              aria-pressed={selected && selectedStyle(latest.runs,selection,tool.style)}
              onmousedown={e => e.preventDefault()} onclick={() => format(tool.style)}>
              <tool.icon size={17}/>
            </IconButton>
          {/each}
        </div>
      {/if}
      <div class="tools">
        <IconButton label="Fields and list" aria-pressed={panel === "data"} onclick={() => toggle("data")}><List size={18}/></IconButton>
        <IconButton label="Document versions" aria-pressed={panel === "versions"} onclick={() => toggle("versions")}><History size={18}/></IconButton>
        <IconButton label="Download plain text" onclick={download}><Download size={17}/></IconButton>
        {#if writerCopy && !preview}
          <Button class="small" icon={FileText} disabled={task.busy || doc.composing} onclick={copyDocument}>Writer copy</Button>
        {/if}
        {#if share && !preview}
          <Button class="small primary" icon={Share2} disabled={task.busy} onclick={() => dismiss(share)}>Share</Button>
        {/if}
      </div>
    </div>
    {#if preview}
      <div class="version-line">
        <Tag size={16}/><strong class="grow"><bdi>{preview.name}</bdi></strong>
        <Button class="small" disabled={task.busy} onclick={current}>Back to current</Button>
        {#if canEdit}<Button class="small primary" disabled={task.busy} onclick={() => restoring = true}>Restore version</Button>{/if}
      </div>
    {/if}
    <div class={["desk",{expanded:!!panel}]}>
      <div class="page">
        <DocumentSurface bind:this={sheet} runs={visible.runs} {editable} people={preview ? [] : people}
          onText={(text,caret) => doc.text(text,caret)} onSelect={s => selection = s} onCursor={e => ends = e}
          onComposition={v => doc.composition(v)} onFormat={format} onSave={() => void doc.save()}/>
      </div>
      {#if panel}
        <aside aria-label={panel === "versions" ? "Document versions" : "Fields and list"}>
          <div class="section-line">
            <h3>{panel === "versions" ? "Versions" : "Document data"}</h3>
            <IconButton label="Close panel" onclick={() => panel = undefined}><X size={16}/></IconButton>
          </div>
          {#if panel === "versions"}
            {#if canEdit && !preview}
              <form onsubmit={e => {e.preventDefault(); saveTag();}}>
                <label>Version name<input placeholder="First draft" bind:value={name} disabled={task.busy} autocomplete="off" maxlength="64"/></label>
                <Button type="submit" icon={Tag} class="small" disabled={!name.trim() || task.busy || latest.tags.includes(name.trim())}>Save version</Button>
              </form>
            {/if}
            {#if !latest.tags.length}<p>No named versions yet.</p>{/if}
            {#each latest.tags as label (label)}
              <button type="button" class="tag" aria-pressed={label === preview?.name} disabled={task.busy} onclick={() => look(label)}>
                <Tag size={15}/><bdi>{label}</bdi>
              </button>
            {/each}
          {:else}
            <DocumentData value={visible} edit={canEdit && !preview ? structure : undefined} busy={task.busy || doc.dirty || doc.stale}/>
          {/if}
        </aside>
      {/if}
    </div>
    <div class="footer">
      <div class="save" role="status">
        {#if doc.saving}<Spinner size={15}/>{:else if !status?.online}<WifiOff size={15}/>{:else if !doc.failure}<Check size={16}/>{/if}
        {preview ? "Viewing a named version" : stateText}
      </div>
      {#if !preview && people.length}
        <div class="people" title={people.map(p => p.label || "Editor " + p.device.slice(0,5)).join(", ")}>
          <UsersRound size={16}/>{people.length + 1} editing
        </div>
      {/if}
      <Button class="small" disabled={task.busy} onclick={() => dismiss()}>Done</Button>
    </div>
  {:else if !doc.failure}
    <div class="inline"><Spinner/>Opening document…</div>
  {/if}
</Modal>

{#if restoring && preview}
  <Modal title="Restore this version?" onClose={() => restoring = false}>
    <p>Replace the current text, fields and list with <strong><bdi>{preview.name}</bdi></strong>? The saved version stays available.</p>
    <div class="modal-actions">
      <Button onclick={() => restoring = false}>Cancel</Button>
      <Button class="primary" onclick={restore}>Confirm restore</Button>
    </div>
  </Modal>
{/if}
{#if discard}
  <Modal title="Some edits haven’t been saved" onClose={() => discard = false}>
    <p>Keep editing to retry or download a plain text copy before closing.</p>
    <div class="modal-actions">
      <Button onclick={download}>Download copy</Button>
      <Button onclick={() => discard = false}>Keep editing</Button>
      <Button class="danger" onclick={close}>Discard edits</Button>
    </div>
  </Modal>
{/if}

<style>
  :global(.modal.document-editor) { width:min(960px,calc(100vw - 28px)) }
  :global(.modal.document-editor .modal-inner) { gap:14px }
  .toolbar,.formats,.tools,.footer,.save,.people,.version-line,.tag { display:flex; align-items:center; gap:6px }
  .toolbar,.version-line,.footer { flex-wrap:wrap; gap:8px }
  .tools { flex-wrap:wrap; justify-content:flex-end }
  .tools,.footer :global(.button) { margin-left:auto }
  .toolbar { border-block:1px solid var(--line); padding:7px 0 }
  .toolbar :global(.icon-button[aria-pressed=true]),.tag[aria-pressed=true] { color:var(--blue); background:var(--selected) }
  .desk { display:grid; min-width:0; grid-template-columns:minmax(0,1fr); gap:14px }
  .desk.expanded { grid-template-columns:minmax(0,1fr) 238px }
  .page,aside { overflow:auto; max-height:52dvh; scrollbar-gutter:stable }
  .page { border:1px solid var(--line); border-radius:12px; --paper-height:clamp(200px,51dvh,650px) }
  .page:focus-within { border-color:#bccdf9; box-shadow:0 0 0 3px #3978f209 }
  aside { display:flex; flex-direction:column; gap:12px; padding:0 4px; min-width:0 }
  form { display:grid; gap:9px }
  .tag { border-radius:8px; background:var(--hover); flex:none; padding:10px 12px; text-align:left; font-size:13px }
  .footer,.version-line { font-size:13px; color:var(--muted) }
  .save { margin-right:4px }
  .people { border-radius:20px; background:#e7f8f3; color:#08745c; padding:4px 9px; font-weight:550 }
  @media(max-width:760px) {
    .desk.expanded { grid-template-columns:minmax(0,1fr) }
    .expanded .page { max-height:24dvh; --paper-height:23dvh }
    aside { max-height:28dvh }
    .toolbar .formats,.toolbar .tools { gap:4px }
    .toolbar :global(.icon-button) { width:30px; height:30px }
    .footer { font-size:12px }
  }
</style>
