import { spawn } from "node:child_process";
import { once } from "node:events";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import type { Page } from "@playwright/test";
import { expect, type Instance } from "./fixtures";

type Status = {
  phase: string; state: string; name: string; paused: boolean; online: boolean; pending: number;
  drive?: string; api?: string; account?: string; space?: string;
  storage?: { confidentiality?: string; plaintextOnly: boolean; readableLogin: boolean; unlocking: boolean };
  detail?: string; lastGood?: number; approval?: { code: string; fingerprint: string };
};
type Item = { spaceRoot?: boolean; share?: string; readOnly?: boolean; confidentiality?: string; id: string; path: string; parent: string; kind: string; version?: string; available: boolean; local: boolean; starred: boolean; top: string };
type FinderChild = { id: string; parent: string; folder: boolean; name: string; version?: string; metadata: string; shareRoot: boolean; readOnly: boolean; document: boolean };
export type Reply = {
  publication?: {
    space_id: string; confidentiality: string; layout: string; head: number; published?: number;
    state: string; can_activate: boolean; import?: string;
  };
  plan?: {space_id: string; name: string; files: number; folders: number; bytes: number; ticket: string};
  code?: string; fingerprint?: string; backup?: string; groups?: number[];
  node?: string; token?: string; text?: string; rangeData?: string;
  finder?: { fault?: string; item?: FinderChild; items?: FinderChild[]; refetch?: boolean; anchor?: string; bytes?: number };
  url?: string; versions?: { id: string; head: boolean }[]; bytes?: number; cancelled?: boolean;
  items?: { id: string; name: string }[]; snapshot?: string;
  deletion?: { count: number; shortcuts: number; confirmation: string };
  devices?: {
    known: { id: string; label: string; current: boolean }[];
    requests: { enrollmentId: string; code: string; fingerprint: string; deviceLabel: string }[];
    revoking: boolean;
  };
};
export const all = { all: true, exceptions: [] };

export class Desktop {
  private readonly proc;
  private id = 0;
  private pending = new Map<number, { ok: (value: Reply) => void; fail: (error: Error) => void }>();
  status?: Status;
  items: Item[] = [];
  activity: { id: number; path: string; kind: string; bytes: number; detail: string }[] = [];
  revision = 0;
  constructor(data: string) {
    this.proc = spawn(resolve(process.env.DRIVE_DESKTOP_BIN!), [join(data, "mac")], {
      stdio: ["pipe", "pipe", "ignore"],
    });
    createInterface({ input: this.proc.stdout }).on("line", line => {
      const msg = JSON.parse(line);
      if (msg.event === "status") this.status = msg;
      if (msg.event === "activity") this.activity = msg.items;
      if (msg.event === "library") {
        this.items = [...(msg.first ? [] : this.items), ...msg.items];
        this.revision = msg.revision;
      }
      const waiter = this.pending.get(msg.id);
      if (!waiter) return;
      this.pending.delete(msg.id);
      if (msg.error) waiter.fail(new Error(msg.error));
      else waiter.ok(msg.result);
    });
    this.proc.on("close", () => {
      for (const waiter of this.pending.values()) waiter.fail(new Error("Desktop stopped"));
      this.pending.clear();
    });
  }
  send(action: string, fields: Record<string, unknown> = {}) {
    const id = ++this.id;
    return new Promise<Reply>((ok, fail) => {
      this.pending.set(id, { ok, fail });
      this.proc.stdin.write(JSON.stringify({ id, action, ...fields }) + "\n");
    });
  }
  unlock(key: string) { return this.send("unlock", { key, label: "Drive for Mac · Studio" }); }
  async stop() {
    if (this.proc.exitCode !== null || this.proc.signalCode !== null) return;
    const exit = once(this.proc, "exit");
    this.proc.stdin.end();
    const timer = setTimeout(() => this.proc.kill("SIGKILL"), 8000);
    try { await exit; } finally { clearTimeout(timer); }
  }
}

export async function readableMac(app: Desktop, key: string, host: Instance, system: Page, folder = "Drive") {
  await app.unlock(key);
  await app.send("inspect", { drive:host.origin });
  const { url } = await app.send("beginOidc");
  await system.goto(url!);
  const link = system.getByRole("link", {name:"Open Drive for Mac"});
  const callback = await link.getAttribute("href");
  await app.send("finishOidc", { callback });
  expect(app.status?.phase).toBe("storage");
  expect(app.status?.storage?.readableLogin).toBe(true);
  await app.send("openReadable");
  expect(app.status?.phase).toBe("folder");
  expect(app.status?.storage).toMatchObject({plaintextOnly:true, confidentiality:"plaintext"});
  await app.send("configure", {path:join(host.data, folder), selection:all});
  await expect.poll(() => app.status?.state).toBe("synced");
}
