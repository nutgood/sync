import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, readdir, writeFile, rename, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { createServer, type Socket } from "node:net";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { action, add, button, bytes, choose, dialog, field, newFolder, open, sync } from "./actions";
import { credentials, readableHome, Instance, expect, finishSetup, password, register, test } from "./fixtures";
import type { Page } from "@playwright/test";
import { Provider } from "./oidc-provider";
import { split } from "./split";
import { recoveryFile } from "../src/recovery";

// Native and browser clients share the server and no storage or credentials.
// Keep authorization codes, pairing values and secrets out of test reports.
test.skip(!process.env.DRIVE_DESKTOP_BIN, "Set DRIVE_DESKTOP_BIN to test the bundled Mac helper.");
const assets = resolve(process.env.DRIVE_DESKTOP_WEB || "dist");

function server(scenario: "PAIR" | "OIDC" | "FILES" | "DEVICES") {
  const host = new Instance();
  // Each server owns its database and data volume for the whole test,
  // including restarts. Leave the variable unset for SQLite.
  const file = process.env[`DRIVE_TEST_MAC_${scenario}_URL_FILE`];
  if (file) host.environment.FSYNC_DATABASE_URL_FILE = file;
  return host;
}

type Status = {
  phase: string; state: string; name: string; paused: boolean; online: boolean; pending: number;
  drive?: string; api?: string; account?: string; space?: string;
  storage?: { confidentiality?: string; plaintextOnly: boolean; readableLogin: boolean; unlocking: boolean };
  detail?: string; lastGood?: number; approval?: { code: string; fingerprint: string };
};
type Item = { spaceRoot?: boolean; confidentiality?: string; id: string; path: string; parent: string; kind: string; version?: string; available: boolean; local: boolean; starred: boolean; top: string };
type FinderChild = { id: string; parent: string; folder: boolean; name: string; version?: string; metadata: string; shareRoot: boolean; document: boolean };
type Reply = {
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
const all = { all: true, exceptions: [] };

class Desktop {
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

async function openHome(mac: Desktop) {
  if (readableHome) {
    expect(mac.status?.phase).toBe("storage");
    expect(mac.status?.storage?.readableLogin).toBe(false);
    await mac.send("openReadable");
  }
  expect(mac.status?.phase).toBe("device");
}
async function approveMac(app: Desktop, page: Page) {
  await app.send("pair");
  expect(app.status?.phase).toBe("pairing");
  await button(page, "Devices").click();
  const received = dialog(page).locator(".pair-values strong");
  await expect(received).toHaveCount(2);
  const approval = app.status?.approval;
  expect(!!approval && approval.code === await received.nth(0).innerText() &&
    approval.fingerprint === await received.nth(1).innerText()).toBe(true);
  await field(page, "Both values match my other device").check();
  await button(page, "Approve device").click();
  await expect.poll(() => app.status?.detail || app.status?.phase).toBe("folder");
  await button(page, "Close").click();
}

test("pair a Mac, mirror both ways, pause, reopen and export a version", async ({ page }) => {
  const host = server("PAIR");
  const folder = join(host.data, "Drive");
  const key = randomBytes(32).toString("hex");
  let app = new Desktop(host.data);
  try {
    await host.start(true, assets);
    await register(page, host.setup);
    await add(page, "Welcome.txt", "Sent by the browser");
    await sync(page);
    await app.unlock(key);
    await app.send("inspect", { drive: host.origin });
    await app.send("password", { username: "robin", password });
    await openHome(app);
    expect(app.status?.phase).toBe("device");
    await approveMac(app, page);
    await app.send("configure", { path: folder, selection: all });
    await expect.poll(() => readFile(join(folder, "Welcome.txt"), "utf8").catch(() => app.status?.detail)).toBe("Sent by the browser");
    const body = randomBytes(9 * 1024 * 1024 + 73);
    await writeFile(join(folder, "Studio.bin"), body);
    await app.send("changed");
    await expect(open(page, "Studio.bin")).toBeVisible({ timeout: 30_000 });
    const receivedFile = await bytes(page, () => action(page, "Studio.bin", "Download"));
    expect(receivedFile.data.equals(body)).toBe(true);
    await expect.poll(() => app.items.find(i => i.path === "Studio.bin")?.local).toBe(true);
    const node = app.items.find(i => i.path === "Studio.bin")!.id;
    expect(typeof node).toBe("string");
    await app.send("star", { node, on: true });
    await expect.poll(() => app.items.some(i => i.id === node && i.starred)).toBe(true);
    await app.send("pause", { on: true });
    await rename(join(folder, "Studio.bin"), join(folder, "Mix.bin"));
    await app.stop();
    app = new Desktop(host.data);
    await app.unlock(key);
    expect(app.status?.phase).toBe("ready");
    expect(app.status?.paused).toBe(true);
    await expect.poll(() => app.items.find(i => i.id === node)?.starred).toBe(true);
    const moved = join(host.data, "Moved folder");
    await rename(folder, moved);
    await expect(app.send("locate", { path: host.data })).rejects.toThrow();
    await app.send("locate", { path: moved });
    await app.send("pause", { on: false });
    await expect(open(page, "Mix.bin")).toBeVisible({ timeout: 30_000 });
    await expect(open(page, "Studio.bin")).toHaveCount(0);
    const version = (await app.send("history", { node })).versions?.[0]?.id;
    expect(typeof version).toBe("string");
    const destination = join(host.data, "export.bin");
    const transfer = app.send("download", { node, destination, version });
    await app.send("cancelTransfer");
    expect((await transfer).cancelled).toBe(true);
    await expect(readFile(destination)).rejects.toThrow(/ENOENT/);
    await app.send("download", { node, destination, version });
    expect((await readFile(destination)).equals(body)).toBe(true);
    await expect(app.send("download", { node, destination })).rejects.toThrow(/already exists/);
    await expect.poll(() => app.status?.detail || app.status?.state).toBe("synced");
    const welcome = app.items.find(i => i.path === "Welcome.txt")!.id;
    const original = (await app.send("history", { node: welcome })).versions![0].id;
    await writeFile(join(moved, "Welcome.txt"), "Second version");
    await app.send("changed");
    await expect.poll(async () => (await app.send("history", { node: welcome })).versions?.length).toBe(2);
    await expect.poll(() => app.status?.state).toBe("synced");
    const heads = (await app.send("history", { node: welcome })).versions!.filter(v => v.head).map(v => v.id);
    await expect(app.send("restoreVersion", { node: welcome, version: original, heads: [original] })).rejects.toThrow(/changed/);
    expect(await readFile(join(moved, "Welcome.txt"), "utf8")).toBe("Second version");
    await app.send("restoreVersion", { node: welcome, version: original, heads });
    await expect.poll(() => readFile(join(moved, "Welcome.txt"), "utf8")).toBe("Sent by the browser");
    await expect.poll(() => app.status?.state).toBe("synced");
    const history = (await app.send("history", { node: welcome })).versions!;
    expect(history).toHaveLength(3);
    expect(history.some(v => v.id === heads[0] && !v.head)).toBe(true);
    await app.send("disconnect");
    expect((await readFile(join(moved, "Mix.bin"))).equals(body)).toBe(true);
  } finally {
    await app.stop();
    await host.cleanup();
  }
});

test("return from SSO, recover, restart offline and reconnect without another login", async ({ browser, page }) => {
  const provider = new Provider();
  const host = server("OIDC");
  let app = new Desktop(host.data);
  const macKey = randomBytes(32).toString("hex");
  const system = await browser.newPage();
  try {
    await provider.start();
    provider.configure(host);
    host.environment.FSYNC_LOCAL_LOGIN = "false";
    await host.start(true, assets);
    await page.goto(host.setup);
    await button(page, "Continue with Northwind").click();
    const key = await finishSetup(page);
    await add(page, "Shared.txt", "Created after SSO");
    await sync(page);
    await app.unlock(macKey);
    await app.send("inspect", { drive: host.origin });
    const { url } = await app.send("beginOidc");
    await system.goto(url!);
    const link = system.getByRole("link", { name: "Open Drive for Mac" });
    await expect(link).toBeVisible();
    const callback = await link.getAttribute("href");
    expect(callback?.startsWith("org.fsync.drive.mac://login/callback?")).toBe(true);
    await app.send("finishOidc", { callback });
    await openHome(app);
    expect(app.status?.name).toBe(provider.email);
    expect(app.status?.phase).toBe("device");
    await expect(app.send("finishOidc", { callback })).rejects.toThrow();
    expect(provider.exchanges).toBe(2);
    await app.send("recover", { key: recoveryFile(key) });
    expect(app.status?.phase).toBe("folder");
    const path = join(host.data, "Drive");
    await app.send("configure", { path, selection: all });
    await expect.poll(() => readFile(join(path, "Shared.txt"), "utf8").catch(() => app.status?.detail)).toBe("Created after SSO");
    await expect.poll(() => app.status?.state).toBe("synced");
    const exchanges = provider.exchanges;
    await app.stop();
    await host.stop();
    await writeFile(join(path, "Offline.txt"), "Edited without the server");
    app = new Desktop(host.data);
    // Simulate a connection that accepts requests but never replies.
    // Cached files must appear before the first remote check completes.
    const held = new Set<Socket>();
    const endpoint = new URL(host.origin);
    const slow = createServer(socket => {
      held.add(socket);
      socket.on("error", () => {});
      socket.on("close", () => held.delete(socket));
    });
    slow.listen(Number(endpoint.port), "127.0.0.1");
    await once(slow, "listening");
    try {
      await app.unlock(macKey);
      await expect.poll(() => app.status?.phase).toBe("ready");
      await expect.poll(() => app.items.some(i => i.path === "Shared.txt" && i.local), { timeout: 5000 }).toBe(true);
    } finally {
      const closed = once(slow, "close");
      slow.close();
      for (const socket of held) socket.destroy();
      await closed;
    }
    await expect.poll(() => app.status?.pending).toBeGreaterThan(0);
    await expect.poll(() => app.status?.state).toBe("offline");
    await expect(app.send("disconnect")).rejects.toThrow(/pending changes/);
    await app.stop();
    app = new Desktop(host.data);
    await app.unlock(macKey);
    await expect.poll(() => app.status?.pending).toBeGreaterThan(0);
    await host.start(false, assets);
    await app.send("refresh");
    await expect.poll(() => app.status?.state, { timeout: 30_000 }).toBe("synced");
    await page.reload();
    await expect(open(page, "Offline.txt")).toBeVisible();
    const received = await bytes(page, () => action(page, "Offline.txt", "Download"));
    expect(received.data.toString()).toBe("Edited without the server");
    expect(provider.exchanges).toBe(exchanges);
  } finally {
    await system.close();
    await app.stop();
    await host.cleanup();
    await provider.close();
  }
});

test("organize online-only files, reject stale operations and restore from Drive Trash", async ({ page }) => {
  const host = server("FILES");
  const mac = new Desktop(host.data);
  try {
    await host.start(true, assets);
    const key = await register(page, host.setup);
    await newFolder(page, "Recordings");
    await add(page, "Track.txt", "first take");
    await sync(page);
    await mac.unlock(randomBytes(32).toString("hex"));
    await mac.send("inspect", { drive: host.origin });
    await mac.send("password", { username: "robin", password });
    await openHome(mac);
    await mac.send("recover", { key });
    const path = join(host.data, "Drive");
    await mac.send("configure", { path, selection: { all: false, exceptions: [] } });
    async function settled(name: string) {
      await expect.poll(() => mac.status?.state === "synced" && mac.items.some(i => i.path === name)).toBe(true);
      return mac.items.find(i => i.path === name)!;
    }
    const item = await settled("Track.txt");
    const stale = mac.revision;
    const folder = await settled("Recordings");
    await mac.send("relocate", { node: item.id, parent: item.parent, name: "Final.txt", revision: stale });
    expect((await settled("Final.txt")).local).toBe(false);
    await expect(open(page, "Final.txt")).toBeVisible();
    await expect(mac.send("moveToTrash", { node: item.id, revision: stale })).rejects.toThrow(/changed/);
    await mac.send("relocate", { node: item.id, parent: folder.id, name: "Final.txt", revision: mac.revision });
    const moved = await settled("Recordings/Final.txt");
    expect(moved.id).toBe(item.id);
    await expect(readFile(join(path, "Recordings/Final.txt"))).rejects.toThrow(/ENOENT/);
    await mac.send("moveToTrash", { node: item.id, revision: mac.revision });
    await expect.poll(() => mac.status?.state === "synced" && !mac.items.some(i => i.id === item.id)).toBe(true);
    const firstTrash = await mac.send("trash");
    expect(firstTrash.items?.some(i => i.id === item.id && i.name === "Final.txt")).toBe(true);
    const first = await mac.send("previewTrash", { node: item.id, snapshot: firstTrash.snapshot });
    expect(first.deletion?.count).toBe(1);
    await mac.send("restore", { node: item.id, name: "Final.txt" });
    expect((await settled("Recordings/Final.txt")).id).toBe(item.id);
    await expect(mac.send("discardTrash", { confirmation: first.deletion!.confirmation })).rejects.toThrow();
    await expect(mac.send("previewTrash", { snapshot: firstTrash.snapshot })).rejects.toThrow(/changed/);
    const source = join(host.data, "Outtakes.bin");
    const payload = randomBytes(9 * 1024 * 1024 + 5);
    await writeFile(source, payload);
    const link = join(host.data, "Alias.bin");
    await symlink(source, link);
    await expect(mac.send("upload", { parent: folder.id, source: link })).rejects.toThrow(/regular file/);
    const interrupted = mac.send("upload", { parent: folder.id, source });
    await mac.send("cancelTransfer");
    expect((await interrupted).cancelled).toBe(true);
    const upload = await mac.send("upload", { parent: folder.id, source });
    expect(upload.bytes).toBe(payload.length);
    expect((await settled("Recordings/Outtakes.bin")).local).toBe(false);
    await expect(mac.send("upload", { parent: folder.id, source })).rejects.toThrow(/already exists/);
    expect((await readFile(source)).equals(payload)).toBe(true);
    await expect(readFile(join(path, "Recordings/Outtakes.bin"))).rejects.toThrow(/ENOENT/);
    await open(page, "Recordings").click();
    await expect(open(page, "Final.txt")).toBeVisible();
    await expect(open(page, "Outtakes.bin")).toBeVisible();
    const download = await bytes(page, () => action(page, "Outtakes.bin", "Download"));
    expect(download.data.equals(payload)).toBe(true);
    await mac.send("select", { selection: { all: false, exceptions: [folder.id] } });
    await expect.poll(() => readFile(join(path, "Recordings/Final.txt"), "utf8").catch(() => mac.status?.detail)).toBe("first take");
    await expect.poll(() => readFile(join(path, "Recordings/Outtakes.bin")).then(b => b.equals(payload), () => false)).toBe(true);
    await expect.poll(() => mac.status?.state).toBe("synced");
    await mac.send("moveToTrash", { node: folder.id, revision: mac.revision });
    await expect.poll(() => mac.status?.state === "synced" && !mac.items.some(i => i.id === folder.id)).toBe(true);
    const { snapshot } = await mac.send("trash");
    const preview = await mac.send("previewTrash", { snapshot });
    expect(preview.deletion).toMatchObject({ count: 3, shortcuts: 0 });
    await expect(mac.send("discardTrash", { confirmation: "wrong" })).rejects.toThrow(/Review/);
    expect((await mac.send("trash")).items?.map(i => i.id)).toEqual([folder.id]);
    const confirmed = await mac.send("previewTrash", { snapshot });
    const confirmation = confirmed.deletion!.confirmation;
    await mac.send("discardTrash", { confirmation });
    await expect(mac.send("discardTrash", { confirmation })).rejects.toThrow(/Review/);
    expect((await mac.send("trash")).items).toEqual([]);
    await expect(mac.send("restore", { node: folder.id })).rejects.toThrow();
  } finally {
    await mac.stop();
    await host.cleanup();
  }
});

test("a paired Mac can review and approve a new browser and remove it later", async ({ page, browser }) => {
  const host = server("DEVICES");
  const mac = new Desktop(host.data);
  const next = await browser.newPage();
  try {
    await host.start(true, assets);
    const key = await register(page, host.setup);
    await mac.unlock(randomBytes(32).toString("hex"));
    await mac.send("inspect", { drive: host.origin });
    await mac.send("password", { username: "robin", password });
    await openHome(mac);
    await mac.send("recover", { key });
    const path = join(host.data, "Drive");
    await mac.send("configure", { path, selection: all });
    await expect.poll(() => mac.status?.state).toBe("synced");
    const devices = async () => (await mac.send("devices")).devices!;
    const current = (await devices()).known.find(d => d.current)!;
    await expect(mac.send("removeDevice", { device: current.id })).rejects.toThrow(/different/);
    await next.goto(host.origin);
    await credentials(next, "robin", false, "Travel laptop");
    await button(next, "Pair with another device").click();
    const shown = next.locator(".pair-values strong");
    await expect(shown).toHaveCount(2);
    const [request] = (await devices()).requests;
    expect(request.deviceLabel).toBe("Travel laptop");
    expect(request.code === await shown.nth(0).innerText() &&
      request.fingerprint === await shown.nth(1).innerText()).toBe(true);
    await expect(mac.send("approveDevice", { request: { ...request, deviceLabel: "Changed" } })).rejects.toThrow(/changed/);
    await mac.send("approveDevice", { request });
    await expect(next.getByRole("heading", { name: "My drive", exact: true })).toBeVisible();
    await writeFile(join(path, "On the road.txt"), "Checked from a Mac");
    await mac.send("changed");
    await expect(open(next, "On the road.txt")).toBeVisible();
    const approved = await devices();
    expect(approved.requests.length).toBe(0);
    const other = approved.known.find(d => d.label === "Travel laptop")!;
    await mac.send("removeDevice", { device: other.id });
    await expect.poll(async () => (await devices()).known.some(d => d.id === other.id)).toBe(false);
    await expect.poll(async () => (await devices()).revoking).toBe(false);
    await writeFile(join(path, "Still connected.txt"), "After removal");
    await mac.send("changed");
    await expect(open(page, "Still connected.txt")).toBeVisible();
  } finally {
    await next.close();
    await mac.stop();
    await host.cleanup();
  }
});

test("discover a separate Sync API, pair via OIDC and keep syncing during a Drive web rollout", async ({ page, browser }) => {
  test.skip(!process.env.DRIVE_WEB_BIN, "Requires a separate Drive web server");
  const provider = new Provider();
  const deployment = await split(provider, true);
  const mac = new Desktop(deployment.server.data);
  const system = await browser.newPage();
  try {
    await page.goto(deployment.server.setup);
    await button(page, "Continue with Northwind").click();
    await finishSetup(page);
    await mac.unlock(randomBytes(32).toString("hex"));
    await mac.send("inspect", { drive: deployment.app });
    expect(mac.status?.api).toBe(deployment.api);
    expect(mac.status?.drive).toBe(deployment.app);
    const { url } = await mac.send("beginOidc");
    await system.goto(url!);
    expect(provider.lastAuthorization!.get("redirect_uri")).toBe(deployment.app + "/drive/oidc/callback");
    const link = system.getByRole("link", { name: "Open Drive for Mac" });
    await expect(link).toBeVisible();
    await mac.send("finishOidc", { callback: await link.getAttribute("href") });
    await openHome(mac);
    expect(mac.status?.name).toBe(provider.email);
    await approveMac(mac, page);
    const path = join(deployment.server.data, "My Drive");
    await mac.send("configure", { path, selection: { all: false, exceptions: [] } });
    await expect.poll(() => mac.status?.state).toBe("synced");

    // Existing desktop replicas only need the Sync origin. The default
    // online-only mode must also retain files explicitly added in Finder.
    await deployment.stop();
    const name = "New on this Mac.txt";
    await writeFile(join(path, name), "Written during the web update");
    await mac.send("changed");
    await expect.poll(() => mac.items.some(item => item.path === name && item.local)).toBe(true);
    await expect.poll(() => mac.status?.state).toBe("synced");
    await deployment.start();
    await page.reload();
    await expect(open(page, name)).toBeVisible();
    const received = await bytes(page, () => action(page, name, "Download"));
    expect(received.data.toString()).toBe("Written during the web update");
    expect(provider.exchanges).toBe(2);
  } finally {
    await system.close();
    await mac.stop();
    await deployment.cleanup();
  }
});

for (const shared of [false, true]) {
  test(`web folders and live subfolders in Drive and Finder (${shared ? "shared" : "personal"})`, async ({ page }) => {
    const host = server("FILES");
    let mac = new Desktop(host.data);
    const secret = randomBytes(32).toString("hex");
    try {
      await host.start(true, assets);
      await register(page, host.setup);
      await newFolder(page, "Projects");
      await open(page, "Projects").click();
      await newFolder(page, "Empty");
      await newFolder(page, "Research");
      await open(page, "Research").click();
      await add(page, "Notes.txt", "field notes");
      await sync(page);
      if (shared) {
        await button(page, "My drive").first().click();
        await action(page, "Projects", "Share");
        await button(page, "Create view-only link").click();
        await button(page, "Done").click();
        await sync(page);
        await open(page, "Projects").click();
        await open(page, "Research").click();
      }
      await mac.unlock(secret);
      await mac.send("inspect", { drive: host.origin });
      await mac.send("password", { username: "robin", password });
      await openHome(mac);
      await approveMac(mac, page);
      const path = join(host.data, "Drive");
      await mac.send("configure", { path, selection: { all: false, exceptions: [] } });
      const root = "0".repeat(32);
      async function request(query: Record<string, unknown>, file?: string) {
        const { finder } = await mac.send("finder", { ticket: randomBytes(16).toString("hex"), query, file });
        expect(finder).toBeDefined();
        return finder!;
      }
      async function listing(parent: string) {
        const reply = await request({ op: "page", parent });
        expect(reply.fault).toBeFalsy();
        return reply.items!;
      }
      async function check(relative: string, parent: string, folder = true) {
        await expect.poll(() => mac.status?.state === "synced" && mac.items.map(i => i.path)).toContain(relative);
        const item = mac.items.find(i => i.path === relative)!;
        expect(item).toMatchObject({ kind: folder ? "folder" : "file", parent, available: true, local: false });
        expect(await listing(parent)).toContainEqual(expect.objectContaining({ id: item.id, parent, folder, name: relative.split("/").at(-1) }));
        return item.id;
      }
      const projects = await check("Projects", root);
      const empty = await check("Projects/Empty", projects);
      expect(await listing(empty)).toEqual([]);
      const research = await check("Projects/Research", projects);
      await check("Projects/Research/Notes.txt", research, false);
      await mac.send("clearActivity");
      expect(mac.activity).toEqual([]);
      await listing(research);
      expect(mac.activity).toEqual([]);
      await newFolder(page, "Today");
      await sync(page);
      const today = await check("Projects/Research/Today", research);
      await open(page, "Today").click();
      await add(page, "Sample.txt", "sample");
      await sync(page);
      const sample = await check("Projects/Research/Today/Sample.txt", today, false);
      const relative = "Projects/Research/Today/Sample.txt";
      await expect.poll(() => mac.activity.some(e => e.kind === "added" && e.path === relative)).toBe(true);
      const file = join(host.data, "From Finder.txt");
      const found = (await listing(today)).find(i => i.id === sample)!;
      expect((await request({ op: "fetch", node: sample, version: found.version }, file)).bytes).toBe(6);
      expect(await readFile(file, "utf8")).toBe("sample");
      expect(mac.activity[0]).toMatchObject({ kind: "download", path: relative, bytes: 6, detail: "Finder" });
      await writeFile(file, "Saved from Finder");
      const edited = await request({ op: "write", node: sample, version: found.version, metadata: found.metadata }, file);
      expect(edited.item?.id).toBe(sample);
      expect(edited.item?.version).not.toBe(found.version);
      const saveID = mac.activity[0].id;
      expect(mac.activity[0]).toMatchObject({ kind: "upload", path: relative, bytes: 17, detail: "Finder" });
      expect((await request({ op: "write", node: sample, version: found.version }, file)).fault).toBe("stale");
      expect(mac.activity.filter(e => e.path === relative && e.kind.startsWith("upload"))).toHaveLength(1);
      const nested = await request({ op: "create", parent: projects, name: "From Finder", folder: true });
      expect(mac.activity[0]).toMatchObject({ kind: "created", path: "Projects/From Finder" });
      expect(nested.item?.parent).toBe(projects);
      const nestedID = await check("Projects/From Finder", projects);
      expect(nestedID).toBe(nested.item?.id);
      const { bytes: count } = await mac.send("download", { node: sample, destination: join(host.data, "Copy.txt") });
      expect(count).toBe(17);
      expect(mac.activity[0]).toMatchObject({ kind: "exported", path: relative, bytes: 17 });
      expect(await readFile(join(host.data, "Copy.txt"), "utf8")).toBe("Saved from Finder");
      if (shared) {
        const entry = (await listing(root)).find(i => i.id === projects)!;
        expect(entry.shareRoot).toBe(true);
        expect((await request({ op: "delete", node: projects, metadata: entry.metadata })).fault).toBe("readonly");
        expect((await request({ op: "move", node: nestedID, parent: root, name: "Outside", metadata: nested.item!.metadata })).fault).toBe("readonly");
      }
      const created = await mac.send("createDocument", { parent: nestedID, name: "Collaborative" });
      await expect.poll(() => mac.items.find(i => i.id === created.node)?.path).toBe("Projects/From Finder/Collaborative.txt");
      const draft = (await listing(nestedID)).find(i => i.id === created.node)!;
      expect(draft).toMatchObject({ document: true, name: "Collaborative.txt", folder: false });
      await expect(mac.send("createDocument", { parent: nestedID, name: "Collaborative.txt" })).rejects.toThrow(/already/);
      await writeFile(file, "First line from the Mac");
      const initial = await request({ op: "write", node: draft.id, version: draft.version, metadata: draft.metadata }, file);
      expect(initial.fault).toBeFalsy();
      expect(initial.item?.version).not.toBe(draft.version);
      await mac.send("createFolder", { parent: nestedID, name: "More" });
      const more = await check("Projects/From Finder/More", nestedID);
      await expect.poll(() => mac.activity.find(e => e.id === saveID)?.kind).toBe("uploaded");
      await mac.stop();
      mac = new Desktop(host.data);
      await mac.unlock(secret);
      expect(await check("Projects/From Finder/More", nestedID)).toBe(more);
      expect(mac.activity.find(e => e.id === saveID)?.kind).toBe("uploaded");
      expect(mac.activity.filter(e => e.path === relative).map(e => e.kind)).toEqual(["exported", "uploaded", "download", "added"]);
      await mac.send("clearActivity");
      expect(mac.activity).toEqual([]);
      await mac.send("refresh");
      await expect.poll(() => mac.status?.state).toBe("synced");
      await mac.send("activity");
      expect(mac.activity).toEqual([]);
      expect(await check("Projects/Research/Today/Sample.txt", today, false)).toBe(sample);
      await expect(readFile(join(path, "Projects/Research/Today/Sample.txt"))).rejects.toThrow(/ENOENT/);
    } finally {
      await mac.stop();
      await host.cleanup();
    }
  });
}

test("native media seeks read exact bytes and stop on pause or replacement", async ({ page }) => {
  const host = server("FILES");
  const phone = new Desktop(host.data);
  const mirror = join(host.data, "Offline");
  const name = "Project.bin";
  const current = () => phone.items.find(i => i.path === name);
  try {
    await host.start(true, assets);
    await register(page, host.setup);
    const data = randomBytes(5 * 1024 * 1024 + 29);
    await add(page, name, data, "application/octet-stream");
    await sync(page);
    await phone.unlock(randomBytes(32).toString("hex"));
    await phone.send("inspect", {drive: host.origin});
    await phone.send("password", {username: "robin", password});
    await openHome(phone);
    await approveMac(phone, page);
    await phone.send("configure", {path:mirror,selection:{all:false,exceptions:[]}});
    await expect.poll(() => current()?.version).toBeTruthy();
    const file = current()!;
    let serial = 0;
    const seek = (offset: number, length: number, ticket = String(++serial)) =>
      phone.send("readRange", {node:file.id,version:file.version,offset,length,ticket});
    const check = async (offset: number, length: number) => {
      const result = await seek(offset,length);
      expect(Buffer.from(result.rangeData!, "base64").equals(data.subarray(offset,offset+length))).toBe(true);
    };
    await Promise.all([check(data.length-512,512), check(0,2), check(1048573,1048576)]);
    await expect(seek(data.length-1,2)).rejects.toThrow(/range/);
    await expect(seek(0,1048577)).rejects.toThrow(/range/);
    const pending = seek(3145728, 1048576, "previous");
    await phone.send("cancelRange", {ticket:"previous"});
    const result = await pending;
    expect(result.cancelled || Buffer.from(result.rangeData!, "base64").equals(data.subarray(3145728,4194304))).toBeTruthy();
    await phone.send("pause", {on:true});
    await expect(seek(0,2)).rejects.toThrow(/Resume sync/);
    await phone.send("pause", {on:false});
    await check(data.length-1,1);
    await expect(readFile(join(mirror,name))).rejects.toThrow(/ENOENT/);
    const choosing = page.waitForEvent("filechooser");
    await action(page,name,"Upload new version");
    await (await choosing).setFiles({name,mimeType:"application/octet-stream",buffer:Buffer.from("New version")});
    await sync(page);
    await expect.poll(() => current()?.version).not.toBe(file.version);
    await expect(seek(0,2)).rejects.toThrow(/changed/);
  } finally {
    await phone.stop();
    await host.cleanup();
  }
});

test("native text edits merge concurrent document changes and keep a replaced file intact", async ({ page }) => {
  const host = server("FILES");
  const phone = new Desktop(host.data);
  const root = "0".repeat(32);
  const editor = page.getByRole("textbox", { name: "Document text" });
  const item = (path: string) => phone.items.find(i => i.path === path);
  try {
    await host.start(true, assets);
    await register(page, host.setup);
    await button(page, "More upload options").click();
    await choose(page, "Collaborative document");
    await field(page, "Document name").fill("Survey");
    await button(page, "Create document").click();
    await editor.fill("Initial notes");
    await button(page, "Done").click();
    await sync(page);
    await phone.unlock(randomBytes(32).toString("hex"));
    await phone.send("inspect", {drive: host.origin});
    await phone.send("password", {username: "robin", password});
    await openHome(phone);
    await approveMac(phone, page);
    await phone.send("configure", {path:join(host.data, "Offline"),selection:{all:false,exceptions:[]}});
    await expect.poll(() => item("Survey.txt")?.version).toBeTruthy();
    const doc = item("Survey.txt")!;
    const draft = await phone.send("openText", {node:doc.id,version:doc.version});
    expect(draft.text).toBe("Initial notes");
    await open(page, "Survey").click();
    await editor.click();
    await page.keyboard.press("Control+Home");
    await page.keyboard.insertText("New ");
    await expect(editor).toHaveText("New Initial notes");
    await button(page, "Done").click();
    await sync(page);
    await expect.poll(() => item("Survey.txt")?.version).not.toBe(doc.version);
    const save = {node:doc.id,token:draft.token,text:"Initial notes today"};
    await phone.send("saveText", save);
    await expect(phone.send("saveText", save)).rejects.toThrow(/changed/);
    await open(page, "Survey").click();
    await expect(editor).toHaveText("New Initial notes today");
    await button(page, "Done").click();
    const source = join(host.data,"Plans.txt");
    await writeFile(source, "\uFEFFHello\r\n");
    await phone.send("upload",{parent:root,source});
    await expect.poll(() => item("Plans.txt")?.version).toBeTruthy();
    const plans = item("Plans.txt")!;
    const original = await phone.send("openText",{node:plans.id,version:plans.version});
    expect(original.text).toBe("Hello\n");
    await expect(phone.send("saveText",{node:doc.id,token:original.token,text:"Unexpected"})).rejects.toThrow(/changed/);
    await phone.send("saveText",{node:plans.id,token:original.token,text:"Hello world\n"});
    await expect.poll(() => item("Plans.txt")?.version).not.toBe(plans.version);
    const current = item("Plans.txt")!;
    const next = await phone.send("openText",{node:plans.id,version:current.version});
    expect(next.text).toBe("Hello world\n");
    await expect(open(page, "Plans.txt")).toBeVisible();
    await expect(async () => {
      const file = await bytes(page, () => action(page,"Plans.txt","Download"));
      expect(file.data.toString()).toBe("\uFEFFHello world\r\n");
    }).toPass({timeout:20_000});
    const choosing = page.waitForEvent("filechooser");
    await action(page,"Plans.txt","Upload new version");
    await (await choosing).setFiles({name:"Plans.txt",mimeType:"text/plain",buffer:Buffer.from("Web revision")});
    await sync(page);
    await expect.poll(() => item("Plans.txt")?.version).not.toBe(current.version);
    await expect(phone.send("saveText",{node:plans.id,token:next.token,text:"Old edit"})).rejects.toThrow(/changed/);
    const after = await bytes(page, () => action(page,"Plans.txt","Download"));
    expect(after.data.toString()).toBe("Web revision");
  } finally {
    await phone.stop();
    await host.cleanup();
  }
});

test("Finder text saves merge with the rich web document after restart", async ({ page }) => {
  const host = server("FILES");
  let mac = new Desktop(host.data);
  const secret = randomBytes(32).toString("hex");
  const root = "0".repeat(32);
  const editor = page.getByRole("textbox", { name: "Document text" });
  async function finder(query: Record<string, unknown>, file?: string) {
    const reply = await mac.send("finder", { ticket: randomBytes(16).toString("hex"), query, file });
    return reply.finder!;
  }
  try {
    await host.start(true, assets);
    await register(page, host.setup);
    await button(page, "More upload options").click();
    await choose(page, "Collaborative document");
    await field(page, "Document name").fill("Journal");
    await button(page, "Create document").click();
    await expect(editor).toBeEditable();
    await editor.fill("Field 🗂 notes");
    await page.keyboard.press("Control+Home");
    await page.keyboard.press("Control+Shift+ArrowRight");
    await button(page, "Bold").click();
    await expect(editor.locator(".bold")).toContainText("Field");
    await button(page, "Fields and list").click();
    await field(page, "Field name").fill("Owner");
    await field(page, "Field value").fill("Robin");
    await button(page, "Add field").click();
    await field(page, "List item").fill("Draft");
    await button(page, "Add item").click();
    await expect(dialog(page).getByText("Draft", { exact: true })).toBeVisible();
    await button(page, "Done").click();
    await sync(page);

    await mac.unlock(secret);
    await mac.send("inspect", { drive: host.origin });
    await mac.send("password", { username: "robin", password });
    await openHome(mac);
    await approveMac(mac, page);
    await mac.send("configure", { path: join(host.data, "Drive"), selection: all });
    await expect.poll(() => mac.status?.state === "synced" && mac.items.map(i => i.path)).toContain("Journal.txt");
    const offline = join(host.data, "Drive", "Journal.txt");
    expect(await readFile(offline, "utf8")).toBe("Field 🗂 notes");
    const listed = (await finder({ op: "page", parent: root })).items!;
    const entry = listed.find(i => i.name === "Journal.txt")!;
    expect(entry).toMatchObject({ parent: root, folder: false, document: true });
    const file = join(host.data, "Journal.txt");
    const fetch = { op: "fetch", node: entry.id, version: entry.version };
    const received = await finder(fetch, file);
    const raw = await readFile(file);
    expect(received.bytes).toBe(raw.length);
    expect(raw.toString("utf8")).toBe("Field 🗂 notes");
    await mac.stop();

    await open(page, "Journal").click();
    await expect(editor).toHaveText("Field 🗂 notes");
    await editor.click();
    await page.keyboard.press("Control+Home");
    await page.keyboard.insertText("New ");
    await expect(editor).toHaveText("New Field 🗂 notes");
    await button(page, "Done").click();
    await sync(page);

    mac = new Desktop(host.data);
    await mac.unlock(secret);
    await expect.poll(() => mac.status?.state === "synced" &&
      mac.items.some(i => i.id === entry.id && i.version !== entry.version)).toBe(true);
    await writeFile(file, raw.toString("utf8") + " today");
    const saved = await finder({ op: "write", node: entry.id, version: entry.version, metadata: entry.metadata }, file);
    expect(saved.fault).toBeFalsy();
    expect(saved.refetch).toBe(true);
    expect(saved.item?.version).not.toBe(entry.version);
    const destination = join(host.data, "Copy.txt");
    await mac.send("download", { node: entry.id, destination });
    expect(await readFile(destination, "utf8")).toBe("New Field 🗂 notes today");
    await expect.poll(() => readFile(offline, "utf8")).toBe("New Field 🗂 notes today");
    const temporary = join(host.data, "staged.txt");
    await writeFile(temporary, "New Field 🗂 notes today!");
    await rename(temporary, offline);
    await mac.send("changed");
    await open(page, "Journal").click();
    await expect(editor).toHaveText("New Field 🗂 notes today!", { timeout: 30_000 });
    await expect(editor.locator(".bold")).toContainText("Field");
    await button(page, "Fields and list").click();
    await expect(dialog(page).getByText("Robin", { exact: true })).toBeVisible();
    await expect(dialog(page).locator(".data bdi.grow")).toHaveText(["Draft"]);
  } finally {
    await mac.stop();
    await host.cleanup();
  }
});

async function mixedHost(storage?:string) {
  const provider = new Provider();
  const host = new Instance([], {
    ...(storage ? {FSYNC_STORAGE_FILE:storage} : {}),
    FSYNC_ALLOW_PLAINTEXT:"true", FSYNC_HOME_CONFIDENTIALITY:"plaintext",
    FSYNC_PLAINTEXT_LOGIN:"true", FSYNC_LOCAL_LOGIN:"false", FSYNC_OIDC_REGISTRATION:"open",
  });
  try {
    await provider.start();
    provider.configure(host);
    await host.start(true, assets);
    return {host, provider};
  } catch (error) { await host.cleanup(); await provider.close(); throw error; }
}

async function readableMac(app: Desktop, key: string, host: Instance, system: Page, folder = "Drive") {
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

test("a readable Mac can start with OIDC, confirm a recovery file and create its own vault", async ({ page }) => {
  const {host,provider} = await mixedHost();
  const mac = new Desktop(host.data);
  try {
    await readableMac(mac, randomBytes(32).toString("hex"), host, page);
    const unlock = await mac.send("unlockSpaces");
    const key = unlock.backup?.split("-");
    expect(key?.length).toBe(16);
    expect(JSON.stringify(mac.status).includes("FSMK1")).toBe(false);
    expect(unlock.groups?.length).toBe(2);
    expect(unlock.groups!.every(n => n >= 2 && n <= 16)).toBe(true);
    await expect(mac.send("confirmBackup", {answers:unlock.groups!.map(g=>[g,"?"])})).rejects.toThrow();
    expect(mac.status?.storage?.plaintextOnly).toBe(true);
    const challenge = await mac.send("unlockSpaces");
    await mac.send("confirmBackup", {answers:challenge.groups!.map(g=>[g,key![g-1]])});
    expect(mac.status?.storage?.plaintextOnly).toBe(false);
    await mac.send("createSpace", {name:"Vault", confidentiality:"e2ee"});
    await mac.send("createSpace", {name:"Family", confidentiality:"plaintext"});
    for (const [name,mode] of [["Vault","e2ee"], ["Family","plaintext"]]) {
      await expect.poll(() => mac.items.find(i => i.path===name && i.spaceRoot)?.confidentiality).toBe(mode);
    }
  } finally { await mac.stop(); await host.cleanup(); await provider.close(); }
});

test("a fresh Mac opens only the readable home until vault approval, then browses the vault in Finder", async ({ page,browser }) => {
  const {host,provider} = await mixedHost();
  const system = await browser.newPage();
  const key = randomBytes(32).toString("hex");
  let mac = new Desktop(host.data);
  const root = "0".repeat(32);
  async function finder(query: Record<string, unknown>, file?: string) {
    const reply = await mac.send("finder", { ticket:randomBytes(16).toString("hex"), query, file });
    expect(reply.finder?.fault).toBeUndefined();
    return reply.finder!;
  }
  try {
    await page.goto(host.origin);
    await button(page, "Continue with Northwind").click();
    await button(page, "Open server-readable drive").click();
    await add(page, "Welcome.txt", "Visible before vault approval");
    await sync(page);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await button(page, "New space").click();
    await field(page, "Space name").fill("Vault");
    await dialog(page).locator("input[value=e2ee]").check();
    await button(page, "Create encrypted space").click();
    await expect(page.getByRole("heading", {name:"Vault",exact:true})).toBeVisible();
    await add(page, "Private.txt", "My private note");
    await sync(page);

    await readableMac(mac, key, host, system);
    const path = join(host.data, "Drive", "Welcome.txt");
    await expect.poll(() => readFile(path,"utf8").catch(() => "")).toBe("Visible before vault approval");
    expect(mac.items.map(i=>i.path)).toEqual(["Welcome.txt"]);
    expect((await finder({op:"page",parent:root})).items!.map(i=>i.name)).toEqual(["Welcome.txt"]);
    await expect(mac.send("createSpace",{name:"Second",confidentiality:"e2ee"})).rejects.toThrow();
    await mac.send("unlockSpaces");
    await mac.send("cancelUnlock");
    expect(mac.status?.storage?.plaintextOnly).toBe(true);
    expect(mac.items.map(i=>i.path)).toEqual(["Welcome.txt"]);

    const unlock = await mac.send("unlockSpaces");
    await button(page,"Devices").click();
    const approval = dialog(page).locator(".pair-values strong");
    await expect(approval).toHaveCount(2);
    expect(unlock.code === await approval.nth(0).innerText() && unlock.fingerprint === await approval.nth(1).innerText()).toBe(true);
    await field(page, "Both values match my other device").check();
    await button(page, "Approve device").click();
    await button(page, "Close").click();
    await expect.poll(() => mac.status?.storage?.plaintextOnly).toBe(false);
    await expect.poll(() => mac.items.find(i=>i.path==="Vault/Private.txt")?.confidentiality).toBe("e2ee");
    const vault = mac.items.find(i=>i.spaceRoot)!;
    const folder = (await finder({op:"page",parent:root})).items!.find(i=>i.id===vault.id)!;
    expect(folder).toMatchObject({name:"Vault",folder:true,shareRoot:true});
    const file = (await finder({op:"page",parent:folder.id})).items!.find(i=>i.name==="Private.txt")!;
    const dest = join(host.data,"Fetched.txt");
    await finder({op:"fetch",node:file.id,version:file.version},dest);
    expect(await readFile(dest,"utf8")).toBe("My private note");
    await writeFile(dest,"Edited in Finder");
    await finder({op:"write",node:file.id,metadata:file.metadata,version:file.version},dest);
    await expect.poll(() => mac.status?.state).toBe("synced");
    await sync(page);
    const downloaded = await bytes(page, () => action(page,"Private.txt","Download"));
    expect(downloaded.data.toString()).toBe("Edited in Finder");
    const version = mac.items.find(i=>i.id===file.id)?.version;
    const destination = {node:file.id,version,parent:root,name:"Shared copy.txt"};
    await expect(mac.send("copyEntry", {...destination,confidentiality:"e2ee"})).rejects.toThrow();
    await mac.send("copyEntry", {...destination,confidentiality:"plaintext"});
    await expect.poll(() => readFile(join(host.data,"Drive","Shared copy.txt"),"utf8").catch(()=>"")).toBe("Edited in Finder");
    await expect.poll(() => mac.status?.state).toBe("synced");
    await button(page,"My drive").first().click();
    await sync(page);
    await expect(open(page,"Shared copy.txt")).toBeVisible();
    await newFolder(page,"Vault");
    await sync(page);
    await expect.poll(() => mac.items.find(i=>i.id===vault.id)?.path).toBe("Vault (space)");
    expect(mac.items.some(i=>i.path==="Vault" && !i.spaceRoot)).toBe(true);
    await mac.stop();
    await host.stop();
    mac = new Desktop(host.data);
    await mac.unlock(key);
    await expect.poll(() => mac.items.find(i=>i.id===file.id)?.path).toBe("Vault (space)/Private.txt");
    expect(mac.status?.storage).toMatchObject({plaintextOnly:false,confidentiality:"plaintext"});
  } finally { await mac.stop(); await system.close(); await host.cleanup(); await provider.close(); }
});

for (const adopt of [false, true]) test("Mac external files · "+(adopt ? "review existing tree" : "enable publishing"), async ({page}) => {
  test.skip(process.platform!=="linux", "The disposable local publisher needs Linux");
  test.setTimeout(150_000);
  const temp=await mkdtemp(join(tmpdir(),"drive-desktop-native-"));
  const pool=join(temp,"pool"), source=join(temp,"archive"), config=join(temp,"storage.toml");
  const original='[defaults]\nplaintext={pool="studio",layout="native"}\n'+
    'e2ee={pool="studio",layout="native"}\n[pools.studio]\ndriver="filesystem"\nmount="local"\nroot='+JSON.stringify(pool)+'\n';
  try {
    await mkdir(pool);
    await writeFile(config,original);
    const {host,provider}=await mixedHost(config);
    const key=randomBytes(32).toString("hex");
    let mac=new Desktop(host.data);
    const node="0".repeat(32);
    const status=async(root=node)=>(await mac.send("storageStatus",{node:root})).publication;
    try {
      await readableMac(mac,key,host,page);
      const {account,space}=mac.status!;
      expect(account).toMatch(/^[0-9a-f]{64}$/);
      expect(space).toMatch(/^[0-9a-f]{32}$/);
      // The account's first device already holds its primary identity.
      // A fresh OIDC login on a second device cannot authorize a writer.
      expect(await status()).toMatchObject({space_id:space, layout:"native", state:"awaiting_approval", can_activate:true});
      const ceremony=await mac.send("unlockSpaces");
      const groups=ceremony.backup!.split("-");
      await mac.send("confirmBackup",{answers:ceremony.groups!.map(i=>[i,groups[i-1]])});
      await expect.poll(async()=> (await status())?.can_activate).toBe(true);
      await expect(mac.send("enableNative",{node:"1".repeat(32),space})).rejects.toThrow();
      await expect(mac.send("enableNative",{node,space:"1".repeat(32)})).rejects.toThrow();
      if (!adopt) {
        const device=join(host.data,"second");
        await mkdir(device);
        const fresh=new Desktop(device);
        try {
          await readableMac(fresh,randomBytes(32).toString("hex"),host,page,"Second Drive");
          const view=(await fresh.send("storageStatus",{node})).publication;
          expect(view).toMatchObject({space_id:space, state:"awaiting_approval",can_activate:false});
          await expect(fresh.send("enableNative",{node,space})).rejects.toThrow();
        } finally { await fresh.stop(); }
      }
      const external=adopt ? source : join(pool,"spaces",space!,"files");
      const local=join(host.data,"Drive");
      let plan:Reply["plan"];
      if (adopt) {
        await mkdir(join(source,"Reports"),{recursive:true});
        const file=join(source,"Reports","May.txt");
        await writeFile(file,"Hello");
        await mac.stop();
        await host.stop();
        await writeFile(config,original+'[imports.'+space+']\nowner="'+account+'"\npool="studio"\nname="Studio archive"\nroot='+JSON.stringify(source)+'\n');
        await host.start(false,assets);
        mac=new Desktop(host.data);
        await mac.unlock(key);
        await expect.poll(async()=> (await status())?.import).toBe("Studio archive");
        await expect(mac.send("enableNative",{node,space})).rejects.toThrow();
        const stale=(await mac.send("reviewNative",{node,space})).plan!;
        expect(stale).toMatchObject({name:"Studio archive",space_id:space,files:1,folders:1,bytes:5});
        expect(JSON.stringify(stale)).not.toContain(temp);
        await writeFile(file,"Changed");
        await expect(mac.send("enableNative",{node,space,plan:stale})).rejects.toThrow();
        expect((await status())?.can_activate).toBe(true);
        plan=(await mac.send("reviewNative",{node,space})).plan;
        expect(plan?.bytes).toBe(7);
      }
      await expect.poll(()=>mac.status?.state).toBe("synced");
      const approved=await mac.send("enableNative",{node,space,plan});
      expect(approved.publication?.can_activate).toBe(false);
      const read=(path:string)=>readFile(path,"utf8").catch(()=>"");
      if (adopt) {
        await expect.poll(()=>read(join(local,"Reports","May.txt")),{timeout:40_000}).toBe("Changed");
      }
      await writeFile(join(local,"Script.txt"),"written on Mac");
      await mac.send("changed");
      await expect.poll(()=>read(join(external,"Script.txt")),{timeout:40_000}).toBe("written on Mac");
      await writeFile(join(external,"Script.txt"),"written in the archive");
      await expect.poll(()=>read(join(local,"Script.txt")),{timeout:40_000}).toBe("written in the archive");
      await expect.poll(async()=> (await status())?.state,{timeout:30_000}).toBe("published");
      const done=(await status())!;
      expect(done.published).toBe(done.head);
      await mac.send("createSpace",{name:"Vault",confidentiality:"e2ee"});
      await expect.poll(()=>mac.items.some(i=>i.spaceRoot && i.path==="Vault")).toBe(true);
      const vault=mac.items.find(i=>i.spaceRoot && i.path==="Vault")!;
      const protectedSpace=(await status(vault.id))!;
      expect(protectedSpace).toMatchObject({confidentiality:"e2ee",layout:"native",can_activate:false});
      expect(protectedSpace.space_id).not.toBe(space);
      await expect(mac.send("enableNative",{node:vault.id,space})).rejects.toThrow();
      const input=join(host.data,"Secret.txt");
      await writeFile(input,"private to the vault");
      await mac.send("upload",{parent:vault.id,source:input});
      const opaque=join(pool,"spaces",protectedSpace.space_id,"files");
      await expect.poll(()=>readdir(opaque).catch(()=>[]),{timeout:30_000}).toHaveLength(1);
      const [name]=await readdir(opaque);
      expect(name.endsWith(".fsync")).toBe(true);
      expect(name).not.toContain("Secret");
      expect((await readFile(join(opaque,name))).includes("private to the vault")).toBe(false);
      expect(await readdir(external)).not.toContain("Secret.txt");
      await mac.send("pause",{on:true});
      await expect(mac.send("storageStatus",{node})).rejects.toThrow();
      await expect(mac.send("enableNative",{node,space})).rejects.toThrow();
    } finally { await mac.stop(); await host.cleanup(); await provider.close(); }
  } finally { await rm(temp,{recursive:true,force:true}); }
});
