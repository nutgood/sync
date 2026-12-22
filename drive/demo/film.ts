/**
 * Record actual browser surfaces. All write actions use the same controls as
 * the integration tests. No demo endpoints, production accounts or live data.
 */
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { performance } from "node:perf_hooks";
import type { Browser, CDPSession, Locator, Page } from "@playwright/test";
import { button, dialog, field, heading } from "../tests/actions";
import { expect } from "../tests/fixtures";

export const out = resolve(process.env.DRIVE_FILM!);
export const rehearse = process.env.DEMO_REHEARSE === "1";
export const wait = (ms = 460) => new Promise<void>((ok) => setTimeout(ok, rehearse ? Math.min(ms, 35) : ms));
export const sizes = {
  wide: { width: 1440, height: 720, scale: 1.25 },
  detail: { width: 1200, height: 600, scale: 1.5 },
  pair: { width: 800, height: 774, scale: 1.1 },
  host: { width: 1120, height: 774, scale: 1.1 },
  phone: { width: 390, height: 710, scale: 1.2 },
  board: { width: 1800, height: 900, scale: 1 },
};
type Size = keyof typeof sizes;
type Shot = { page: Page; label: string; size: Size };
type Frame = { ms: number; file: string };
type Camera = { capture: () => Promise<void>; stop: () => Promise<Frame[]> };
export const shot = (page: Page, label = "", size: Size = "wide"): Shot => ({ page, label, size });
export const both = (a: Page, b: Page, l = "Laptop", r = "Tablet") => [
  shot(a, l, "pair"),
  shot(b, r, "pair"),
];
export const phone = (a: Page, b: Page, l = "Laptop", r = "Phone") => [
  shot(a, l, "host"),
  shot(b, r, "phone"),
];

export async function profile(browser: Browser, size: Size = "wide") {
  const { width, height, scale } = sizes[size];
  const page = await browser.newPage({
    viewport: { width, height },
    deviceScaleFactor: scale,
    locale: "en-US",
    timezoneId: "UTC",
  });
  await prepare(page);
  return page;
}

// Install BEFORE any navigation. No passwords, setup URLs, recovery key
// groups, pairing codes, invitation URLs or account checks are rendered.
// Redact using an opaque background, never a blur. Protect selected text too.
export async function prepare(page: Page) {
  await page.addInitScript(() => {
    const install = () => {
      const style = new CSSStyleSheet();
      style.replaceSync(
        [
          ".pair-values strong, .verify-code, .verify-code code,",
          "input[type=password], input[readonly], .answer-row input, input[aria-label='Private invitation'],",
          "input[aria-label='View-only link'], input[data-focus][spellcheck=false]:not([aria-label]),",
          ".key-grid code, textarea[placeholder^='Paste your key'], [data-private] {",
          " color:transparent!important;-webkit-text-fill-color:transparent!important;caret-color:transparent!important;",
          " text-shadow:none!important;background:#c9d6ea!important;border-radius:8px; }",
          ".key-grid code{display:inline-block;padding-inline:4px}",
          ".pair-values strong{margin:5px auto;max-width:75%}",
          "::selection{color:inherit;background:#99beff70}",
        ].join("\n"),
      );
      document.adoptedStyleSheets = [...document.adoptedStyleSheets, style];
      const probe = document.createElement("input");
      probe.type = "password";
      document.documentElement.append(probe);
      if (getComputedStyle(probe).webkitTextFillColor === "rgba(0, 0, 0, 0)")
        document.documentElement.dataset.cameraReady = "yes";
      probe.remove();
    };
    if (document.head) install();
    else {
      const observer = new MutationObserver(() => {
        if (document.head) {
          install();
          observer.disconnect();
        }
      });
      observer.observe(document, { childList: true, subtree: true });
    }
    // A top-layer, pointer-transparent cursor for dialogs and ordinary pages.
    const cursor = document.createElement("div");
    cursor.popover = "manual";
    cursor.ariaHidden = "true";
    cursor.style.cssText =
      "position:fixed;inset:auto;margin:0;padding:0;background:transparent;overflow:visible;pointer-events:none;width:0;height:0;border:0;z-index:2147483647";
    cursor.innerHTML =
      '<span style="position:absolute;left:-16px;top:-16px;width:32px;height:32px;border-radius:50%;box-shadow:0 0 0 2px #3176f1c0;background:#5998ff50;opacity:0;"></span><svg width="25" height="30" style="position:absolute;left:-4px;top:-3px;filter:drop-shadow(0 2px 2px #0d21486b)" viewBox="0 0 25 30"><path fill="#132a47" stroke="white" stroke-width="1.9" stroke-linejoin="round" d="M4 3L22 17L13 18L9 26Z"/></svg>';
    let parent: Element | null = null;
    function move(e: PointerEvent) {
      const modal = Array.from(document.querySelectorAll("dialog[open]")).at(-1) ?? document.body;
      if (!modal) return;
      if (modal !== parent || !cursor.matches(":popover-open")) {
        if (cursor.matches(":popover-open")) cursor.hidePopover();
        document.body.appendChild(cursor);
        cursor.showPopover();
        parent = modal;
      }
      cursor.style.left = e.clientX + "px";
      cursor.style.top = e.clientY + "px";
    }
    window.addEventListener("pointermove", move, true);
    window.addEventListener(
      "pointerdown",
      (e) => {
        move(e);
        cursor.firstElementChild!.animate(
          [
            { opacity: 1, transform: "scale(.45)" },
            { opacity: 0, transform: "scale(1.65)" },
          ],
          { duration: 480 },
        );
      },
      true,
    );
  });
}

const cursors = new WeakMap<Page, { x: number; y: number }>();
export async function concealed(input: Locator) {
  const hidden = await input.evaluate(
    (el) => getComputedStyle(el).webkitTextFillColor === "rgba(0, 0, 0, 0)",
  );
  if (!hidden) throw new Error("A private field is visible");
}

export async function point(target: Locator, portion = 0.5) {
  const p = target.page();
  await target.scrollIntoViewIfNeeded();
  const rect = await target.boundingBox();
  if (!rect) throw new Error("Camera target was hidden");
  const { width, height } = await p.evaluate(() => ({ width: innerWidth, height: innerHeight }));
  const x = Math.max(1, Math.min(width - 1, rect.x + rect.width * portion));
  const y = Math.max(1, Math.min(height - 1, rect.y + rect.height * 0.5));
  const from = cursors.get(p) ?? { x: width * 0.69, y: height * 0.58 };
  const dist = Math.hypot(x - from.x, y - from.y);
  const steps = rehearse ? 1 : Math.max(4, Math.min(20, Math.ceil(dist / 33)));
  for (let i = 1; i <= steps; i++) {
    const f = 0.5 - 0.5 * Math.cos((Math.PI * i) / steps);
    await p.mouse.move(from.x + f * (x - from.x), from.y + f * (y - from.y));
  }
  cursors.set(p, { x, y });
}
export async function hit(target: Locator, pause = 315) {
  if (!rehearse) await point(target);
  await target.click({ delay: rehearse ? 0 : 64 });
  await wait(pause);
}
export const tap = (p: Page, name: string, pause?: number) => hit(button(p, name), pause);
export const enter = (p: Page, name: string) => tap(p, "Open " + name);
export const pick = (p: Page, name: string) => hit(p.getByRole("menuitem", { name, exact: true }));
export async function more(p: Page, name: string, option: string) {
  await tap(p, "More actions for " + name, 450);
  await pick(p, option);
}
export async function typeText(loc: Locator, value: string, speed = 47) {
  await hit(loc, 95);
  await loc.fill("");
  if (rehearse || speed === 0 || /[^\x00-\x7F]/.test(value)) await loc.fill(value);
  else await loc.pressSequentially(value, { delay: speed });
  await wait(330);
}
export const type = (p: Page, label: string, value: string, speed?: number) =>
  typeText(field(p, label), value, speed);
export async function home(p: Page) {
  if (await button(p, "Open navigation").isVisible()) await tap(p, "Open navigation");
  await hit(p.getByRole("navigation").getByRole("button", { name: "My drive" }));
  await expect(heading(p, "My drive")).toBeVisible();
}
export const close = (p: Page) => hit(dialog(p).getByRole("button", { name: "Close", exact: true }));
export async function folder(p: Page, name: string) {
  await tap(p, "New folder");
  await type(p, "Folder name", name);
  await tap(p, "Create folder");
  await expect(button(p, "Open " + name)).toBeVisible();
}

async function camera(dir: string, ix: number, screen: Shot, start: number): Promise<Camera> {
  const page = screen.page;
  // Reuse the page session between scenes. Detaching a CDP session during a
  // partition can emit an online event before Playwright restores the network.
  const session = dimensions.get(page)!;
  const list: Frame[] = [];
  const snap = (data: string, ms: number) => {
    const file = ix + "-" + String(list.length).padStart(5, "0") + ".jpg";
    writeFileSync(resolve(dir, file), Buffer.from(data, "base64"));
    list.push({ ms: Math.max(ms, 0), file });
  };
  const capture = async () => {
    const { data } = await session.send("Page.captureScreenshot", {
      format: "jpeg",
      quality: 97,
      fromSurface: true,
    });
    snap(data, performance.now() - start);
  };
  await capture();
  list[0].ms = 0;
  let recording = true;
  const receive = (frame: { sessionId: number; data: string }) => {
    void session.send("Page.screencastFrameAck", { sessionId: frame.sessionId }).catch(() => {});
    const now = performance.now() - start;
    if (recording && now - list.at(-1)!.ms >= 29) snap(frame.data, now);
  };
  session.on("Page.screencastFrame", receive);
  await session.send("Page.startScreencast", { format: "jpeg", quality: 96, everyNthFrame: 1 });
  return {
    capture,
    async stop() {
      recording = false;
      await session.send("Page.stopScreencast");
      session.off("Page.screencastFrame", receive);
      await capture();
      return list;
    },
  };
}

const dimensions = new WeakMap<Page, CDPSession>();
export function chapter(number: number, title: string) {
  const chapterId = String(number).padStart(2, "0");
  return async (
    index: number,
    topic: string,
    voice: string,
    screens: Page | Shot[],
    actions: () => Promise<void> = async () => {},
  ) => {
    const id = chapterId + "-" + String(index).padStart(2, "0");
    const panes = Array.isArray(screens) ? screens : [shot(screens)];
    console.log("  " + id + "   " + topic);
    if (rehearse || (process.env.FILM_SCENES && !new RegExp(process.env.FILM_SCENES).test(id))) {
      await actions();
      return;
    }
    const dir = resolve(out, "scenes", id);
    rmSync(dir, { force: true, recursive: true });
    mkdirSync(dir, { recursive: true });
    for (const pane of panes) {
      const { width, height } = sizes[pane.size];
      // Changing device scale for a new layout also changes CSS breakpoints.
      const client = dimensions.get(pane.page) ?? (await pane.page.context().newCDPSession(pane.page));
      dimensions.set(pane.page, client);
      await client.send("Emulation.setDeviceMetricsOverride", {
        width,
        height,
        deviceScaleFactor: sizes[pane.size].scale,
        mobile: false,
      });
      await pane.page.evaluate(async () => {
        if (location.protocol !== "about:" && document.documentElement.dataset.cameraReady !== "yes")
          throw new Error("Camera privacy layer missing");
        await document.fonts.ready;
      });
    }
    await wait(220);
    const start = performance.now();
    const cameras = await Promise.all(panes.map((pane, i) => camera(dir, i, pane, start)));
    let frames: Frame[][] = [];
    try {
      await wait(300);
      await actions();
      await wait(520);
    } finally {
      frames = await Promise.all(cameras.map((c) => c.stop()));
    }
    const ms = performance.now() - start;
    const content = {
      id,
      chapter: number,
      title,
      topic,
      voice,
      ms,
      panes: panes.map(({ size, label }, i) => ({ size, label, frames: frames[i] })),
    };
    writeFileSync(resolve(dir, "take.json"), JSON.stringify(content));
    console.log(
      "          " + (ms / 1000).toFixed(1) + "s   " + frames.map((f) => f.length).join(" + ") + " frames",
    );
  };
}
