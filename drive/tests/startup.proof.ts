import { get } from "node:http";
import { brotliDecompressSync, gunzipSync } from "node:zlib";
import type { Browser, Page, Response } from "@playwright/test";
import { inspectWorker, Instance, test, expect, credentials, finishSetup } from "./fixtures";
import { action, add, button, bytes, field, open, signOut, sync } from "./actions";

// Opt in with playwright.startup.ts. Avoid routes and request interception,
// which disable Chromium's HTTP cache. Record only public static assets.
const runs = 5;
const file = "Field notes.txt";
const body = "Offline startup check";
const phases = ["setup", "recover", "warm", "cleared"] as const;
type Phase = typeof phases[number];
type Asset = { path: string; stage: string; coding: string; raw: number; wire: number; immutable: boolean };
type Variants = { identity: number; br?: number; gzip?: number };

function instrument({ hash, target }: { hash: string; target: string }) {
  // Expose the setup fragment to the real app without putting it in a
  // navigation log. This script only runs in the disposable setup page.
  if (hash) history.replaceState(null, "", hash);
  performance.setResourceTimingBufferSize(1000);
  const mark = (name: string) => {
    if (!performance.getEntriesByName(name).length) performance.mark(name);
  };
  document.addEventListener("submit", event => {
    if (event.target instanceof HTMLFormElement) mark(event.target.querySelector("#password") ? "submit" : "confirm");
  }, true);
  // Timestamp the rendered controls inside the page. Playwright polling,
  // entering credentials and saving the recovery key are not startup work.
  function frame() {
    if (document.querySelector("#password")?.getClientRects().length) mark("form");
    const title = document.querySelector("h1")?.textContent;
    if (title === "Save your recovery key" || title === "Unlock this browser") mark("challenge");
    if (document.querySelector('[aria-label="More upload options"]:enabled')?.getClientRects().length &&
        (hash || document.querySelector('[aria-label="Open ' + target + '"]')?.getClientRects().length)) {
      mark("files");
      return;
    }
    requestAnimationFrame(frame);
  }
  requestAnimationFrame(frame);
}

// Resource timing has a separate clock origin and buffer in the dedicated
// worker. transferSize distinguishes a cache hit but includes nominal headers.
// encodedBodySize gives the actual compressed payload size on a network hit.
function resources() {
  return [...performance.getEntriesByType("navigation"), ...performance.getEntriesByType("resource")]
    .map(entry => entry as PerformanceResourceTiming)
    .map(e => ({
      path: new URL(e.name).pathname, start: performance.timeOrigin + e.startTime,
      raw: e.decodedBodySize, wire: e.transferSize ? e.encodedBodySize : 0,
    }))
    .filter(e => e.path === "/" || e.path.startsWith("/assets/") || e.path === "/v1/identity/config");
}

async function visit(page: Page, site: Instance, phase: Phase, recovery = "") {
  const setup = phase === "setup";
  const headers = new Map<string, {coding: string; immutable: boolean}>();
  function observed(response: Response) {
    const { origin, pathname } = new URL(response.url());
    if (origin !== site.origin || (pathname !== "/" && !/^\/assets\/[\w.-]+$/.test(pathname))) return;
    const h = response.headers();
    headers.set(pathname, {
      coding: h["content-encoding"] || "identity",
      immutable: h["cache-control"]?.includes("immutable") ?? false,
    });
  }
  page.context().on("response", observed);
  try {
    await page.addInitScript(instrument, { hash: setup ? new URL(site.setup).hash : "", target: file });
    await inspectWorker(page);
    await page.goto(site.origin, { waitUntil: "commit" });
    const until = (name: string) => page.waitForFunction(
      m => performance.getEntriesByName(m).length > 0, name, { timeout: 30_000 },
    );
    await until("form");
    await credentials(page, "startup", setup);
    if (setup || phase === "recover") await until("challenge");
    if (setup) recovery = await finishSetup(page);
    if (phase === "recover") {
      await button(page, "Use recovery key").click();
      await field(page, "Recovery key").fill(recovery);
      await button(page, "Recover access").click();
    }
    await until("files");
    await expect(button(page, "Upload")).toBeEnabled();
  } catch {
    // Playwright action errors can include filled values. Never rethrow them.
    throw new Error("Drive did not reach the writable file view during " + phase);
  } finally {
    page.context().off("response", observed);
  }

  const [worker] = page.workers();
  const [shell, engine, marks] = await Promise.all([
    page.evaluate(resources), worker.evaluate(resources),
    page.evaluate(() => ({
      origin: performance.timeOrigin,
      ...Object.fromEntries(["form", "submit", "challenge", "confirm", "files", "first-contentful-paint"]
        .map(name => [name, performance.getEntriesByName(name)[0]?.startTime ?? 0])),
    }) as Record<string, number>),
  ]);
  const submitted = marks.origin + marks.submit;
  const config = engine.find(e => e.path === "/v1/identity/config" && e.start >= submitted);
  if (!config || !marks.submit || !marks["first-contentful-paint"]) throw new Error("Missing browser timings");
  const assets = new Map<string, Asset>();
  for (const entry of [...shell, ...engine]) {
    if (entry.path === "/v1/identity/config" || entry.start > marks.origin + marks.files) continue;
    const h = headers.get(entry.path);
    if (!h || !entry.raw) throw new Error("Missing public asset sizes");
    // The logo can be used several times, including as a favicon.
    const asset = assets.get(entry.path) ?? {
      ...h, path: entry.path, stage: entry.start >= submitted ? "auth" : "form", raw: entry.raw, wire: 0,
    };
    asset.wire += entry.wire;
    assets.set(entry.path, asset);
  }
  const script = assets.get(new URL(worker.url()).pathname);
  const wasm = [...assets.values()].find(a => a.path.endsWith(".wasm"));
  if (script?.stage !== "auth" || wasm?.stage !== "auth") throw new Error("Expected deferred worker and Wasm");
  if (phase !== "warm" && (!script.wire || !wasm.wire)) throw new Error("Cold worker assets missing");
  // The worker repeats the configuration check after it awaits
  // Wasm initialization. This interval is already included in auth.
  const boot = config.start - submitted;
  const auth = (marks.challenge || marks.files) - marks.submit;
  const unlock = marks.confirm ? marks.files - marks.confirm : 0;
  if (boot < 0 || boot > auth || (!!marks.challenge !== !!marks.confirm)) throw new Error("Invalid phase order");
  const metrics = {
    fcp: marks["first-contentful-paint"], form: marks.form, boot, auth, unlock,
    active: marks.form + auth + unlock, wall: marks.files,
    wire: [...assets.values()].reduce((sum, a) => sum + a.wire, 0),
  };
  return { recovery, result: { phase, metrics, assets } };
}
type Measurement = Awaited<ReturnType<typeof visit>>["result"];

// Node's HTTP client preserves compressed bytes. Run probes after timing and
// against the exact host under test, including when the assets are embedded.
function fetchBody(url: string, coding: string) {
  return new Promise<{ coding: string; data: Buffer }>((resolve, reject) => {
    get(url, { headers: { "Accept-Encoding": coding } }, response => {
      const parts: Buffer[] = [];
      response.on("data", part => parts.push(part));
      response.on("error", reject);
      response.on("end", () => {
        if (response.statusCode !== 200) return reject(new Error("Static asset probe failed"));
        resolve({ coding: response.headers["content-encoding"] || "identity", data: Buffer.concat(parts) });
      });
    }).on("error", reject);
  });
}

async function probe(origin: string, path: string): Promise<Variants> {
  const raw = await fetchBody(origin + path, "identity");
  expect(raw.coding).toBe("identity");
  const variants: Variants = { identity: raw.data.length };
  for (const coding of ["br", "gzip"] as const) {
    const result = await fetchBody(origin + path, coding);
    if (result.coding === "identity") {
      expect(result.data.equals(raw.data)).toBe(true);
      continue;
    }
    expect(result.coding).toBe(coding);
    const decoded = coding === "br" ? brotliDecompressSync(result.data) : gunzipSync(result.data);
    expect(decoded.equals(raw.data)).toBe(true);
    variants[coding] = result.data.length;
  }
  return variants;
}

async function sample(browser: Browser, variants: Map<string, Variants>) {
  const site = new Instance();
  const viewport = { width: 1440, height: 920 };
  const owner = await browser.newContext({ viewport });
  const other = await browser.newContext({ viewport });
  try {
    await site.start();
    const first = await owner.newPage();
    const { recovery, result } = await visit(first, site, "setup");
    const samples = [result];
    await add(first, file, body);
    await sync(first);
    await first.close();

    for (const phase of ["recover", "warm", "cleared"] as const) {
      const page = await other.newPage();
      if (phase === "cleared") {
        const cdp = await other.newCDPSession(page);
        await cdp.send("Network.clearBrowserCache");
        await cdp.detach();
      }
      samples.push((await visit(page, site, phase, recovery)).result);
      if (phase === "recover") await action(page, file, "Make available offline");
      await expect(open(page, file).locator('[aria-label="Available offline"]')).toBeVisible();
      if (phase === "cleared") {
        await other.setOffline(true);
        const received = await bytes(page, () => action(page, file, "Download"));
        expect(received.data.equals(Buffer.from(body))).toBe(true);
      } else await signOut(page);
      await page.close();
    }

    for (const { assets } of samples) {
      for (const asset of assets.values()) {
        const sizes = variants.get(asset.path) ?? await probe(site.origin, asset.path);
        variants.set(asset.path, sizes);
        expect(asset.raw).toBe(sizes.identity);
        if (asset.wire) expect(asset.wire).toBe(sizes[asset.coding as keyof Variants]);
      }
    }
    return samples;
  } finally {
    await Promise.all([owner.close(), other.close(), site.cleanup()]);
  }
}

function median(values: number[]) {
  return values.sort((a, b) => a - b)[Math.floor(values.length / 2)];
}

function report(data: Measurement[], variants: Map<string, Variants>, version: string) {
  const group = (phase: Phase) => data.filter(d => d.phase === phase);
  const line = (label: string, width: number, items: (string | number)[]) =>
    label.padEnd(width) + items.map(value => String(value).padStart(10)).join("");
  const lines = [
    "", "Drive startup   /   Chromium " + version + "   /   " +
      (process.env.DRIVE_TEST_BUNDLE === "1" ? "embedded assets" : "--web dist"),
    runs + " independent trials   /   median ms and static body bytes",
    line("Profile", 12, ["FCP", "Form", "Worker", "Auth", "Unlock", "Active", "Wall", "Wire B"]),
  ];
  for (const phase of phases) {
    const columns = ["fcp", "form", "boot", "auth", "unlock", "active", "wall", "wire"] as const;
    const row = columns.map(column => {
      const value = median(group(phase).map(r => r.metrics[column]));
      return column === "wire" ? value : value.toFixed(1);
    });
    lines.push(line(phase, 12, row));
  }
  lines.push("Auth includes worker startup. Active skips typing and key handling delays.", "",
    "Static bodies in bytes   /   Cold and Warm use the browser's negotiated encoding",
    line("Asset".padEnd(41) + "Stage  Code", 52, ["Raw", "Brotli", "Gzip", "Cold", "Warm"]));
  const cold = group("recover");
  const warm = group("warm");
  const assets = [...cold[0].assets.values()];
  const form = [0, 0, 0, 0, 0];
  const auth = [0, 0, 0, 0, 0];
  for (const asset of assets) {
    const path = asset.path;
    const sizes = variants.get(path)!;
    const wire = (rows: Measurement[]) => median(rows.map(r => r.assets.get(path)?.wire ?? 0));
    const row = [sizes.identity, sizes.br, sizes.gzip, wire(cold), wire(warm)];
    const totals = asset.stage === "form" ? form : auth;
    row.forEach((n, i) => totals[i] += n ?? sizes.identity);
    const name = path === "/" ? "index.html" : path.slice("/assets/".length);
    const label = name.padEnd(41) + asset.stage.padEnd(7) + (asset.coding === "identity" ? "id" : asset.coding);
    lines.push(line(label, 52, row.map(n => n ?? "-")));
  }
  lines.push(line("Before submit", 52, form), line("After submit", 52, auth),
    line("Total with identity fallback", 52, form.map((n, i) => n + auth[i])),
    assets.filter(a => a.immutable).length + " assets marked immutable. Offline download verified in every trial.");
  console.log(lines.join("\n"));
}

test("cold setup, first file, returning sign-in and offline download", async ({ browser, browserName }) => {
  if (browserName !== "chromium") throw new Error("Run the startup proof with Chromium");
  const data: Measurement[] = [];
  const variants = new Map<string, Variants>();
  for (let i = 0; i < runs; i++) {
    for (const result of await sample(browser, variants)) {
      // A concurrent rebuild must not silently mix different asset sets.
      const previous = data.find(item => item.phase === result.phase);
      if (previous) expect([...result.assets.keys()].sort()).toEqual([...previous.assets.keys()].sort());
      data.push(result);
    }
  }
  report(data, variants, browser.version());
});
