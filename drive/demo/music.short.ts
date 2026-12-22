import { execFileSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import type { Page } from "@playwright/test";
import { button, bytes, dialog, field, heading, pair, sync } from "../tests/actions";
import { expect, register, test } from "../tests/fixtures";
import { both, chapter, close, hit, point, prepare, profile, shot, tap, type, wait } from "./film";
import { board, ConsoleView } from "./slate";

const scene = chapter(1, "SQLite across apps");
const chart = "SELECT artist, track, plays FROM rotation ORDER BY plays DESC";
const result = "SELECT plays, tags, notes FROM rotation\nWHERE track LIKE 'Low Water%';";
const allRows = (page: Page) => dialog(page).locator("tbody tr");
const merged = ["18", '["coast","folk","live","night","tide"]', "Intro. Dawn. Waves on tape. Take 2. Outro."];

function sqlite(path: string, sql: string) {
  return execFileSync(
    "sqlite3",
    ["-batch", "-init", "/dev/null", "-readonly", "-header", "-column", path, sql],
    { encoding: "utf8" },
  )
    .trimEnd()
    .split(/\r?\n/);
}

async function query(p: Page, sql: string, speed = 12) {
  await type(p, "SQL editor", sql, speed);
  await wait(500);
  await tap(p, "Run SQL");
}

test("Open a Rust app's SQLite file in Drive and read the merged export with sqlite3", async ({
  page,
  drive,
  browser,
}, info) => {
  // Pre-pair the two profiles. The full walkthrough shows the approval flow.
  await prepare(page);
  await register(page, drive.setup, "river");
  const tablet = await profile(browser, "pair");
  const terminal = await profile(browser, "board");
  try {
    await pair(page, tablet, drive.origin, "river");
    const paths = [page, tablet];
    const studio = [shot(page, "", "detail")];
    const term = new ConsoleView(terminal);
    const path = resolve("tests/data/Music.sqlite");
    const file = await readFile(path);
    const rows = sqlite(path, chart);
    expect(rows[2]).toMatch(/Low Water.*13/);
    await term.open("Music.sqlite", "Rust export   /   SQLite CLI");
    await scene(
      1,
      "Start with an existing file",
      "This music library came from a Rust app. Open it in ordinary SQLite. Low Water has thirteen plays.",
      board(terminal),
      async () => {
        await term.display('sqlite3 -readonly -header -column Music.sqlite "' + chart + '"', rows, {
          animate: true,
          pace: 210,
        });
        await term.focus(2, 2, 2060);
      },
    );

    await scene(
      2,
      "Import into Drive",
      "Choose App data, then import the SQLite file. Review the tables, the two-part track key and the view.",
      studio,
      async () => {
        await tap(page, "App data");
        const choice = page.waitForEvent("filechooser");
        await tap(page, "Import SQLite");
        await (await choice).setFiles(path);
        const schema = field(page, "Schema SQL");
        await expect(schema).toHaveValue(/CREATE VIEW rotation/);
        await point(schema);
        await wait(720);
        await schema.evaluate((el) => el.scrollTo({ top: el.scrollHeight, behavior: "smooth" }));
        await wait(1450);
        await tap(page, "Check schema");
      },
    );

    await scene(
      3,
      "Set the merge rules",
      "Choose a counter for plays, a set for tags, and collaborative text for notes. A SQLite file carries no merge rules.",
      studio,
      async () => {
        for (const [column, mode] of [
          ["plays", "counter"],
          ["tags", "set"],
          ["notes", "text"],
        ]) {
          const rule = field(page, "Merge rule for tracks." + column);
          await point(rule, 0.8);
          await rule.selectOption(mode);
          await wait(700);
        }
        await wait(700);
        await tap(page, "Import database");
        await expect(heading(page, "Music")).toBeVisible();
      },
    );

    await close(page);
    await sync(page);
    await Promise.all(
      paths.map(async (p) => {
        if (await button(p, "Open navigation").isVisible()) await button(p, "Open navigation").click();
        await button(p, "App data").click();
        await dialog(p).locator(".db-row").filter({ hasText: "Music" }).click();
        await expect(heading(p, "Review shared schema")).toBeVisible();
      }),
    );

    await scene(
      4,
      "Two paired browsers",
      "Drive encrypts the schema and rows before syncing. Each browser reviews the same rules before opening its own copy.",
      both(page, tablet),
      async () => {
        await Promise.all(
          paths.map(async (p) => {
            await tap(p, "Review merge rules");
            await wait(1100);
            await tap(p, "Open database");
            await expect(heading(p, "Music")).toBeVisible();
            await tap(p, "SQL");
          }),
        );
      },
    );

    await drive.stop();
    const offline = both(page, tablet, "Laptop   ·   Add two", "Tablet   ·   Add three");
    await scene(
      5,
      "Edit with the server stopped",
      "We stopped the server. Add two plays on the laptop and three on the tablet. Change a tag and a different end of the note on each device.",
      offline,
      async () => {
        await Promise.all(
          paths.map(async (p, i) => {
            const note = i ? "notes || ' Outro.'" : "'Intro. ' || notes";
            const statement = `UPDATE tracks SET plays = plays + ${i + 2},\n  tags = json_insert(tags,'$[#]','${i ? "tide" : "night"}'),\n  notes = ${note}\nWHERE album_id = 'jetty-01' AND track_no = 1;`;
            await query(p, statement, 18);
            await expect(dialog(p)).toContainText("Transaction saved");
            await point(dialog(p).getByText(/Transaction saved/));
            await wait(960);
          }),
        );
      },
    );

    await scene(
      6,
      "Check the local changes",
      "Query the same view. One browser has fifteen plays. The other has sixteen. Both work offline.",
      offline,
      async () => {
        await Promise.all(
          paths.map(async (p, i) => {
            await query(p, result);
            await expect(allRows(p).locator("td").first()).toHaveText(String(15 + i));
            await point(allRows(p).locator("td").first());
            await wait(1430);
          }),
        );
      },
    );

    // Wait out the real reconnect backoff off-camera. Both queries still
    // show their last local results until the user runs them again.
    await drive.start(false);
    for (const p of paths) {
      await expect(dialog(p).locator(".db-name")).toContainText("3 transactions", { timeout: 30000 });
      await expect(dialog(p).locator(".bar .status")).toHaveText("Synced");
    }
    await scene(
      7,
      "Reconnect and query again",
      "The host is back online. Rerun the query. Both copies now have eighteen plays, both new tags, and the complete note.",
      both(page, tablet),
      async () => {
        await Promise.all(
          paths.map(async (p) => {
            await tap(p, "Run SQL");
            await expect(allRows(p).locator("td")).toHaveText(merged);
            for (const cell of await allRows(p).locator("td").all()) {
              await point(cell);
              await wait(880);
            }
          }),
        );
      },
    );

    const copy = info.outputPath("Music.sqlite");
    await scene(
      8,
      "Export a standalone copy",
      "Export a regular SQLite database from the laptop. This copy contains plaintext, so keep it somewhere private.",
      studio,
      async () => {
        await query(page, "SELECT track, plays, tags, notes\nFROM rotation ORDER BY plays DESC;");
        await expect(allRows(page)).toHaveCount(4);
        const download = await bytes(page, () => hit(button(page, "Export SQLite")));
        await writeFile(copy, download.data, { flag: "wx", mode: 0o600 });
        await wait(940);
      },
    );
    const check = "PRAGMA integrity_check;";
    const references = "SELECT count(*) AS foreign_key_errors FROM pragma_foreign_key_check;";
    const saved = sqlite(copy, result);
    const valid = sqlite(copy, check);
    expect(valid.at(-1)).toEqual("ok");
    const foreign = sqlite(copy, references);
    expect(foreign.at(-1)?.trim()).toEqual("0");
    for (const value of merged) expect(saved.join("\n")).toContain(value);
    expect(file.equals(await readFile(path))).toBeTruthy();
    await term.open("Music.sqlite", "Merged export   /   SQLite CLI");
    await scene(
      9,
      "Verify outside Drive",
      "The SQLite command line reads the merged result. Its integrity and foreign key checks pass. You can try this with the sample in the Linux download.",
      board(terminal),
      async () => {
        const cmd = "sqlite3 -readonly -header -column Music.sqlite";
        const lines = [
          "sqlite> " + result.replace("\n", " "),
          ...saved,
          "",
          "sqlite> PRAGMA integrity_check;",
          ...valid,
          "",
          "sqlite> " + references,
          ...foreign,
        ];
        await term.display(cmd, lines, { animate: true, pace: 195 });
        await term.focus(3, 3, 1550);
        await term.focus(6, 8, 1100);
        await term.focus(11, 13, 1560);
      },
    );
  } finally {
    await tablet.close();
    await terminal.close();
  }
});
