// Headless fixture. Nothing in the SDK includes this test entry point.
import { fromLogin } from "@fsync/browser";
import { connect, upload, download } from "./files.js";
import { library } from "./library.js";
import type { Database, Change, Space, Sync, Transfers } from "@fsync/browser";

class Example {
  sync!: Sync;
  space!: Space;
  db!: Database;

  async loadLibrary(create = false) {
    this.db = await library(this.space, create);
    return this.db.state.rows;
  }
  events: Change[] = [];
  activity?: Transfers;
  error?: Error;
  sent?: Promise<void>;
  prepared = 0;

  async open(account: string, grant: {token: string; lifetime: number} | null, label: string, startedAt = Date.now()) {
    const origin = document.querySelector<HTMLMetaElement>('meta[name="sync-api"]')!.content;
    this.sync = await connect({
      origin, account, label, getToken: fromLogin(grant, startedAt),
      onEvent: event => this.events.push(event),
      onActivity: activity => { this.activity = activity; },
      onError: error => { this.error = error; },
    });
    return this.sync.begin();
  }

  async select() {
    this.space = await this.sync.space("Files");
    return this.space.id;
  }

  async saveSelection(names: string[]) {
    const root = await navigator.storage.getDirectory();
    return this.space.readManyTo(names.map(name => ({
      path: "/" + name,
      open: async () => (await root.getFileHandle(name, {create: true})).createWritable(),
    })));
  }

  async save(name: string) {
    const root = await navigator.storage.getDirectory();
    return download(this.space, name, await root.getFileHandle(name, {create: true}));
  }
}

declare global {
  interface Window { example: Example }
}

const app = window.example = new Example();
const input = document.querySelector("input")!;
input.addEventListener("change", () => {
  app.prepared = 0;
  app.sent = upload(app.space, [...input.files!], {
    onProgress: n => { app.prepared = n; },
  }).then(() => {}, err => { app.error = err; });
});
