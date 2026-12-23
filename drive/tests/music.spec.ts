import { writeFile } from "node:fs/promises";
import type { FileChooser, Page } from "@playwright/test";
import { button, bytes, dialog, field, heading, pair, screenshot, sync } from "./actions";
import { inspectWorker, expect, register, test } from "./fixtures";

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
  // Delay the response, keeping both the actual input event and the read.
  await inspectWorker(page);
  await page.addInitScript(() => {
    const Base = window.Worker;
    window.Worker = class extends Base {
      constructor(...args: ConstructorParameters<typeof Worker>) {
        super(...args);
        let waiting = false;
        this.addEventListener("message", (event: MessageEvent) => {
          if (!waiting || !Array.isArray(event.data?.value)) return;
          waiting = false;
          event.stopImmediatePropagation();
          window.addEventListener(
            "finish-catalogue",
            () => {
              this.dispatchEvent(new MessageEvent("message", { data: event.data }));
            },
            { once: true },
          );
          document.documentElement.dataset.catalogue = "held";
        });
        window.addEventListener(
          "delay-catalogue",
          () => {
            waiting = true;
            this.dispatchEvent(new MessageEvent("message", { data: { event: { type: "changed" } } }));
          },
          { once: true },
        );
      }
    };
  });
  await register(page, drive.setup, "marlo");
  await button(page, "App data").click();
  const choosing = page.waitForEvent("filechooser");
  await button(page, "Import SQLite").click();
  const picker = await choosing;
  await page.evaluate(() => window.dispatchEvent(new Event("delay-catalogue")));
  await expect(page.locator("html")).toHaveAttribute("data-catalogue", "held");
  await picker.setFiles("tests/data/Music.sqlite");
  await page.evaluate(() => window.dispatchEvent(new Event("finish-catalogue")));
  await expect(field(page, "Schema SQL")).toHaveValue(/CREATE VIEW rotation/);
  await expect(field(page, "Database name")).toHaveValue("Music");
});
