import { message, RejectedError, type Bridge } from "./bridge";
import { condense, maxText, splice, textBytes, textOf } from "./document";
import { target } from "./model";
import type { DocumentState, Edit, Frontier, Item } from "./types";

// One editor. The SDK holds the durable outbox and the CRDT. This object only
// buffers input until the worker confirms local persistence.
export class DocumentSession {
  readonly address: ReturnType<typeof target>;
  state = $state.raw<DocumentState>();
  draft = $state("");
  dirty = $state(false);
  saving = $state(false);
  composing = $state(false);
  failure = $state("");
  // A field or list change the engine refused. It has been rolled back.
  notice = $state("");
  // The last edit is stored, but the merged document hasn't been read yet.
  stale = $state(false);
  private stopped = false;
  private serial = 0;
  private queue: Edit[] = [];
  private base?: Frontier;
  // The text at that base, before anything still in the queue.
  private saved = "";
  private rejected = false;
  private acknowledged?: DocumentState;
  private timer?: ReturnType<typeof setTimeout>;
  private writing?: Promise<void>;
  private reading = false;

  constructor(private readonly bridge: Bridge, file: Item, private readonly changed: () => void) {
    this.address = target(file);
  }

  private accept(next: DocumentState) {
    this.serial++;
    this.draft = this.saved = textOf(next);
    this.state = next;
    this.dirty = this.stale = this.rejected = false;
    this.failure = "";
    this.base = undefined;
    this.acknowledged = undefined;
  }

  async refresh() {
    if (this.stopped || this.reading || this.dirty || this.composing) return;
    const id = this.serial;
    this.reading = true;
    try {
      const next = await this.bridge.call("document", this.address);
      if (!this.stopped && this.serial === id && !this.dirty && !this.composing) this.accept(next);
    } catch (e) {
      if (!this.stopped && this.serial === id) this.failure = message(e);
    } finally {
      this.reading = false;
    }
  }

  composition(active: boolean) {
    this.composing = active;
    if (!active) {
      if (this.queue.length) void this.save();
      else if (this.acknowledged) this.accept(this.acknowledged);
    }
  }

  text(next: string, caret: number) {
    const op = splice(this.draft,next,caret);
    if (!op) return;
    this.draft = next;
    this.enqueue(op);
  }

  enqueue(op: Edit, immediate = false) {
    if (this.stopped || !this.state) return;
    this.serial++;
    this.notice = "";
    this.base ??= this.state.frontier;
    this.queue.push(op);
    this.dirty = true;
    if (immediate) void this.save();
    else if (!this.timer) this.timer = setTimeout(() => void this.save(),220);
  }

  async save(): Promise<boolean> {
    clearTimeout(this.timer);
    this.timer = undefined;
    if (this.stopped || this.composing) return false;
    if (this.writing) {
      await this.writing;
    } else if (this.queue.length) {
      this.saving = true;
      this.failure = "";
      this.writing = this.drain().finally(() => { this.writing = undefined; this.saving = false; });
      await this.writing;
    }
    return !this.dirty;
  }

  // Everything unsaved was undone or rolled back.
  private settle() {
    if (this.acknowledged) { this.accept(this.acknowledged); return; }
    this.dirty = this.rejected = false;
    this.failure = "";
    if (!this.stale) this.base = undefined;
  }

  private async drain() {
    while (this.queue.length && !this.stopped && !this.composing) {
      if (this.rejected) {
        this.queue = condense(this.queue,this.saved,this.draft);
        if (!this.queue.length) { this.settle(); break; }
      }
      const text = this.draft;
      if (textBytes(text) > maxText) {
        this.rejected = true;
        this.failure = "A document can hold up to 512 KB of text. Shorten it to keep saving.";
        return;
      }
      const edits = this.queue;
      this.queue = [];
      try {
        const next = await this.bridge.call("editDocument",{...this.address,frontier:this.base!,edits});
        if (this.stopped) return;
        this.saved = text;
        this.rejected = false;
        const { runs, fields, items, frontier, tags, presence, editedFrontier } = next;
        if (!runs || !fields || !items || !frontier || !tags || !presence) {
          this.base = editedFrontier;
          this.acknowledged = undefined;
          this.stale = true;
          this.dirty = !!this.queue.length;
        } else {
          const state = { runs, fields, items, frontier, tags, presence };
          if (this.queue.length || this.composing) {
            // More input arrived while persistence was pending. This exact local
            // branch excludes concurrent edits not yet displayed in the DOM.
            this.base = editedFrontier;
            this.acknowledged = state;
          } else this.accept(state);
        }
        this.changed();
      } catch (e) {
        if (e instanceof RejectedError) {
          // Nothing in the text depends on a field or list, so only the
          // refused change goes. Its form keeps what the user entered.
          const text = edits.some(edit => edit.op === "splice") ?
            edits.filter(edit => edit.op === "splice" || edit.op === "format") : [];
          if (text.length < edits.length) {
            this.notice = message(e);
            this.queue = [...text,...this.queue];
            if (!this.queue.length) { this.settle(); break; }
            continue;
          }
          this.rejected = true;
        }
        this.queue = [...edits,...this.queue];
        clearTimeout(this.timer);
        this.timer = undefined;
        this.failure = message(e);
        return;
      }
    }
    if (this.stale && !this.dirty) void this.refresh();
  }

  async version(op: "tagDocument" | "restoreDocument", name: string) {
    if (!await this.save()) return false;
    const id = ++this.serial;
    const next = await this.bridge.call(op,{...this.address,name});
    if (this.stopped || this.serial !== id || this.dirty) return false;
    this.accept(next);
    this.changed();
    return true;
  }

  stop() {
    this.stopped = true;
    clearTimeout(this.timer);
  }
}
