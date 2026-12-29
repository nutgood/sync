// Loro indexes Unicode scalars. DOM ranges index UTF-16 code units, and map
// peer IDs must remain strings so a 64-bit peer never passes through Number.
import type { DocumentState, Edit, Style } from "./types";

export interface Span { start: number; end: number }
type Splice = Extract<Edit,{op:"splice"}>;

export function textOf(value: Pick<DocumentState,"runs">) {
  return value.runs.map(run => run.text).join("");
}

export function documentName(name: string) {
  return /\.txt$/i.test(name) ? name : name + ".txt";
}

export function documentBlob(value: DocumentState, text = textOf(value)) {
  const fields = Object.entries(value.fields).map(([k,v]) => k + ": " + v);
  const list = value.items.map(item => "• " + item);
  return new Blob([[text, fields.join("\n"), list.join("\n")].filter(Boolean).join("\n\n")],
    { type:"text/plain;charset=utf-8" });
}

export function scalarLength(text: string, end = text.length) {
  let count = 0;
  for (let i = 0; i < end && i < text.length; count++) i += text.codePointAt(i)! > 0xffff ? 2 : 1;
  return count;
}

export function utf16Offset(text: string, scalars: number) {
  let i = 0;
  while (scalars-- > 0 && i < text.length) i += text.codePointAt(i)! > 0xffff ? 2 : 1;
  return i;
}

// Compute one exact native input operation. The caret disambiguates inserting
// or deleting inside a run of equal characters. Never split a surrogate pair.
export function splice(before: string, after: string, caret?: number): Splice | undefined {
  if (before === after) return;
  let oldEnd = before.length, newEnd = after.length;
  function trimEnd(minOld:number,minNew:number) {
    while (oldEnd > minOld && newEnd > minNew && before[oldEnd - 1] === after[newEnd - 1]) {
      oldEnd--; newEnd--;
    }
    if (newEnd < after.length && (after.charCodeAt(newEnd) & 0xfc00) === 0xdc00) {
      oldEnd++; newEnd++;
    }
  }
  if (caret !== undefined) trimEnd(0,utf16Offset(after,caret));
  let start = 0;
  while (start < newEnd && start < oldEnd && before.codePointAt(start) === after.codePointAt(start)) {
    start += after.codePointAt(start)! > 0xffff ? 2 : 1;
  }
  trimEnd(start,start);
  return {
    op:"splice", at:scalarLength(before,start), delete:scalarLength(before.slice(start,oldEnd)),
    insert:after.slice(start,newEnd),
  };
}

// This mapping affects only the visible selection. Edits are always submitted
// against the exact frontier rendered to the user, never against this estimate.
const moved = (p:number, change:Splice) => {
  const inserted = scalarLength(change.insert);
  return p <= change.at ? p : p >= change.at + change.delete ?
    p + inserted - change.delete : change.at + Math.min(p - change.at,inserted);
};
export function mapSelection(selection: Span, before: string, after: string): Span {
  const change = splice(before,after);
  if (!change) return selection;
  return {start:moved(selection.start,change),end:moved(selection.end,change)};
}

// Mirrors fsync_document::MAX_VISIBLE. The engine never accepts more.
export const maxText = 512 * 1024;
export const textBytes = (text:string) => text.length * 3 <= maxText ? 0 : new TextEncoder().encode(text).length;

// Replace a run of unsaved edits by their net effect. The engine rejects a
// whole batch, so an oversized paste that was undone must not be replayed.
export function condense(edits: Edit[], before: string, after: string): Edit[] {
  const net = splice(before,after);
  const formats = edits.flatMap((edit,i) => {
    if (edit.op !== "format") return [];
    let {start,end} = edit;
    for (const next of edits.slice(i+1)) {
      if (next.op !== "splice") continue;
      // Text put in front of a formatted span isn't part of it.
      start = !next.delete && start === next.at ? start + scalarLength(next.insert) : moved(start,next);
      end = moved(end,next);
    }
    return start < end ? [{...edit,start,end}] : [];
  });
  const rest = edits.filter(edit => edit.op !== "splice" && edit.op !== "format");
  return [...(net ? [net] : []),...formats,...rest];
}

export function selectedStyle(runs: DocumentState["runs"], span: Span, style: Style): boolean {
  let index = 0;
  for (const run of runs) {
    const end = index + scalarLength(run.text);
    if (span.start < end && span.end > index && !run.styles.includes(style)) return false;
    if (end >= span.end) return span.end > span.start;
    index = end;
  }
  return false;
}
