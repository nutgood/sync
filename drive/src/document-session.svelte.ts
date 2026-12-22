import { message, type Bridge } from "./bridge";
import { splice, textOf } from "./document";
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
  private stopped = false;
  private serial = 0;
  private queue: Edit[] = [];
  private base?: Frontier;
  private acknowledged?: DocumentState;
  private timer?: ReturnType<typeof setTimeout>;
  private writing?: Promise<void>;
  private reading = false;

  constructor(private readonly bridge: Bridge, file: Item, private readonly changed: () => void) {
    this.address = target(file);
  }

  private accept(next: DocumentState) {
    this.serial++;
    this.draft = textOf(next);
    this.state = next;
    this.dirty = false;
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

  private async drain() {
    while (this.queue.length && !this.stopped && !this.composing) {
      const edits = this.queue;
      this.queue = [];
      try {
        const next = await this.bridge.call("editDocument",{...this.address,frontier:this.base!,edits});
        if (this.stopped) return;
        if (this.queue.length || this.composing) {
          // More input arrived while persistence was pending. This exact local
          // branch excludes concurrent edits not yet displayed in the DOM.
          this.base = next.editedFrontier;
          this.acknowledged = next;
        } else this.accept(next);
        this.changed();
      } catch (e) {
        this.queue = [...edits,...this.queue];
        clearTimeout(this.timer);
        this.timer = undefined;
        this.failure = message(e);
        return;
      }
    }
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
