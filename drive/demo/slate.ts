// Recording-only surfaces. The terminal displays output from the CLI programs
// we actually executed. The Svelte app never imports this module.
import { execFile } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { promisify } from "node:util";
import type { Page } from "@playwright/test";
import { out, rehearse, shot, wait } from "./film";

const asset = (path: string, type = "font/woff2") =>
  "data:" + type + ";base64," + readFileSync(path).toString("base64");
const typeface = (name: string) =>
  asset("node_modules/@fontsource-variable/" + name + "/files/" + name + "-latin-wght-normal.woff2");
const inter = typeface("inter");
const manrope = typeface("manrope");
const mono = asset(
  resolve(out, "fonts/node_modules/@fontsource/ibm-plex-mono/files/ibm-plex-mono-latin-500-normal.woff2"),
);
export const fonts = `
@font-face{font-family:Inter;src:url(${inter});font-weight:100 900}
@font-face{font-family:Manrope;src:url(${manrope});font-weight:200 800}
@font-face{font-family:Plex;src:url(${mono});font-weight:500}
*{box-sizing:border-box}body{margin:0;overflow:hidden;font-family:Inter;color:#112643}
`;
export const board = (page: Page) => [shot(page, "", "board")];

export async function cover(page: Page, end = false) {
  const image = end ? "rowboat.jpg" : "flight.webp";
  const photo = asset("src/art/" + image, end ? "image/jpeg" : "image/webp");
  const mark = asset("src/art/mark.svg", "image/svg+xml");
  await page.setContent(`<style>${fonts}
    body{width:1800px;height:900px;display:grid;grid-template-columns:${end ? "820px 980px" : "1050px 750px"};background:#f5f8ff}
    .poster{background:url(${photo}) center center / cover}
    section > :not(header){opacity:0}
    section{display:flex;flex-direction:column;justify-content:center;padding:0 92px}
    header{font-weight:740;font-size:25px;display:flex;align-items:center;gap:20px;color:#2350d1;letter-spacing:3px}
    header img{width:51px}
    h1{font:800 ${end ? "83" : "121"}px/1.06 Manrope;margin:48px 0 30px;letter-spacing:-.065em}
    p{margin:0 0 62px;font:500 40px/1.35 Inter;letter-spacing:-.038em;color:#394e6e}
    .index{display:grid;grid-template-columns:128px auto;align-items:center;gap:21px 12px;padding-top:39px;border-top:2px solid #d4dfef}
    .index span{font-size:30px;font-weight:570;letter-spacing:-.77px}
    .index b{font:500 24px Plex;color:#335cc8}
    code{display:block;color:#2456d2;font:500 28px/1.9 Plex}
    small{margin-top:31px;color:#526788;font-size:25px;line-height:1.42}
  </style>
  ${end ? '<div class="poster"></div>' : ""}
  <section><header><img src="${mark}"/>${end ? "SYNC" : "DRAFT 0.3"}</header>
  ${
    end
      ? `<h1>Try it locally</h1>
    <p>Start the bundled server or build<br>from the source directory.</p>
    <code>./drive</code>
    <code>./drive.sh</code>
    <small>Single-node proof of concept · Use test data<br>Save the recovery key outside Drive.</small>`
      : `<h1>Sync</h1>
    <p>A self-hosted drive and end-to-end<br>encrypted data for your apps</p>
    <div class="index">
      <b>01 — 08</b><span>Files, sharing and collaboration</span>
      <b>09 — 12</b><span>SQLite on multiple devices</span>
      <b>13 — 15</b><span>The Rust API and benchmarks</span>
    </div>`
  }
  </section>
  ${end ? "" : '<div class="poster"></div>'}`);
  await page.evaluate(async () => {
    await document.fonts.ready;
    await Promise.all([...document.images].map((i) => i.decode()));
    const image = new Image();
    image.src = getComputedStyle(document.querySelector(".poster")!).backgroundImage.slice(5, -2);
    await image.decode();
  });
}
export async function sweep(page: Page) {
  const items = page.locator("section > :not(header), .index>*");
  await items.evaluateAll((nodes) =>
    nodes.forEach((node, i) => {
      node.animate(
        [
          { opacity: 0, transform: "translateY(14px)" },
          { opacity: 1, transform: "translateY(0)" },
        ],
        {
          delay: i < 2 ? i * 240 : 500 + Math.floor((i - 2) / 2) * 310,
          duration: 590,
          easing: "ease-out",
          fill: "both",
        },
      );
    }),
  );
  await wait(2550);
}

const unsafeText =
  /(?:#(?:setup|invite|key|secret)=|private key|FSMK1|bearer\s+\S+|[0-9a-f]{48,}|[a-z0-9._-]+@[a-z0-9.-]+\.[a-z]{2,})/i;
function safe(text: string) {
  if (unsafeText.test(text)) throw new Error("A private value reached the recording filter.");
}

export const root = resolve("..");
export async function run(command: string, cwd = root) {
  const [program, ...args] = command.trim().split(/ +/);
  const { stdout } = await promisify(execFile)(program, args, {
    cwd,
    encoding: "utf8",
    timeout: 210_000,
    maxBuffer: 8 * 1024 * 1024,
    env: {
      ...process.env,
      FSYNC_E2E_TRACE: undefined,
      DRIVE_PUBLIC_URL: undefined,
      DRIVE_TRUST_PROXY: undefined,
      NO_COLOR: "1",
      FORCE_COLOR: undefined,
    },
  });
  return stdout.trimEnd().split(/\r?\n/);
}

export class ConsoleView {
  constructor(private page: Page) {}
  async open(title: string, context: string, code = false) {
    safe(title + context);
    await this.page.setContent(`<style>${fonts}
      body{background:linear-gradient(123deg,#132e4c,#101f36 68%);color:#e8f2ff;
        width:1800px;height:900px;border:2px solid #2d4966;}
      header{height:100px;display:flex;align-items:center;gap:20px;
        padding:0 56px;border-bottom:2px solid #36506c;background:#203d5b;}
      header svg{width:37px;color:#6de4c5}
      header span{font-size:29px;letter-spacing:-.6px;font-weight:600}
      header em{margin-left:auto;font:500 23px Inter;color:#b9cfe9;letter-spacing:-.35px}
      main{padding:47px 57px 30px;font:500 var(--fs,28px)/var(--lh,43px) Plex;
        letter-spacing:-.015em;white-space:pre;tab-size:4}
      .cmd{color:#f9fbff;margin-bottom:24px}
      .cmd::before{content:'$  ';color:#6ce4c2}
      .typing::after{display:inline-block;width:.57em;height:.98em;background:#8fe7d7;content:"";vertical-align:-.1em;margin-left:5px}
      .row{position:relative;color:#d8e6f6;min-height:var(--lh,43px);transition:color .35s,background .35s;padding:0 18px;margin:0 -18px}
      .row.ok{color:#76efd1}
      .row.head{color:#83c9ff}
      .row.focus{color:#fff;background:#284969;}
      .row.focus:before{content:"";position:absolute;left:0;bottom:0;top:0;width:4px;background:#73ebc8}
      .lineno{color:#859bb6;display:inline-block;width:76px;text-align:right;margin-right:43px;border-right:1px solid #39506f;padding-right:21px}
      .comment{color:#98b5d1}
      .keyword{color:#a1d0ff}
      .literal{color:#8ee2c5}
      .focus .literal{color:#9ff3d6}
      .row:not(.focus) .qty{color:#86e8ce}
    </style><header>
      <svg viewBox="0 0 32 30" stroke="currentColor" stroke-width="2.6" fill="none" stroke-linejoin="round" stroke-linecap="round"><path d="${code ? "M10 6 L2 15 10 24 M22 6 L30 15 22 24 M18 4 L14 26" : "M3 5 L13 15 3 25 M16 25 H29"}"/></svg>
      <span></span><em></em></header><main></main>`);
    await this.page.locator("header span").evaluate((node, name) => (node.textContent = name), title);
    await this.page.locator("header em").evaluate((node, name) => (node.textContent = name), context);
    await this.page.evaluate(async () => {
      await document.fonts.load("500 28px Plex");
      await document.fonts.ready;
    });
  }
  async display(
    command: string,
    lines: string[],
    option: { from?: number; animate?: boolean; start?: number; pace?: number } = {},
  ) {
    safe(command + "\n" + lines.join("\n"));
    const from = option.from ?? 0;
    const animate = option.animate && !rehearse;
    const pace = option.pace ?? 140;
    const ms = await this.page.evaluate(
      ({ command, lines, from, animate, pace, start }) => {
        const main = document.querySelector("main")!;
        main.replaceChildren();
        const count = lines.length + (command ? 1.6 : 0);
        const longest = Math.max(command.length + 4, ...lines.map((l) => l.length + (from ? 8 : 0)));
        const lh = Math.min(52, Math.floor(716 / Math.max(count, 1)));
        const fs = Math.min(32, Math.floor(lh * 0.75), Math.floor(1650 / (longest * 0.606)));
        if (fs < 22)
          throw new Error("Split the output for legibility (" + longest + " columns at " + fs + " px)");
        main.style.setProperty("--lh", lh + "px");
        main.style.setProperty("--fs", fs + "px");
        let tick = 0;
        if (command) {
          const input = document.createElement("div");
          input.className = "cmd";
          main.append(input);
          if (animate && !start) {
            const step = Math.max(2, Math.ceil(command.length / 33));
            input.classList.add("typing");
            for (let i = step; i < command.length; i += step) {
              const text = command.slice(0, i);
              setTimeout(() => (input.textContent = text), tick);
              tick += 43;
            }
            setTimeout(() => {
              input.textContent = command;
              input.classList.remove("typing");
            }, tick);
            tick += 325;
          } else input.textContent = command;
        }
        function span(node: Element, c: string, v: string) {
          const el = document.createElement("span");
          el.className = c;
          el.textContent = v;
          node.append(el);
        }
        for (const [i, line] of lines.entries()) {
          const row = document.createElement("div");
          row.className = "row";
          main.append(row);
          if (from) {
            span(row, "lineno", String(from + i));
            for (const bit of line.split(
              /(\/\/.*$|"[^"]*"|'[^']*'|\b(?:let|await|async|fn|pub|return|CREATE|AS|TABLE|VIEW|UPDATE|SELECT|WHERE|JOIN|PRIMARY KEY|ON|FROM|REFERENCES|ON DELETE|CASCADE|SET|NOT NULL)\b)/g,
            )) {
              if (!bit) continue;
              if (bit.startsWith("//")) span(row, "comment", bit);
              else if (/^["']/.test(bit)) span(row, "literal", bit);
              else if (/^(?:let|await|async|fn|pub|return|[A-Z ]+)$/.test(bit)) span(row, "keyword", bit);
              else row.append(bit);
            }
          } else if (/^\d\d   (GET|POST|PUT|DELETE) /.test(line)) {
            span(row, "keyword", line.slice(0, 5));
            row.append(line.slice(5, -9));
            span(row, "qty", line.slice(-9));
          } else {
            row.textContent = line;
            if (/^PASS|^test result: ok|^ok$/.test(line)) row.classList.add("ok");
            if (/^Sync |^ *Reference |^\d\s\s/.test(line)) row.classList.add("head");
          }
          if (animate && i >= start) {
            row.animate(
              [
                { opacity: 0, transform: "translateY(5px)" },
                { opacity: 1, transform: "none" },
              ],
              { duration: 230, delay: tick, fill: "both", easing: "ease-out" },
            );
            tick += line ? pace : 70;
          }
        }
        if (main.scrollWidth > main.clientWidth + 1 || main.getBoundingClientRect().bottom > 905)
          throw new Error("Recording would clip a terminal line.");
        return tick;
      },
      { command, lines, from, animate, pace, start: option.start ?? 0 },
    );
    if (ms) await wait(ms + 280);
  }
  async focus(from: number, to = from, duration = 1050) {
    await this.page.locator(".row").evaluateAll(
      (rows, range) => {
        for (const [i, row] of rows.entries()) row.classList.toggle("focus", i >= range[0] && i <= range[1]);
      },
      [from, to],
    );
    await wait(duration);
  }
  async source(example: string, begin: string, end: string) {
    const file = "crates/fsync-e2e/examples/" + example + ".rs";
    const source = readFileSync(resolve(root, file), "utf8").split("\n");
    const first = source.findIndex((s) => s.includes(begin));
    const last = source.findIndex((s, i) => i >= first && s.includes(end));
    if (first < 0 || last < first) throw new Error("Source excerpt missing in " + file);
    const code = source.slice(first, last + 1);
    const margin = Math.min(...code.filter((l) => l.trim()).map((l) => l.match(/^ */)![0].length));
    await this.open("examples/" + example + ".rs", "Rust   /   Source", true);
    await this.display(
      "",
      code.map((l) => l.slice(margin)),
      { from: first + 1 },
    );
  }
}
