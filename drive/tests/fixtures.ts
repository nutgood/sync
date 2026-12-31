import { recoveryFile } from "../src/recovery";
import { errors, expect, test as base, type BrowserContext, type Page } from "@playwright/test";
import { execFile, execFileSync, spawn, type ChildProcess } from "node:child_process";
import { promisify } from "node:util";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { createInterface } from "node:readline";
import { resolve } from "node:path";
import { tmpdir } from "node:os";
import { randomUUID } from "node:crypto";

const bin = resolve(process.env.DRIVE_BIN || "../target/release/drive");

export function prepareNativeSource(root: string) {
  execFileSync(bin, ["prepare-native-source", "--mount", "local", root], { stdio: "pipe" });
}
const web = resolve("dist");
// Run the same browser flows with a readable home and ordinary device
// enrollment. Tests of the optional OIDC-only flow set their policy explicitly.
const profile = process.env.FSYNC_TEST_PROFILE ?? "e2ee";
if (profile !== "e2ee" && profile !== "plaintext") throw new Error("Unknown FSYNC_TEST_PROFILE");
export const readableHome = profile === "plaintext";
const configured = new WeakSet<Page>();
export async function acknowledgeStorage(page: Page) {
  if (!readableHome || configured.has(page)) return;
  configured.add(page);
  const open = page.getByRole("button", {name:"Open server-readable drive", exact:true});
  await page.addLocatorHandler(open, async () => {
    await expect(page.getByText("server-readable space", {exact:true})).toBeVisible();
    await open.click();
  });
}
export const password = randomUUID();

export class Instance {
  readonly data: string;
  private server?: ChildProcess;
  origin = "";
  setup = "";
  diagnostics = "";
  constructor(private extra: string[] = [], public environment: NodeJS.ProcessEnv = {}, root = tmpdir()) {
    this.data = mkdtempSync(resolve(root, "drive-test-"));
  }

  private env() {
    // Tests that spawn servers must never inherit a deployment database,
    // identity provider, administrator credential or public origin.
    const env = Object.fromEntries(Object.entries(process.env)
      .filter(([key]) => !/^(DRIVE_|FSYNC_)/.test(key)));
    if (this.environment.FSYNC_DATABASE_URL_FILE && process.env.DRIVE_TEST_DATABASE_CA_FILE) {
      env.FSYNC_DATABASE_CA_FILE=process.env.DRIVE_TEST_DATABASE_CA_FILE;
    }
    if (readableHome) {
      env.FSYNC_ALLOW_PLAINTEXT = "true";
      env.FSYNC_HOME_CONFIDENTIALITY = "plaintext";
    }
    return { ...env, ...this.environment };
  }

  migratePostgres() {
    execFileSync(bin, ["--data", this.data, "migrate-postgres"], { env: this.env(), stdio: "pipe" });
  }

  async start(expectSetup = !this.origin, webRoot = web) {
    // Exercise the standalone executable away from the repository. Upgrade
    // tests explicitly override its UI with a partial release.
    const bundled = process.env.DRIVE_TEST_BUNDLE === "1";
    const assets = bundled && webRoot === web ? [] : ["--web", webRoot];
    const child = spawn(bin, [...assets, "--data", this.data, "--listen", this.origin ? new URL(this.origin).host : "127.0.0.1:0", ...this.extra],
      { cwd:bundled ? this.data : undefined, stdio: ["ignore", "pipe", "pipe"],
        env: this.env() });
    this.server = child;
    this.diagnostics = "";
    this.setup = "";
    child.stderr.on("data", chunk => { this.diagnostics += String(chunk); });
    await new Promise<void>((done, fail) => {
      child.once("error", fail);
      // Wait for stderr to drain before classifying a startup bind failure.
      child.once("close", code => fail(new Error("Drive exited (" + code + ") " + this.diagnostics.slice(-1000))));
      const lines = createInterface({ input: child.stdout });
      lines.on("line", line => {
        if (line.startsWith("Drive is listening at ") || line.startsWith("Sync API is listening at ")) {
          this.origin = new URL(line.split(" ").at(-1)!).origin;
          if (!expectSetup) done();
        }
        if (line.includes("/#setup=")) { this.setup = line; done(); }
      });
    });
  }
  invite() {
    return execFileSync(bin, ["--data", this.data, "invite"], {
      encoding: "utf-8", env: this.env(),
    }).trim();
  }
  async verifyNativeRestore(space: string) {
    if (this.server || !this.environment.FSYNC_STORAGE_FILE) throw Error("Stop the test server first");
    const {stdout} = await promisify(execFile)(bin, ["--data", this.data, "verify-native-restore", "--space", space], {
      encoding: "utf-8", env: this.env(), timeout: 60_000,
    });
    return JSON.parse(stdout);
  }
  async stop(signal: "SIGTERM" | "SIGKILL" = "SIGTERM") {
    if (this.server && this.server.exitCode === null && this.server.signalCode === null) {
      const exit = once(this.server, "exit");
      this.server.kill(signal);
      const timer = setTimeout(() => this.server?.kill("SIGKILL"), 5000);
      await exit;
      clearTimeout(timer);
    }
    this.server = undefined;
  }
  async cleanup() {
    await this.stop();
    rmSync(this.data, { recursive: true, force: true });
  }
}

export const test = base.extend<{ drive: Instance }>({
  drive: async ({}, use) => {
    const site = new Instance();
    try { await site.start(); await use(site); }
    finally { await site.cleanup(); }
  },
});
export { expect };

// Playwright's request routing, offline emulation and page.workers() do
// not consistently cover SharedWorker traffic. Only fault injection and
// instrumentation tests select the dedicated-worker compatibility path.
// tabs.spec.ts exercises real shared sessions, including a host outage.
export async function inspectWorker(page:Page) {
  await page.addInitScript(()=>Object.defineProperty(window,"SharedWorker",{value:undefined,configurable:true}));
}

export function diagnose(page: Page) {
  page.on("pageerror", err => console.error("Browser error", err.message));
  page.on("console", msg => {
    if (msg.type() === "error" && !msg.text().startsWith("Failed to load resource")) console.error(msg.text());
  });
}

export async function credentials(page: Page, username: string, setup: boolean, label = "") {
  await acknowledgeStorage(page);
  await page.getByLabel("Username", { exact: true }).fill(username);
  await page.getByLabel("Password", { exact: true }).fill(password);
  if (label) {
    await page.getByText("Name this browser").click();
    await page.getByLabel("Device name").fill(label);
  }
  await page.getByRole("button", { name: setup ? "Create account" : "Sign in", exact: true }).click();
}

// Only these local HTML pages are safe to request twice. Setup codes
// and share secrets are fragments. Neither is sent with the request.
export function openSetup(page: Page, url: string) {
  const local = /^http:\/\/127\.0\.0\.1:\d+(?:\/#setup=.+)?$/.test(url);
  return openInitialPage(page, url, local ? "setup" : undefined);
}

export function openLink(page: Page, url: string) {
  const local = /^http:\/\/127\.0\.0\.1:\d+\/link\/[0-9a-f]{32}(?:#[A-Za-z0-9_-]{43})?$/.test(url);
  return openInitialPage(page, url, local ? "share link" : undefined);
}

export function openAdmin(page: Page, origin: string, section?: "users") {
  const local = /^http:\/\/127\.0\.0\.1:\d+$/.test(origin);
  const url = origin + (section === "users" ? "/admin/#users" : "/admin/");
  return openInitialPage(page, url, local ? "admin" : undefined);
}

// The module test server returns an empty HTML document here. The test
// imports its scripts only after this navigation finishes.
export function openModulePage(page: Page, origin: string) {
  const url = origin + "blank";
  const local = /^http:\/\/127\.0\.0\.1:\d+\/blank$/.test(url);
  return openInitialPage(page, url, local ? "module" : undefined);
}

// With Cross-Origin-Opener-Policy: same-origin, Playwright WebKit on
// Linux can stay on about:blank after the server sends the first page.
// We cannot distinguish that stall from a slow server, so report it.
// Only repeat the initial local GET before the browser sees a response.
// Never repeat a sign-in, an API request or a transfer.
async function openInitialPage(page: Page, url: string, local?: "setup" | "share link" | "admin" | "module") {
  if (!local || process.platform !== "linux" || page.context().browser()?.browserType().name() !== "webkit"
    || page.url() !== "about:blank") {
    await page.goto(url);
    return;
  }
  let responded = false;
  const response = () => { responded = true; };
  page.on("response", response);
  try {
    await page.goto(url, { waitUntil: "commit", timeout: 15_000 });
  } catch (err) {
    if (!(err instanceof errors.TimeoutError) || responded || page.url() !== "about:blank") throw err;
    console.warn("WebKit stayed on a blank page. Reopening the local " + local + " page once.");
    await page.goto(url);
    return;
  } finally {
    page.off("response", response);
  }
  await page.waitForLoadState("load");
}

export async function register(page: Page, url: string, username = "robin") {
  await openSetup(page, url);
  if (process.env.DRIVE_SCREENSHOTS && username === "robin") {
    await page.locator(".auth-art img").evaluate(el => (el as HTMLImageElement).decode());
    await page.screenshot({path: process.env.DRIVE_SCREENSHOTS + "/setup.png"});
  }
  await credentials(page, username, true, "Home");
  return finishSetup(page);
}

export async function finishSetup(page: Page, unlockSpaces = false) {
  if (!unlockSpaces) await acknowledgeStorage(page);
  const backup = page.getByRole("heading", {name:"Save your recovery key"});
  const problem = page.getByRole("alert").or(page.getByRole("heading",{name:"Drive couldn’t start"}));
  await expect(backup.or(problem)).toBeVisible();
  if (!await backup.isVisible()) throw new Error("Drive registration failed. " + await problem.innerText());
  const downloading = page.waitForEvent("download");
  await page.getByRole("button", { name: "Save key", exact: true }).click();
  const download = await downloading;
  const chunks: Buffer[] = [];
  try {
    for await (const chunk of await download.createReadStream()) chunks.push(chunk);
  } finally { await download.delete(); }
  const saved = Buffer.concat(chunks).toString("utf8").trim();
  const key = saved.split(/\r?\n/, 1)[0];
  expect(saved === recoveryFile(key).trim()).toBe(true);
  const groups = key.split("-");
  // Keep the recovery key out of assertion failures and reports.
  expect(groups[0] === "FSMK1" && groups.length === 16 && groups.slice(1).every(g => g.length === 4)).toBe(true);
  const lines = saved.split(/\r?\n/);
  const shown = await page.locator(".key-grid span").evaluateAll(cards => cards.map(card =>
    [card.querySelector("small")?.textContent, card.querySelector("code")?.textContent]));
  expect(shown.length === 16 && groups.every((v, i) =>
    lines.includes("Group " + String(i + 1).padEnd(2) + "  " + v) &&
    shown[i][0] === "Group " + (i + 1) && shown[i][1] === v)).toBe(true);
  await page.getByRole("button", { name: "I saved my key" }).click();
  for (const label of await page.locator(".answer-row label").all()) {
    const n = Number((await label.innerText()).split(" ").at(-1));
    expect(n >= 2 && n <= 16).toBe(true);
    await label.locator("input").fill(groups[n - 1]);
  }
  if (unlockSpaces) {
    await page.getByRole("button", { name: "Finish setup", exact: true }).click();
    await expect(page.locator(".key-grid")).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Unlock encrypted spaces", exact: true })).toHaveCount(0);
    return key;
  }
  await page.getByRole("button", { name: "Open my drive" }).click();
  const home = page.getByRole("heading", { name: "My drive", exact: true });
  await expect(home.or(problem).first()).toBeVisible();
  if (!await home.isVisible()) throw new Error("Opening the new drive failed. " + await problem.first().innerText());
  // The shell renders before the root lookup finishes. A real user can start
  // an upload only once the writable folder controls are available.
  await expect(page.getByRole("button", { name: "Upload", exact: true })).toBeEnabled();
  if (readableHome) await expect(page.locator(".privacy.readable").first()).toBeVisible();
  return key;
}

// Exercise session expiration against the real host without a long wall-clock wait.
export async function shortLogin(context: BrowserContext) {
  let usableUntil = 0;
  let logins = 0;
  await context.route("**/v1/identity/login", async route => {
    logins++;
    const response = await route.fetch();
    // Shorten only the lifetime reported to the worker. It reserves 5s of
    // clock skew, so the first login is usable for about four seconds.
    const json = { ...await response.json(), lifetime: 9000 };
    await route.fulfill({response,json});
    usableUntil = Date.now() + 4500;
  });
  return {
    count: () => logins,
    waitForExpiry: () => expect.poll(() => usableUntil > 0 && Date.now() > usableUntil).toBe(true),
  };
}
