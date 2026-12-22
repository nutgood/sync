import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { Page } from "@playwright/test";
import { expect, test } from "../tests/fixtures";
import { chapter, wait } from "./film";
import { board, ConsoleView, cover, fonts, root, run, sweep } from "./slate";

const proof = chapter(15, "Verification and costs");
const noBlanks = (text: string[]) => text.filter((t) => t.trim().length > 0);

async function checks(page: Page, term: ConsoleView) {
  const view = board(page);
  const validate = async (cmd: string, group: string, count: number) => {
    const lines = await run(cmd);
    const summary = lines.find((t) => t.startsWith("test result: ok."))!;
    expect(summary).toContain(count + " passed;");
    const tests = lines.filter((t) => t.startsWith("test " + group + "::") && t.endsWith(" ... ok"));
    expect(tests).toHaveLength(count);
    const names = tests.map((t) => t.slice(5 + group.length + 2, -7));
    const rows = names
      .slice(0, count / 2)
      .map((item, i) => "  ok   " + item.padEnd(40) + "ok   " + names[i + count / 2]);
    return [group + "   /   " + count + " tests", "", ...rows, "", summary];
  };
  const vectors = "cargo test --locked -p fsync-crypto --lib -- testvectors::";
  const known = await validate(vectors, "testvectors", 16);
  await term.open("Compatibility", "Rust   /   Test vectors");
  await proof(
    1,
    "Check the cryptography",
    "These Rust tests check the implementation against fixed examples. They cover signatures, key wrapping, sessions, and several kinds of encrypted data.",
    view,
    async () => {
      await term.display(vectors, known, { animate: true, pace: 160 });
      await term.focus(2, 4, 1350);
      await term.focus(7, 9, 1340);
    },
  );
  const tamper = "cargo test --locked -p fsync-e2e --test e2e -- tamper::";
  const checked = await validate(tamper, "tamper", 20);
  await term.open("Integrity", "End-to-end tests   /   Client checks");
  await proof(
    2,
    "Reject altered data",
    "Now the test server returns altered data. The clients detect changes to chunks, signed operations and the order of the log. These tests cover specific cases.",
    view,
    async () => {
      await term.display(tamper, checked, { animate: true, pace: 145 });
      await term.focus(3, 4, 1120);
      await term.focus(checked.length - 1, checked.length - 1, 1140);
    },
  );
}

async function checkpoints(page: Page, term: ConsoleView) {
  const view = board(page);
  const cmd = "./drive.sh proof";
  const output = noBlanks(await run(cmd)).map((l) => l.replace(/^test checkpoints::\w+ \.\.\. /, ""));
  expect(output.at(-1)).toContain("test result: ok. 2 passed;");
  const end = output.indexOf("ok");
  expect(end).toEqual(6);
  const wrap = (rows: string[]) =>
    rows.flatMap((r) => r.replace(", downloaded and matched", ",\n  downloaded and matched").split("\n"));
  await term.open("Signed checkpoints", "Test clock   /   Cold start");
  await proof(
    3,
    "Recover without the log",
    "Advance the test clock by ninety-one days. The original log is gone. A newly approved device recovers the directory and checks every byte of the photo.",
    view,
    async () => {
      await term.display(cmd, wrap(output.slice(1, end + 1)), { animate: true, pace: 245 });
      await term.focus(1, 2, 1500);
      await term.focus(3, 4, 1600);
    },
  );
  await term.open("Signed checkpoints", "Test clock   /   Returning device");
  await proof(
    4,
    "Replace an expired checkpoint",
    "Eight more days pass. Only the second checkpoint remains. The returning device saves this newer base, reopens and verifies both old and new files.",
    view,
    async () => {
      await term.display(cmd, wrap(output.slice(end + 1)), { animate: true, pace: 175 });
      await term.focus(6, 7, 1430);
      await term.focus(8, 9, 1470);
    },
  );
}

async function sqlite(page: Page, term: ConsoleView) {
  const cmd = "cargo run --quiet --release --locked -p fsync-e2e --example sqlite_bench";
  const results = await run(cmd);
  expect(results[3]).toContain("Tracks");
  expect(results[6]).toMatch(/^\s+10000\s/);
  for (const line of results.slice(4, 7)) {
    const cells = line.trim().split(/\s+/).map(Number);
    expect(cells).toHaveLength(7);
    expect(cells[5]).toBeGreaterThan(3900);
    expect(cells[5]).toBeLessThan(4600);
  }
  const view = board(page);
  await term.open("SQLite", "Release build   /   One sample per size");
  await proof(
    5,
    "Measure the local work",
    "Grow the music library from a hundred tracks to ten thousand. We time the initial import, one local edit, and a full replay from locally available data.",
    view,
    async () => {
      await term.display(cmd, results, { animate: true, pace: 190 });
      await term.focus(3, 4, 1140);
      await term.focus(5, 6, 1550);
    },
  );
  const selected = results.slice(4, 7).map((l) => {
    const [rows, , , , seed, edit, file] = l.trim().split(/\s+/);
    return [rows, seed, edit, file].map((c) => Number(c).toLocaleString("en-US").padStart(17)).join("");
  });
  await proof(
    6,
    "What crosses the network",
    "A one-row edit uploads about forty-three hundred bytes at all three sizes. We count encrypted request bodies. The last column shows the plaintext database for comparison.",
    view,
    async () => {
      await term.display(
        cmd,
        [
          results[0],
          "",
          ["Tracks", "Seed bytes", "Edit bytes", "Export bytes"].map((s) => s.padStart(17)).join(""),
          ...selected,
          "",
          results.at(-1)!,
        ],
        { animate: true, pace: 220 },
      );
      await term.focus(3, 5, 1710);
      await term.focus(5, 5, 1210);
    },
  );
}

interface Amount {
  compact_sealed_bytes: number;
  v1_sealed_bytes: number;
  pages: number;
}
interface Change {
  items: number;
  new_pages: number;
  new_sealed_bytes: number;
  verify_pages: number;
}
interface Report {
  shape: string;
  nodes: number;
  files: number;
  folders: number;
  mounts: number;
  verified: boolean;
  root_hash: string;
  changes: Change[];
  by_map: Record<string, Amount>;
  total: Amount;
}
const fmt = (n: number) => n.toLocaleString("en-US");
const gib = (bytes: number) => (bytes / 2 ** 30).toFixed(2);
const mib = (bytes: number) => (bytes / 2 ** 20).toFixed(2);

async function tree(page: Page, term: ConsoleView) {
  const cmd = "./drive.sh storage --shape drive --nodes 1e6 --verify --changes 10,100,1000";
  const data: Report = JSON.parse((await run(cmd)).join("\n"));
  const saved: Report[] = JSON.parse(
    readFileSync(resolve(root, "docs/impl/benchmarks/drive-compact.json"), "utf8"),
  ).runs;
  const drive = (nodes: number) => saved.find((d) => d.shape === "drive" && d.nodes === nodes)!;
  const one = drive(1_000_000),
    large = drive(1_000_000_000);
  expect(data.verified && large.verified).toBeTruthy();
  expect(data.root_hash).toEqual(one.root_hash);
  expect(data.total).toEqual(one.total);
  expect(data.changes.map((c) => c.items)).toEqual([10, 100, 1000]);
  const view = board(page);
  await term.open("Drive checkpoint", "Synthetic tree   /   Encrypted pages");
  const row = (k: string, v: string) => "  " + k.padEnd(26) + v;
  await proof(
    7,
    "A million nodes",
    "Generate a synthetic drive. A million nodes include files, folders, mounts, and items marked deleted. The encrypted tree takes about two hundred eighty-six mebibytes.",
    view,
    async () => {
      await term.display(
        cmd,
        [
          "Sync   /   Drive   /   One verified checkpoint",
          "",
          row("Nodes", fmt(data.nodes)),
          row("File nodes", fmt(data.files)),
          row("Folders", fmt(data.folders)),
          row("Mounts", fmt(data.mounts)),
          "",
          row("Tree pages", fmt(data.total.pages)),
          row("Original", mib(data.total.v1_sealed_bytes) + " MiB"),
          row("Compact", mib(data.total.compact_sealed_bytes) + " MiB"),
          "",
          "PASS   Same root and page sizes as the recorded million-node run.",
        ],
        { animate: true, pace: 155 },
      );
      await term.focus(2, 5, 1630);
      await term.focus(8, 9, 1450);
    },
  );
  const columns = (...cells: string[]) => cells.map((c) => c.padStart(18)).join("");
  const delta = data.changes.at(-1)!;
  expect(Math.round(delta.new_sealed_bytes / 2 ** 20)).toBe(12);
  await proof(
    8,
    "The next checkpoint",
    "Change a thousand items. The next checkpoint shares the pages that stayed the same. It adds about twelve mebibytes of encrypted tree data.",
    view,
    async () => {
      await term.display(
        cmd,
        [
          "Sync   /   Drive   /   Changes against the same million-node tree",
          "",
          columns("Operations", "New pages", "New MiB", "Pages checked"),
          ...data.changes.map((c) =>
            columns(fmt(c.items), fmt(c.new_pages), mib(c.new_sealed_bytes), fmt(c.verify_pages)),
          ),
          "",
          "Each row starts from the same base. Verification reads are separate.",
          "Excludes file content, manifests, logs and server indexes.",
        ],
        { animate: true, pace: 240 },
      );
      await term.focus(3, 3, 1080);
      await term.focus(5, 5, 1580);
    },
  );
  await billion(page, large);
}

async function billion(page: Page, data: Report) {
  const view = board(page);
  const total = data.total.compact_sealed_bytes;
  const before = data.total.v1_sealed_bytes;
  expect(gib(total)).toEqual("282.66");
  const pieces = [
    { title: "Node records", color: "#2559d5", amount: data.by_map.node.compact_sealed_bytes },
    { title: "Directory entries", color: "#188b80", amount: data.by_map.listing.compact_sealed_bytes },
    { title: "Branches", color: "#cd7b30", amount: data.by_map.branch.compact_sealed_bytes },
  ];
  await page.setContent(`<style>${fonts}
    body{background:#f7f9fe;width:1800px;height:900px;padding:68px 96px}
    header,article,.line,.key{display:flex;align-items:center;justify-content:space-between}
    header{font:600 26px Inter;color:#345ec6;letter-spacing:.012em}
    header span{display:flex;align-items:center;gap:17px}
    header span:before{content:"";background:#2559d5;border-radius:3px;width:15px;height:15px}
    header em{font:500 22px Plex;color:#506582}
    h1{font:800 78px/1.12 Manrope;letter-spacing:-.052em;margin:28px 0 18px}
    .counts{font:500 32px Inter;letter-spacing:-.021em;color:#526985;word-spacing:.06em}
    article{align-items:flex-start;margin:78px 0 74px}
    main{width:1130px;display:grid;gap:48px}
    .line{font:650 32px Inter;letter-spacing:-.02em}
    .line strong{font:500 31px Plex}
    .track{height:64px;margin-top:17px;background:#e5ebf7;border-radius:11px;overflow:hidden}
    .fill{height:100%;opacity:0;transform-origin:left;display:flex;border-radius:11px;overflow:hidden}
    aside{display:grid;gap:24px;width:410px;padding-top:5px}
    aside section{display:none}
    aside small{display:block;font:600 27px Inter;color:#526781}
    aside b{display:block;font:800 86px/1.22 Manrope;color:#2559d5;letter-spacing:-.05em;margin:13px 0}
    aside p{font:500 30px Inter;color:#455d79}
    .key{font:550 26px Inter;gap:14px;line-height:2.65;letter-spacing:-.025em}
    .key i{width:18px;height:18px;border-radius:4px}
    .key em{font:500 25px Plex;margin-left:auto}
    footer{display:flex;line-height:1.65;align-items:center;gap:45px;color:#48617d;
      border-top:2px solid #dfe5f1;padding-top:27px;font-size:26px}
    footer strong{color:#172e50;font:700 29px Manrope;min-width:241px}
  </style>
  <header><span>Storage benchmark  /  Recorded run</span><em>drive-compact.json</em></header>
  <h1>A billion nodes</h1>
  <div class="counts">${fmt(data.files)} file nodes  &nbsp; · &nbsp; ${fmt(data.folders)} folders &nbsp; · &nbsp; ${fmt(data.mounts)} mounts</div>
  <article><main>
    <section><div class="line">Original format <strong>${gib(before)} GiB</strong></div>
      <div class="track"><div class="fill" style="background:#8ba2c7"></div></div></section>
    <section><div class="line">Compact format <strong>${gib(total)} GiB</strong></div>
      <div class="track"><div class="fill" style="background:#2559d5;width:${(total / before) * 100}%">
      ${pieces.map((piece) => `<div class="part" style="background:${piece.color};width:${(piece.amount / total) * 100}%;opacity:0"></div>`).join("")}
      </div></div></section>
    </main>
    <aside><section style="display:block;opacity:0"><small>Reduction</small>
      <b>${((1 - total / before) * 100).toFixed(1)}%</b><p>${gib(before - total)} GiB saved</p></section>
      <section><small>Compact pages  /  GiB</small>
        ${pieces.map((piece) => `<div class="key"><i style="background:${piece.color}"></i>${piece.title}<em>${gib(piece.amount)}</em></div>`).join("")}
      </section></aside></article>
    <footer><strong>One checkpoint</strong><span>Encrypted tree pages, including retained deletions.<br>
      Excludes file content, manifests, history, server indexes and backups.</span></footer>`);
  await page.evaluate(async () => {
    await document.fonts.ready;
  });
  await proof(
    9,
    "A billion nodes",
    "This is the recorded billion-node run. About nine hundred twenty million nodes are files. Compact pages saved sixteen percent on one encrypted checkpoint.",
    view,
    async () => {
      await page.evaluate(() => {
        document.querySelectorAll(".fill").forEach((row, i) =>
          row.animate(
            [
              { transform: "scaleX(0)", opacity: 1 },
              { transform: "none", opacity: 1 },
            ],
            { duration: 1160, delay: 850 + i * 1400, easing: "cubic-bezier(.24,.7,.1,1)", fill: "forwards" },
          ),
        );
        document
          .querySelector("aside section")!
          .animate([{ opacity: 0 }, { opacity: 1 }], { duration: 540, delay: 3200, fill: "forwards" });
      });
      await wait(5200);
    },
  );
  await proof(
    10,
    "Where the bytes go",
    "Node records alone use two hundred forty-three gibibytes. Each file version needs identifiers, a hash and a wrapped key. File contents and backups cost extra.",
    view,
    async () => {
      await page.evaluate(() => {
        const [a, b] = document.querySelectorAll<HTMLElement>("aside section");
        a.style.display = "none";
        b.style.display = "block";
        b.animate(
          [
            { opacity: 0, transform: "translateY(7px)" },
            { opacity: 1, transform: "none" },
          ],
          { duration: 440, fill: "both" },
        );
        document.querySelectorAll(".part").forEach((part, i) =>
          part.animate([{ opacity: 0 }, { opacity: 1 }], {
            duration: 500,
            delay: i * 340,
            fill: "forwards",
          }),
        );
        document.querySelector(".key")!.animate([{ color: "#2559d5" }, { color: "#2559d5" }], {
          duration: 2600,
          delay: 900,
          fill: "forwards",
        });
      });
      await wait(3900);
    },
  );
}

test("15 · Verification and costs", async ({ page }) => {
  const term = new ConsoleView(page);
  await checks(page, term);
  await checkpoints(page, term);
  await sqlite(page, term);
  await tree(page, term);
  await cover(page, true);
  await proof(
    11,
    "Run your own instance",
    "Start a local instance with test data. The browser trusts the host that delivers the app. This single-server proof of concept has not been independently audited.",
    board(page),
    () => sweep(page),
  );
});
