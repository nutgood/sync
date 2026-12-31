import { writeFile } from "node:fs/promises";
import type { FileChooser, Page } from "@playwright/test";
import { button, bytes, dialog, field, heading, pair, screenshot, sync } from "./actions";
import { inspectWorker, expect, register, test } from "./fixtures";
import type { WorkerMessage } from "../src/types";

// tests/data/Music.sqlite is the plaintext export from the Rust music
// library example. Importing it must create one new baseline. Only the
// schema and visible data travel with the file. Assign the policies on import.
const chart = `SELECT artist, track, plays, tags, notes
FROM rotation ORDER BY plays DESC`;
const song = "Low Water (harbor take)";
const merged = [
  "Nora Vale",
  song,
  "18",
  '["coast","folk","live","night","tide"]',
  "Intro. Dawn. Waves on tape. Take 2. Outro.",
];
const list = (p: Page) => dialog(p).locator("tbody tr");

async function query(p: Page, sql: string) {
  await button(p, "SQL").click();
  await field(p, "SQL editor").fill(sql);
  await button(p, "Run SQL").click();
}

async function importFile(p: Page, source: Parameters<FileChooser["setFiles"]>[0]) {
  const chooser = p.waitForEvent("filechooser");
  await button(p, "Import SQLite").click();
  await (await chooser).setFiles(source);
}

async function review(p: Page) {
  await button(p, "App data").click();
  await dialog(p).locator(".db-row").filter({ hasText: "Music" }).click();
  await expect(dialog(p).locator(".rules code")).toHaveText(["tracks.plays", "tracks.tags", "tracks.notes"]);
  await button(p, "Review merge rules").click();
  await button(p, "Open database").click();
  await expect(heading(p, "Music")).toBeVisible();
}

test("Rust music library, two offline browsers and a standalone SQLite reader agree", async ({
  page,
  browser,
  drive,
}, info) => {
  await register(page, drive.setup, "river");
  const tablet = await browser.newPage({ viewport: { width: 1440, height: 920 } });
  const markers = [song, "Dawn. Waves on tape.", "CREATE VIEW rotation", "UPDATE tracks SET"];
  const exposed = new Set<string>();
  try {
    for (const p of [page, tablet]) {
      p.context().on("request", (req) => {
        const body = req.postDataBuffer();
        for (const m of markers)
          if (req.url().includes(encodeURIComponent(m)) || body?.includes(m)) exposed.add(m);
      });
    }
    await button(page, "App data").click();
    await importFile(page, "tests/data/Music.sqlite");
    await expect(field(page, "Schema SQL")).toHaveValue(/CREATE VIEW rotation/);
    await button(page, "Check schema").click();
    for (const [column, kind] of [
      ["plays", "counter"],
      ["tags", "set"],
      ["notes", "text"],
    ]) {
      const rule = field(page, "Merge rule for tracks." + column);
      await expect(rule).toHaveValue("register");
      await rule.selectOption(kind);
    }
    await button(page, "Import database").click();
    await expect(heading(page, "Music")).toBeVisible();
    await query(page, chart);
    await expect(list(page)).toHaveCount(4);
    await expect(list(page).first()).toContainText(song);
    await expect(list(page).first().locator("td").nth(2)).toHaveText("13");
    await button(page, "Close").click();
    await sync(page);
    await pair(page, tablet, drive.origin, "river");
    await Promise.all([review(page), review(tablet)]);

    await drive.stop();
    for (const [p, delta, tag, note] of [
      [page, 2, "night", "'Intro. ' || notes"],
      [tablet, 3, "tide", "notes || ' Outro.'"],
    ] as const) {
      await query(
        p,
        `UPDATE tracks SET plays = plays + ${delta},
        tags = json_insert(tags,'$[#]','${tag}'), notes = ${note}
        WHERE album_id = 'jetty-01' AND track_no = 1`,
      );
      await expect(dialog(p)).toContainText("Transaction saved");
      await query(p, chart);
      await expect(list(p).first().locator("td").nth(2)).toHaveText(String(13 + delta));
    }
    await drive.start(false);
    for (const p of [page, tablet]) {
      await expect(dialog(p).locator(".db-name")).toContainText("3 transactions", { timeout: 30000 });
      await expect(dialog(p).locator(".status")).toHaveText("Synced");
      await query(p, chart);
      await expect(list(p).first().locator("td")).toHaveText(merged);
      await expect(list(p)).toHaveCount(4);
    }
    await screenshot(tablet, "music-synced");

    const copy = await bytes(tablet, () => button(tablet, "Export SQLite").click());
    expect(copy.name).toBe("Music.sqlite");
    expect(copy.data.subarray(0, 16).toString()).toBe("SQLite format 3\0");
    // On Node builds with SQLite, check the export in a separate runtime.
    // The browser reimport below runs on every supported Node version.
    const sqlite = process.getBuiltinModule?.("node:sqlite");
    if (sqlite) {
      const path = info.outputPath("Export.sqlite");
      await writeFile(path, copy.data, { flag: "wx", mode: 0o600 });
      const db = new sqlite.DatabaseSync(path, { readOnly: true });
      try {
        expect(db.prepare("PRAGMA integrity_check").all()).toEqual([{ integrity_check: "ok" }]);
        expect(db.prepare("PRAGMA foreign_key_check").all()).toEqual([]);
        expect(
          db
            .prepare(chart)
            .all()
            .map((row) => Object.values(row).map(String)),
        ).toEqual([
          merged,
          ["Mira North", "First Light", "11", '["ambient"]', ""],
          ["Nora Vale", "Lighthouse", "5", '["folk"]', ""],
          ["Mira North", "Dune Road", "3", '["ambient"]', ""],
        ]);
        expect(db.prepare("PRAGMA foreign_key_list(tracks)").get()).toMatchObject({
          table: "albums",
          from: "album_id",
          on_delete: "CASCADE",
        });
      } finally {
        db.close();
      }
    }
    await button(page, "All databases").click();
    await importFile(page, {
      name: "Replay.sqlite",
      mimeType: "application/vnd.sqlite3",
      buffer: copy.data,
    });
    await button(page, "Check schema").click();
    await expect(field(page, "Merge rule for tracks.plays")).toHaveValue("register");
    await button(page, "Import database").click();
    await expect(heading(page, "Replay")).toBeVisible();
    await expect(dialog(page).locator(".db-name")).toContainText("1 transaction ·");
    await query(page, chart);
    await expect(list(page).first().locator("td")).toHaveText(merged);
    await button(page, "Close").click();
    await sync(page);
    expect([...exposed]).toEqual([]);
  } finally {
    await tablet.close();
  }
});

test("a file chosen during a background catalogue refresh reaches schema review", async ({ page, drive }) => {
  await controlCatalogue(page);
  await register(page, drive.setup, "marlo");
  await button(page, "App data").click();
  const choosing = page.waitForEvent("filechooser");
  await button(page, "Import SQLite").click();
  const picker = await choosing;
  await delayCatalogue(page);
  await picker.setFiles("tests/data/Music.sqlite");
  await expect(field(page, "Schema SQL")).toHaveValue(/CREATE VIEW rotation/);
  await finishCatalogue(page, "error");
  await expect(field(page, "Database name")).toHaveValue("Music");
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
});

async function seedPlanner(page: Page, setup: string, offline = false) {
  await controlCatalogue(page);
  await register(page, setup, "rowan");
  await button(page, "App data").click();
  await button(page, "Try trip planner").click();
  await expect(button(page, "Vote for Lago di Braies")).toBeVisible();
  if (offline) {
    await button(page, "Keep database offline").click();
    await expect(button(page, "Remove offline database")).toBeEnabled();
  }
  await button(page, "Close").click();
  await sync(page);
}

test("a catalogue refresh during a click keeps the trip planner available", async ({ page, drive }) => {
  await seedPlanner(page, drive.setup);
  await button(page, "App data").click();
  const vote = button(page, "Vote for Lago di Braies");
  const open = button(page, "Open trip planner");
  await open.hover();
  await page.mouse.down();
  try {
    await delayCatalogue(page);
  } finally {
    await page.mouse.up();
  }
  try {
    await expect(vote).toBeVisible({ timeout: 5000 });
  } finally {
    await finishCatalogue(page, "error");
  }
  await vote.click();
  await expect(vote).toContainText("5 votes");
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
});

test("a catalogue reorder keeps the pressed row with its database", async ({ page, drive }) => {
  await seedPlanner(page, drive.setup);
  await button(page, "App data").click();
  const rows = dialog(page).locator(".db-row");
  // The dialog recenters when it grows. Press near the top so the pointer
  // lands on the new row even after the whole list moves up half a row.
  await rows.hover({ position: { x: 24, y: 10 } });
  const point = await rows.evaluate(el => {
    el.setAttribute("data-pressed", "true");
    const box = el.getBoundingClientRect();
    return { x: box.left + 24, y: box.top + 10 };
  });
  await page.mouse.down();
  try {
    await delayCatalogue(page);
    await finishCatalogue(page, "prepend");
    await expect(rows.locator("bdi")).toHaveText(["Alpine", "Trip planner"]);
    await expect(rows.last()).toHaveAttribute("data-pressed", "true");
    expect(await rows.first().evaluate((el, p) => el.contains(document.elementFromPoint(p.x, p.y)), point)).toBe(true);
  } finally {
    await page.mouse.up();
  }
  await expect(button(page, "Refresh databases")).toBeEnabled();
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
  await rows.last().click();
  await expect(button(page, "Vote for Lago di Braies")).toBeVisible();
});

test("a failed import recovers the superseded catalogue and keeps its error", async ({ page, drive }) => {
  await seedPlanner(page, drive.setup);
  // Model a second device's planner arriving while we use an old, empty list.
  await page.evaluate(() => { document.documentElement.dataset.catalogue = "empty"; });
  await button(page, "App data").click();
  await expect(button(page, "Try trip planner")).toBeEnabled();
  await delayCatalogue(page);
  await field(page, "SQLite file").setInputFiles({
    name: "Damaged.db", mimeType: "application/octet-stream", buffer: Buffer.from("SQLite format 3\0garbage"),
  });
  await expect(button(page, "Open trip planner")).toBeEnabled();
  await finishCatalogue(page, "error");
  await expect(dialog(page).getByRole("alert")).toHaveText(/SQLite 3 database/);
  await button(page, "Open trip planner").click();
  await expect(button(page, "Vote for Lago di Braies")).toBeVisible();
});

test("an offline database opens from the queued catalogue refresh", async ({ page, drive }) => {
  await seedPlanner(page, drive.setup, true);
  await button(page, "Offline files").click();
  await page.evaluate(() => { document.documentElement.dataset.catalogue = "delay"; });
  await button(page, "Open offline database Trip planner v1 in My drive").click();
  await expect(page.locator("html")).toHaveAttribute("data-catalogue", "held");
  await page.evaluate(() => window.dispatchEvent(new Event("catalogue-change")));
  await finishCatalogue(page, "empty");
  await expect(button(page, "Vote for Lago di Braies")).toBeVisible();
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
});

test("a catalogue retry after an offline lookup fails leaves the file picker connected", async ({ page, drive }) => {
  await seedPlanner(page, drive.setup, true);
  await button(page, "Offline files").click();
  await page.evaluate(() => { document.documentElement.dataset.catalogue = "fail"; });
  await button(page, "Open offline database Trip planner v1 in My drive").click();
  await expect(dialog(page).getByRole("alert")).toHaveText("Catalogue unavailable");
  const choosing = page.waitForEvent("filechooser");
  await button(page, "Import SQLite").click();
  const picker = await choosing;
  await delayCatalogue(page);
  expect(await picker.element().evaluate(el => el.isConnected)).toBe(true);
  await finishCatalogue(page, "normal");
  await expect(button(page, "Open trip planner")).toBeEnabled();
  await picker.setFiles("tests/data/Music.sqlite");
  await expect(field(page, "Database name")).toHaveValue("Music");
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
});

test("a missing selection notice survives an empty catalogue until refresh finds it", async ({ page, drive }) => {
  await seedPlanner(page, drive.setup, true);
  await button(page, "Offline files").click();
  await page.evaluate(() => { document.documentElement.dataset.catalogue = "empty"; });
  await button(page, "Open offline database Trip planner v1 in My drive").click();
  const notice = dialog(page).getByRole("alert");
  await expect(notice).toContainText("isn’t listed");
  // Other sync events may arrive too. Keep every reply empty until the
  // manual refresh so a real change cannot clear the notice mid-assertion.
  await delayCatalogue(page);
  await finishCatalogue(page, "keep-empty");
  await expect(button(page, "Refresh databases")).toBeEnabled();
  await expect(notice).toContainText("isn’t listed");
  await page.evaluate(() => { delete document.documentElement.dataset.catalogue; });
  await button(page, "Refresh databases").click();
  await expect(button(page, "Open trip planner")).toBeEnabled();
  await expect(notice).toHaveCount(0);
});

async function delayCatalogue(page: Page) {
  await page.evaluate(() => {
    document.documentElement.dataset.catalogue = "delay";
    window.dispatchEvent(new Event("catalogue-change"));
  });
  await expect(page.locator("html")).toHaveAttribute("data-catalogue", "held");
}

async function finishCatalogue(page: Page, detail: "error" | "prepend" | "empty" | "keep-empty" | "normal") {
  await page.evaluate(detail => window.dispatchEvent(new CustomEvent("finish-catalogue", { detail })), detail);
}

async function controlCatalogue(page: Page) {
  // Hold a real read at the worker boundary. Only catalogue replies change.
  await inspectWorker(page);
  await page.addInitScript(() => {
    const Base = window.Worker;
    window.Worker = class extends Base {
      private reads = new Set<number>();
      postMessage(packet: WorkerMessage, options?: StructuredSerializeOptions | Transferable[]) {
        if ("request" in packet && packet.request.op === "sql" && packet.request.action.kind === "catalogue") {
          this.reads.add(packet.id);
        }
        super.postMessage(packet, Array.isArray(options) ? { transfer: options } : options);
      }
      constructor(...args: ConstructorParameters<typeof Worker>) {
        super(...args);
        window.addEventListener("catalogue-change", () => {
          this.dispatchEvent(new MessageEvent("message", { data: { event: { type: "changed" } } }));
        });
        this.addEventListener("message", event => {
          const { id, value } = event.data;
          if (!this.reads.delete(id) || !Array.isArray(value)) return;
          const state = document.documentElement.dataset;
          if (state.catalogue === "empty") event.data.value = [];
          if (state.catalogue === "fail") event.data.error = "Catalogue unavailable";
          if (state.catalogue === "prepend") value.unshift({ ...value[0], name: "Alpine" });
          if (state.catalogue !== "delay") return;
          event.stopImmediatePropagation();
          state.catalogue = "held";
          window.addEventListener("finish-catalogue", signal => {
            const mode = (signal as CustomEvent).detail;
            if (mode === "prepend") {
              state.catalogue = "prepend";
              value.unshift({ ...value[0], name: "Alpine" });
            }
            if (mode === "keep-empty") state.catalogue = "empty";
            if (mode === "empty" || mode === "keep-empty") event.data.value = [];
            if (mode === "error") event.data.error = "Late catalogue error";
            this.dispatchEvent(new MessageEvent("message", { data: event.data }));
          }, { once: true });
        });
      }
    };
  });
}
