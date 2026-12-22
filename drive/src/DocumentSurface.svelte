<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { badges, type Ends, type PeerBadge } from "./liveCursor";
  import { mapSelection, scalarLength, textOf, utf16Offset, type Span } from "./document";
  import type { DocumentState, Participant, Style } from "./types";

  let { runs, editable = false, people = [], onText, onSelect, onCursor, onComposition, onFormat, onSave }: {
    runs: DocumentState["runs"]; editable?: boolean; people?: Participant[];
    onText?: (text:string, caret:number) => void;
    onSelect?: (span:Span) => void;
    onCursor?: (ends:Ends | null) => void;
    onComposition?: (active:boolean) => void;
    onFormat?: (style:Style) => void;
    onSave?: () => void;
  } = $props();

  let sheet: HTMLDivElement;
  let paper: HTMLDivElement;
  let composing = false;
  let last: Span = {start:0,end:0};
  type Box = {x:number; y:number; width:number; height:number};
  type Marker = { peer:PeerBadge; focus:Box; bands:Box[]; flip:boolean };
  let cursors = $state.raw<Marker[]>([]);
  let frame = 0;

  // Read a scalar offset from text nodes only. No editor data is parsed as HTML.
  function span(): Span | undefined {
    const selection = window.getSelection();
    if (!selection?.rangeCount) return;
    const range = selection.getRangeAt(0);
    if (!sheet.contains(range.startContainer) || !sheet.contains(range.endContainer)) return;
    const before = document.createRange();
    before.selectNodeContents(sheet);
    before.setEnd(range.startContainer,range.startOffset);
    const start = scalarLength(before.toString());
    return {start,end:start + scalarLength(range.toString())};
  }
  function selected() {
    const next = span();
    if (!next) { onCursor?.(null); return; }
    last = next;
    onSelect?.(next);
    const native = window.getSelection()!;
    const range = native.getRangeAt(0);
    const backwards = native.anchorNode === range.endContainer && native.anchorOffset === range.endOffset;
    onCursor?.(document.activeElement !== sheet ? null : backwards
      ? { anchor:next.end, focus:next.start } : { anchor:next.start, focus:next.end });
  }
  function point(offset:number): [Node,number] {
    const nodes = document.createTreeWalker(sheet,NodeFilter.SHOW_TEXT);
    let last: Text | undefined;
    while (nodes.nextNode()) {
      last = nodes.currentNode as Text;
      const end = utf16Offset(last.data,offset);
      if (end < last.length) return [last,end];
      offset -= scalarLength(last.data);
      if (offset <= 0) return [last,last.length];
    }
    return last ? [last,last.length] : [sheet,0];
  }
  function select(next:Span) {
    const selection = window.getSelection();
    if (!selection) return;
    const range = document.createRange();
    range.setStart(...point(next.start));
    range.setEnd(...point(next.end));
    selection.removeAllRanges();
    selection.addRange(range);
    selected();
  }
  export function focus() {
    sheet.focus({preventScroll:true});
    select(last);
  }

  // Browsers collapse a final newline in a contenteditable. Give the last
  // empty line a caret position without adding a character to the document.
  function trailingLine() {
    if (sheet.textContent?.endsWith("\n") && sheet.lastChild?.nodeName !== "BR") {
      sheet.append(document.createElement("br"));
    }
  }

  function paint(value:DocumentState["runs"]) {
    const before = sheet.textContent ?? "";
    const text = textOf({runs:value});
    const current = span();
    const positioned = mapSelection(current ?? last, before, text);
    // Avoid touching a native selection or undo stack on an unchanged echo.
    const nodes = sheet.childNodes;
    if (text === before && (
      (!value.some(r => r.styles.length) && !sheet.querySelector("[class]")) ||
      (nodes.length === value.length && value.every((run,i) =>
        nodes[i].textContent === run.text && ((nodes[i] as HTMLElement).className ?? "") === run.styles.join(" ")))
    )) return;
    const fragment = document.createDocumentFragment();
    for (const run of value) {
      if (run.styles.length) {
        const node = document.createElement("span");
        node.className = run.styles.join(" ");
        node.textContent = run.text;
        fragment.append(node);
      } else {
        fragment.append(document.createTextNode(run.text));
      }
    }
    sheet.replaceChildren(fragment);
    trailingLine();
    last = positioned;
    if (current && document.activeElement === sheet) select(positioned);
    else onSelect?.(positioned);
  }

  function changed() {
    if (!editable || composing) return;
    selected();
    const text = sheet.textContent ?? "";
    onText?.(text,last.end);
    measure();
  }
  function insert(text:string) {
    const selection = window.getSelection();
    if (!editable || !selection?.rangeCount) return;
    const range = selection.getRangeAt(0);
    if (!sheet.contains(range.commonAncestorContainer)) return;
    range.deleteContents();
    const node = document.createTextNode(text.replace(/\r\n?/g,"\n"));
    range.insertNode(node);
    trailingLine();
    range.setStart(node,node.length);
    range.collapse(true);
    selection.removeAllRanges();
    selection.addRange(range);
    changed();
  }
  function before(event:InputEvent) {
    if (event.isComposing) return;
    // Store line breaks as actual text, never as nested editable elements.
    if (event.inputType === "insertParagraph" || event.inputType === "insertLineBreak") {
      event.preventDefault(); insert("\n");
    } else if (event.inputType.startsWith("format")) event.preventDefault();
  }
  function key(event:KeyboardEvent) {
    if (!editable || event.isComposing || (!event.ctrlKey && !event.metaKey)) return;
    const action = event.key.toLowerCase();
    if (action === "s") { event.preventDefault(); onSave?.(); }
    if (action === "b" || action === "i" || action === "u") {
      event.preventDefault();
      onFormat?.(action === "b" ? "bold" : action === "i" ? "italic" : "underline");
    }
  }

  // Overlay participant cursors outside the editable DOM. Their labels can
  // never enter a user's selection, clipboard, document text or saved update.
  function measure() {
    if (frame) cancelAnimationFrame(frame);
    frame = requestAnimationFrame(() => {
      frame = 0;
      const bounds = paper.getBoundingClientRect();
      const marks: Marker[] = [];
      const box = (r:DOMRect):Box => ({
        x:r.left-bounds.left, y:r.top-bounds.top, width:r.width, height:r.height,
      });
      const present = badges(people.map(p => p.label ? p : {...p, label:"Editor " + p.device.slice(0,5)}), () => {});
      for (const [i, person] of people.entries()) {
        if (!person.selection || composing) continue;
        const {anchor,focus} = person.selection;
        const caret = document.createRange();
        caret.setStart(...point(focus));
        caret.collapse(true);
        const rect = caret.getBoundingClientRect();
        if (!rect.height) continue;
        const bands:Box[] = [];
        if (anchor !== focus) {
          const span = document.createRange();
          span.setStart(...point(Math.min(anchor,focus)));
          span.setEnd(...point(Math.max(anchor,focus)));
          for (const r of span.getClientRects()) {
            if (r.width && r.height && r.bottom > -innerHeight && r.top < 2*innerHeight) bands.push(box(r));
          }
        }
        marks.push({peer:present[i], focus:box(rect), bands, flip:rect.left > bounds.right - 126});
      }
      cursors = marks;
    });
  }
  $effect(() => {
    const value = runs;
    untrack(() => paint(value));
  });
  $effect(() => { void people; void runs; measure(); });
  onMount(() => {
    const observer = new ResizeObserver(measure);
    observer.observe(paper);
    const scroll = () => { if (people.length) measure(); };
    document.addEventListener("scroll",scroll,true);
    document.fonts?.addEventListener("loadingdone",measure);
    return () => {
      document.removeEventListener("scroll",scroll,true);
      document.fonts?.removeEventListener("loadingdone",measure);
      observer.disconnect();
      cancelAnimationFrame(frame);
    };
  });
</script>

<svelte:document onselectionchange={selected}/>
<div class="document-paper" bind:this={paper}>
  <div class="surface" bind:this={sheet} role="textbox" tabindex="0" aria-label="Document text" aria-multiline="true"
    aria-readonly={!editable} contenteditable={editable ? "plaintext-only" : "false"}
    onfocus={selected} onblur={() => onCursor?.(null)}
    onkeydown={key} onbeforeinput={before} oninput={changed}
    oncompositionstart={() => {composing = true; onComposition?.(true);}}
    oncompositionend={() => {composing = false; changed(); onComposition?.(false);}}
    onpaste={e => {
      if (!editable) return;
      e.preventDefault();
      const text = e.clipboardData?.getData("text/plain");
      if (text) insert(text);
    }}
    ondrop={e => { if (editable) e.preventDefault(); }}></div>
  {#each cursors as cursor (cursor.peer.device)}
    <div class="remote" aria-hidden="true" style:--peer={cursor.peer.color}>
      {#each cursor.bands as band}
        <span class="remote-selection" style:left={band.x+"px"} style:top={band.y+"px"}
          style:width={band.width+"px"} style:height={band.height+"px"}></span>
      {/each}
      <span class={["remote-caret",{flip:cursor.flip}]} style:left={cursor.focus.x+"px"}
        style:height={cursor.focus.height+"px"} style:top={cursor.focus.y+"px"}>
        {#key cursor.focus.x+":"+cursor.focus.y}
          <bdi>{cursor.peer.label}</bdi>
        {/key}
      </span>
    </div>
  {/each}
</div>

<style>
  .document-paper { position:relative; color:var(--ink); background:white; min-height:100%; display:flex; flex-direction:column }
  .surface {
    flex:1; width:100%; min-height:var(--paper-height,320px); padding:clamp(22px,4vw,48px);
    overflow-wrap:anywhere; outline:none; white-space:pre-wrap; tab-size:4;
    line-height:1.78; font-size:16px; caret-color:var(--blue); font-synthesis:style;
  }
  .surface:empty[contenteditable="plaintext-only"]::before {
    content:"Start writing…"; pointer-events:none; color:#8e9aaf;
  }
  .surface :global(.bold) { font-weight:730 }
  .surface :global(.italic) { font-style:italic }
  .surface :global(.underline) { text-decoration:underline; text-underline-offset:3px }
  .surface :global(.code) { font:0.94em/1.78 ui-monospace,monospace; color:#5447a7; background:#f1efff; border-radius:3px }
  .surface :global(.highlight) { background:#ffeb9c; color:#432c00 }
  .remote { pointer-events:none; user-select:none; -webkit-user-select:none }
  .remote-selection { position:absolute; background:var(--peer); opacity:.2; border-radius:2px }
  .remote-caret { position:absolute; width:2px; margin-left:-1px; background:var(--peer) }
  .remote-caret::before {
    position:absolute; top:-4px; left:-2px; content:""; width:6px; height:6px; border-radius:3px;
    background:var(--peer);
  }
  .remote-caret bdi {
    position:absolute; left:0; bottom:100%; background:var(--peer); color:white;
    padding:1px 7px; border-radius:5px 5px 5px 0; white-space:nowrap; overflow:hidden;
    max-width:115px; text-overflow:ellipsis;
    font-family:inherit; font-size:11px; font-weight:600; line-height:18px;
    animation:hide-label .24s 3.6s ease forwards;
  }
  .remote-caret.flip bdi { left:auto; right:0; border-radius:5px 5px 0 5px }
  @keyframes hide-label { to { opacity:0 } }
  @media print { .remote { display:none } }
</style>
