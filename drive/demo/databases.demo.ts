import type { Locator, Page } from "@playwright/test";
import { credentials, expect, inspectWorker, register, test, type Instance } from "../tests/fixtures";
import {
  action,
  button,
  bytes,
  clearCache,
  createLink,
  dialog,
  field,
  heading,
  newFolder,
  open,
  pair,
  signOut,
  sync,
} from "../tests/actions";
import {
  both,
  chapter,
  close,
  hit,
  home,
  point,
  prepare,
  profile,
  rehearse,
  shot,
  tap,
  type,
  wait,
} from "./film";

const planner = chapter(9, "Trip planner");
const schema = chapter(10, "Your own schema");
const merge = chapter(11, "Merging and recovery");
const offline = chapter(12, "Offline and private");

const detail = (p: Page) => [shot(p, "", "detail")];
const table = (p: Page) => dialog(p).locator("tbody");
const cells = (p: Page) => table(p).locator("td");
const conflicts = (p: Page) => dialog(p).getByRole("button", { name: /^Conflicts/ });
const lake = (p: Page) => button(p, "Vote for Lago di Braies");
const status = (p: Page) => dialog(p).locator(".bar .status");
const settled = (p: Page) => expect(status(p)).toHaveText("Synced", { timeout: 30000 });
const together = (a: Page, b: Page, f: (p: Page, i: number) => Promise<unknown>) =>
  Promise.all([a, b].map(f));

async function center(target: Locator) {
  await target.evaluate(
    (node, instant) =>
      node.scrollIntoView({
        block: "center",
        inline: "nearest",
        behavior: instant ? "instant" : "smooth",
      }),
    rehearse,
  );
  await wait(580);
}

async function app(p: Page) {
  if (await button(p, "Open navigation").isVisible()) await tap(p, "Open navigation");
  await tap(p, "App data");
  await expect(heading(p, "Databases")).toBeVisible();
}

async function select(p: Page, label: string, kind: string) {
  const control = field(p, label);
  await point(control, 0.8);
  await control.selectOption(kind);
  await expect(control).toHaveValue(kind);
  await wait(405);
}

async function sql(p: Page, statement: string, speed = 19) {
  await tap(p, "SQL", 195);
  await type(p, "SQL editor", statement, speed);
  await tap(p, "Run SQL");
}

async function saved(p: Page) {
  await expect(dialog(p)).toContainText("Transaction saved");
}

async function openPlanner(p: Page, create = false) {
  await app(p);
  await tap(p, create ? "Try trip planner" : "Open trip planner");
  await expect(lake(p)).toBeVisible();
}

async function newDatabase(p: Page, name: string, ddl: string) {
  await tap(p, "New database");
  await type(p, "Database name", name);
  await type(p, "Schema SQL", ddl, 0);
  await center(field(p, "Schema SQL"));
}

async function openCustom(p: Page, name: string) {
  await app(p);
  await hit(dialog(p).locator(".db-row").filter({ hasText: name }));
  await tap(p, "Review merge rules");
  await tap(p, "Open database");
  await expect(button(p, "Insert row")).toBeVisible();
}

// Stop the test host too. Browser offline mode by itself can leave an
// already connected notification socket alive. Pairing happens off camera.
async function disconnect(drive: Instance, ...pages: Page[]) {
  await drive.stop();
  await Promise.all(pages.map((p) => p.context().setOffline(true)));
}

async function reconnect(drive: Instance, ...pages: Page[]) {
  await drive.start(false);
  await Promise.all(pages.map((p) => p.context().setOffline(false)));
}

test("09 · Trip planner", async ({ page, drive, browser }) => {
  await prepare(page);
  await register(page, drive.setup, "marin");
  const tablet = await profile(browser, "pair");
  try {
    await planner(
      1,
      "An app inside Drive",
      "Open App data and try the trip planner. Each stop, vote and packing list lives in an encrypted SQLite database.",
      page,
      async () => {
        await openPlanner(page, true);
        await expect(lake(page)).toContainText("4 votes");
        await point(lake(page));
        await wait(620);
      },
    );

    await close(page);
    await sync(page);
    await pair(page, tablet, drive.origin, "marin", "Trip tablet");
    await together(page, tablet, async (p) => {
      await openPlanner(p);
      await expect(lake(p)).toContainText("4 votes");
    });
    await disconnect(drive, page, tablet);
    const screens = both(page, tablet);

    await planner(
      2,
      "Two offline votes",
      "Both devices start with four votes for the lake. The server is stopped. Each traveler adds a vote, and each sees five.",
      screens,
      async () => {
        for (const p of [page, tablet]) {
          await hit(lake(p), 700);
          await expect(lake(p)).toContainText("5 votes");
        }
      },
    );

    await planner(
      3,
      "Two sets of tags",
      "The laptop adds a ridge hike. The tablet removes the lake tag and adds kayaking. Both keep photography.",
      screens,
      async () => {
        await together(page, tablet, async (p, i) => {
          await tap(p, "Edit stop");
          await type(
            p,
            "Tags, separated by commas",
            i ? "photography, kayak" : "lake, photography, ridge",
            57,
          );
        });
      },
    );

    await planner(
      4,
      "Edit the same note",
      "Now add a reminder at each end of the same note. Save both edits while the devices are still apart.",
      screens,
      async () => {
        await together(page, tablet, async (p, i) => {
          const note = field(p, "Notes");
          await hit(note, 100);
          await note.press(i ? "Control+End" : "Control+Home");
          await note.pressSequentially(i ? " Bring boots." : "First light. ", { delay: rehearse ? 0 : 72 });
          await tap(p, "Save stop", 700);
          await expect(dialog(p).locator(".notes")).toContainText(i ? "Bring boots." : "First light.");
        });
      },
    );

    // Let the background clients reconnect between shots. The network retry
    // interval varies, so begin the comparison when both copies have arrived.
    await reconnect(drive, page, tablet);
    await together(page, tablet, async (p) => {
      await expect(lake(p)).toContainText("6 votes", { timeout: 30000 });
      await settled(p);
    });
    await planner(
      5,
      "Six votes and one note",
      "Once the devices reconnect, both show six votes, three tags, and the original note with both reminders.",
      screens,
      async () => {
        await together(page, tablet, async (p) => {
          await point(lake(p));
          await wait(740);
          await point(dialog(p).locator(".tags").first(), 0.8);
          await wait(720);
          const notes = dialog(p).locator(".notes");
          await expect(notes).toHaveText(
            "First light. Meet at the boathouse before the first boats go out. Bring boots.",
          );
          await expect(dialog(p).locator(".tags span")).toHaveText(["kayak", "photography", "ridge"]);
          await center(notes);
          await point(notes, 0.78);
        });
        await wait(1080);
      },
    );

    await planner(
      6,
      "Query the itinerary",
      "Pack the water bottle, then query the same itinerary in SQL. The lake now has six votes and two items packed.",
      page,
      async () => {
        await hit(field(page, "Water bottle"));
        await expect(field(page, "Water bottle")).toBeChecked();
        await tap(page, "SQL");
        await tap(page, "Run SQL");
        const result = table(page).locator("tr").filter({ hasText: "Lago di Braies" });
        await expect(result.locator("td")).toHaveText(["Lago di Braies", "1", "6", "2", "3"]);
        await center(result);
        await point(result, 0.53);
      },
    );

    await planner(
      7,
      "Try a merge",
      "On a single device, choose Try a merge. Two copies of a new stop propose different names, votes, tags and notes.",
      page,
      async () => {
        await tap(page, "Try a merge");
        await point(button(page, "Run merge"));
        await wait(900);
        await tap(page, "Run merge");
        const result = dialog(page).locator(".result");
        await expect(result).toContainText("Early start. Meet by the trail. Pack water.");
        await expect(result.locator("b")).toHaveText(["5 votes", "hike", "lake"]);
        await center(result);
      },
    );

    await planner(
      8,
      "Choose a name",
      "The votes add up to five. Both names survived too. Choose Dawn walk and keep the contributions from each traveler.",
      page,
      async () => {
        await tap(page, "Review names");
        const options = dialog(page).locator(".option");
        await expect(options).toHaveCount(2);
        await center(dialog(page).locator(".options"));
        await hit(options.filter({ hasText: "Dawn walk" }).getByRole("button"));
        await expect(heading(page, "No unresolved conflicts")).toBeVisible();
        await tap(page, "Planner");
        await hit(dialog(page).locator(".stop").filter({ hasText: "Dawn walk" }));
        await expect(button(page, "Vote for Dawn walk")).toContainText("5 votes");
        await expect(dialog(page).locator(".notes")).toHaveText(
          "Early start. Meet by the trail. Pack water.",
        );
        await center(dialog(page).locator(".notes"));
      },
    );
  } finally {
    await tablet.close();
  }
});

const fieldLog = `CREATE TABLE observations (
  site TEXT, number INTEGER, note TEXT, birds INTEGER DEFAULT 1,
  sample BLOB, PRIMARY KEY (site, number)
) STRICT, WITHOUT ROWID;
CREATE TABLE visits (site TEXT PRIMARY KEY, total INTEGER) STRICT;
CREATE TRIGGER count_visits AFTER INSERT ON observations BEGIN
  INSERT INTO visits VALUES (new.site, 1)
    ON CONFLICT(site) DO UPDATE SET total = total + 1;
END;`;

async function fieldLogRules(p: Page) {
  await tap(p, "Check schema");
  await select(p, "Merge rule for observations.note", "text");
  await select(p, "Merge rule for observations.birds", "counter");
  await select(p, "Merge rule for visits.total", "counter");
}

async function typed(p: Page, name: string, kind: string, value: string) {
  await select(p, "Type of " + name, kind);
  await type(p, "Value of " + name, value, 48);
}

test("10 · Your own schema", async ({ page, drive }) => {
  await prepare(page);
  await register(page, drive.setup, "alden");
  await app(page);
  const closeUp = detail(page);
  const maxInteger = "9223372036854775807";
  const join = `SELECT site, note, number, hex(sample) AS bytes, total AS visits
FROM observations JOIN visits USING (site);`;
  const values = ["North marsh", "Heron in flight", maxInteger, "00ABFF", "1"];

  await schema(
    1,
    "Build a field log",
    "Start a field log with two tables. Our trigger counts visits to a site whenever we record a new observation.",
    closeUp,
    async () => {
      await newDatabase(page, "Field log", fieldLog);
      await expect(field(page, "Schema SQL")).toHaveValue(fieldLog);
      await point(field(page, "Schema SQL"), 0.75);
      await wait(930);
    },
  );

  await schema(
    2,
    "Choose how columns merge",
    "Use collaborative text for the note. Make birds and visits counters so each device can contribute to the totals.",
    page,
    async () => {
      await fieldLogRules(page);
      await tap(page, "Create database");
      await expect(button(page, "Insert row")).toBeEnabled();
    },
  );

  await schema(
    3,
    "An exact integer",
    "The site and observation number form a key together. Enter the largest signed integer that SQLite can store.",
    closeUp,
    async () => {
      await tap(page, "Insert row");
      await typed(page, "site", "TEXT", "North marsh");
      await typed(page, "number", "INTEGER", maxInteger);
      await expect(field(page, "Value of number")).toHaveValue(maxInteger);
    },
  );

  await schema(
    4,
    "Store binary data",
    "Record a heron in flight. Keep the default count of one and enter three sample bytes in hexadecimal.",
    closeUp,
    async () => {
      await typed(page, "note", "TEXT", "Heron in flight");
      await expect(field(page, "Type of birds")).toHaveValue("DEFAULT");
      await typed(page, "sample", "BLOB", "00abff");
      await tap(page, "Save row");
      await expect(table(page)).toContainText(maxInteger);
      await expect(table(page)).toContainText("Heron in flight");
      await center(table(page));
    },
  );

  await schema(
    5,
    "Check the trigger",
    "Join the two tables. The trigger recorded one visit, the number kept every digit, and the three bytes came back intact.",
    closeUp,
    async () => {
      await sql(page, join);
      await expect(cells(page)).toHaveText(values);
      await center(table(page));
      await point(cells(page).nth(2));
      await wait(620);
      await point(cells(page).last());
    },
  );

  let exported: Buffer;
  await schema(
    6,
    "A portable copy",
    "Export the visible rows and schema as a regular SQLite file. Keep this file private, because the export is unencrypted.",
    page,
    async () => {
      const file = await bytes(page, () => tap(page, "Export SQLite"));
      expect(file.name).toBe("Field log.sqlite");
      expect(file.data.subarray(0, 16).toString()).toBe("SQLite format 3\0");
      expect(file.data.includes("Heron in flight")).toBe(true);
      exported = file.data;
      await expect(dialog(page)).toContainText("unencrypted SQLite file");
      await center(dialog(page).getByText(/Exported the visible/));
      await wait(740);
      await tap(page, "All databases");
      await expect(button(page, "Import SQLite")).toBeEnabled();
    },
  );

  await schema(
    7,
    "Import and inspect",
    "Import that file under a new name. Review its SQL and choose merge rules again. SQLite files don’t carry those rules.",
    page,
    async () => {
      const chooser = page.waitForEvent("filechooser");
      await tap(page, "Import SQLite");
      await (
        await chooser
      ).setFiles({ name: "Marsh archive.sqlite", mimeType: "application/vnd.sqlite3", buffer: exported });
      await expect(field(page, "Schema SQL")).toHaveValue(/CREATE TRIGGER count_visits/);
      await center(field(page, "Schema SQL"));
      await wait(780);
      await fieldLogRules(page);
      await tap(page, "Import database");
      await expect(heading(page, "Marsh archive")).toBeVisible();
      await expect(table(page)).toContainText(maxInteger);
    },
  );
  await sql(page, join, 0);
  await expect(cells(page)).toHaveText(values);
  await tap(page, "Schema");

  await schema(
    8,
    "Map rows into version two",
    "Now build a smaller table for a field report. The copy query reads the earlier version and measures each sample.",
    page,
    async () => {
      await tap(page, "New schema version");
      await type(
        page,
        "New schema SQL",
        `CREATE TABLE reports (
  site TEXT, number INTEGER,
  note TEXT, birds INTEGER, bytes INTEGER,
  PRIMARY KEY (site, number)
) STRICT;`,
        0,
      );
      await type(
        page,
        "Copy SQL",
        `INSERT INTO reports
  SELECT site, number, note,
         birds, length(sample)
  FROM previous.observations;`,
        0,
      );
      await center(field(page, "Copy SQL"));
      await point(field(page, "Copy SQL"), 0.54);
      await wait(800);
    },
  );

  await schema(
    9,
    "Preview before saving",
    "Preview the migration locally. The sample now shows a length of three bytes. Nothing has been published for version two yet.",
    page,
    async () => {
      await tap(page, "Check new schema");
      await select(page, "Merge rule for reports.note", "text");
      await select(page, "Merge rule for reports.birds", "counter");
      await tap(page, "Preview migration");
      await expect(heading(page, "Migration preview")).toBeVisible();
      await expect(cells(page)).toHaveText(["North marsh", maxInteger, "Heron in flight", "1", "3"]);
      await center(table(page));
      await point(cells(page).last());
    },
  );

  await schema(
    10,
    "Keep the source version",
    "Save the report as version two. The catalogue still lists version one, and each version has its own history.",
    page,
    async () => {
      await tap(page, "Save version 2");
      await expect(table(page)).toContainText("Heron in flight");
      await tap(page, "All databases");
      const copies = dialog(page).locator(".db-row").filter({ hasText: "Marsh archive" });
      await expect(copies).toHaveCount(2);
      for (const version of ["v1", "v2"]) {
        const entry = copies.filter({ hasText: "Schema " + version });
        await expect(entry).toBeVisible();
        await point(entry, 0.52);
        await wait(580);
      }
    },
  );
});

const census = `CREATE TABLE sightings (
  id INTEGER PRIMARY KEY,
  species TEXT NOT NULL,
  count INTEGER NOT NULL CHECK (count <= 12)
) STRICT;`;
const totals = "SELECT species, count FROM sightings ORDER BY species;";

async function showConflicts(p: Page) {
  await hit(conflicts(p));
  await expect(dialog(p).locator(".option")).toHaveCount(2, { timeout: 30000 });
}

test("11 · Merging and recovery", async ({ page, drive, browser }) => {
  await prepare(page);
  await register(page, drive.setup, "linden");
  const tablet = await profile(browser, "pair");
  // Playwright's per-context network switch requires a dedicated worker.
  await inspectWorker(tablet);
  const screens = both(page, tablet);
  try {
    await app(page);
    await newDatabase(page, "Bird count", census);
    await tap(page, "Check schema");
    await select(page, "Merge rule for sightings.count", "counter");
    await tap(page, "Create database");
    await sql(page, "INSERT INTO sightings VALUES (1, 'Wood thrush', 10);", 0);
    await saved(page);
    await close(page);
    await sync(page);
    await pair(page, tablet, drive.origin, "linden", "Field tablet");
    await together(page, tablet, async (p) => {
      await openCustom(p, "Bird count");
      await expect(table(p)).toContainText("Wood thrush");
      await settled(p);
    });

    await disconnect(drive, page, tablet);
    await merge(
      1,
      "Two observations, one key",
      "Two teams count egrets in separate parts of the marsh. Offline, they both pick the same key for their new row.",
      screens,
      async () => {
        await together(page, tablet, async (p, i) => {
          await sql(p, "INSERT INTO sightings\nVALUES (2, 'Egret', " + (i + 2) + ");", 30);
          await saved(p);
          await tap(p, "Tables");
          const row = table(p).locator("tr").last();
          await expect(row.locator("td:not(.control)")).toHaveText(["2", "Egret", String(i + 2)]);
        });
      },
    );
    await reconnect(drive, page, tablet);
    await together(page, tablet, async (p) => {
      await showConflicts(p);
      await settled(p);
    });
    await disconnect(drive, page, tablet);
    await merge(
      2,
      "Opposite choices",
      "Drive keeps both observations for review. While disconnected again, each team chooses its own count as the one to keep.",
      screens,
      async () => {
        await together(page, tablet, async (p, i) => {
          const option = dialog(p)
            .locator(".option")
            .filter({
              has: p.locator(".values > div:last-child bdi", { hasText: String(i + 2) }),
            });
          await expect(option.locator(".values bdi").last()).toHaveText(String(i + 2));
          await point(option.getByRole("button"));
          await wait(950);
          await hit(option.getByRole("button"));
          await expect(heading(p, "No unresolved conflicts")).toBeVisible();
        });
      },
    );
    await reconnect(drive, page, tablet);
    await together(page, tablet, async (p) => {
      await expect(button(p, "Combine rows")).toBeVisible({ timeout: 30000 });
      await expect(dialog(p).locator(".option")).toHaveCount(2);
    });

    await merge(
      3,
      "Combine both counts",
      "The choices disagree, so the conflict reopens. The teams counted different birds. Combine their observations to get five egrets.",
      page,
      async () => {
        await tap(page, "Combine rows");
        await wait(770);
        await tap(page, "Confirm combination");
        await expect(heading(page, "No unresolved conflicts")).toBeVisible();
        await tap(page, "Tables");
        await expect(table(page).locator("tr").last().locator("td").last()).toHaveText("5");
        await settled(page);
        await point(table(page).locator("tr").last().locator("td").last());
      },
    );
    await expect(heading(tablet, "No unresolved conflicts")).toBeVisible({ timeout: 30000 });
    await tap(tablet, "Tables");
    await together(page, tablet, async (p) => {
      await settled(p);
      await expect(table(p).locator("tr").last()).toContainText("Egret");
    });

    await disconnect(drive, page, tablet);
    await merge(
      4,
      "Two birds over the limit",
      "Each team adds two to the thrush count of ten. Both also record a different species under key three.",
      screens,
      async () => {
        await together(page, tablet, async (p, i) => {
          const species = i ? "Song sparrow" : "Black duck";
          await sql(
            p,
            "UPDATE sightings SET count = count + 2 WHERE id = 1;\n" +
              "INSERT INTO sightings VALUES (3, '" +
              species +
              "', 1);",
            20,
          );
          await saved(p);
          await tap(p, "Tables");
          await expect(table(p).locator("tr").first().locator("td").last()).toHaveText("12");
          await expect(table(p)).toContainText(species);
        });
      },
    );
    await reconnect(drive, page, tablet);
    await together(page, tablet, async (p) => {
      await showConflicts(p);
      await expect(button(p, "Repair row")).toBeVisible({ timeout: 30000 });
      await expect(button(p, "Keep both rows")).toBeVisible();
    });

    await merge(
      5,
      "Repair a hidden row",
      "Fourteen breaks our limit of twelve. The row stays available for repair. After checking the count, correct it to twelve.",
      page,
      async () => {
        await tap(page, "Repair row");
        const count = field(page, "Value of count");
        await expect(count).toHaveValue("14");
        await center(count);
        await wait(780);
        await type(page, "Value of count", "12", 140);
        await tap(page, "Save repair");
        await expect(button(page, "Repair row")).toHaveCount(0);
      },
    );

    await merge(
      6,
      "Keep both rows",
      "The duck and the sparrow are separate sightings. Give one a free key and leave the other at key three.",
      page,
      async () => {
        await center(button(page, "Keep both rows"));
        await tap(page, "Keep both rows");
        await expect(field(page, "Value of id")).toHaveValue("3");
        await type(page, "Value of id", "4");
        await tap(page, "Move current row");
        await expect(heading(page, "No unresolved conflicts")).toBeVisible();
      },
    );

    await merge(
      7,
      "Check the result",
      "Run the same query on both devices. Each now lists four species, including five egrets and twelve wood thrushes.",
      screens,
      async () => {
        await together(page, tablet, async (p) => {
          await expect(heading(p, "No unresolved conflicts")).toBeVisible({ timeout: 30000 });
          await sql(p, totals);
          await expect(cells(p)).toHaveText([
            "Black duck",
            "1",
            "Egret",
            "5",
            "Song sparrow",
            "1",
            "Wood thrush",
            "12",
          ]);
          await center(table(p));
          await point(table(p).locator("tr").nth(1));
          await settled(p);
        });
      },
    );
    const position = dialog(page).locator(".db-name span");
    const transactions = Number((await position.innerText()).match(/(\d+) transactions/)![1]) + 2;
    await disconnect(drive, page, tablet);

    await merge(
      8,
      "An edit races a deletion",
      "The laptop removes the egret entry. The tablet is offline and changes that same count to seven. The deletion reaches the server first.",
      screens,
      async () => {
        await together(page, tablet, async (p, i) => {
          const statement = i
            ? "UPDATE sightings SET count = 7 WHERE id = 2;"
            : "DELETE FROM sightings WHERE id = 2;";
          await sql(p, statement, 30);
          await saved(p);
          await tap(p, "Tables");
          if (i) {
            await expect(table(p).locator("tr").filter({ hasText: "Egret" }).locator("td").last()).toHaveText(
              "7",
            );
          } else {
            await expect(table(p)).not.toContainText("Egret");
            await expect(table(p).locator("tr")).toHaveCount(3);
          }
        });
      },
    );

    await reconnect(drive, page);
    // The laptop must receive its acknowledgement while the tablet is
    // still offline. Check both the increment and the merged row count.
    await settled(page);
    await expect(position).toContainText("3 rows · " + (transactions - 1) + " transactions");
    await tablet.context().setOffline(false);
    await settled(tablet);
    await expect(position).toContainText("3 rows · " + transactions + " transactions", { timeout: 30000 });
    await merge(
      9,
      "Merged history",
      "Open the last verified change. The merged view includes the earlier deletion, so the egret is missing from the result.",
      page,
      async () => {
        await tap(page, "History");
        await expect(dialog(page)).toContainText(transactions + " verified");
        await expect(button(page, "Merged")).toHaveAttribute("aria-pressed", "true");
        await type(page, "Historical query", totals);
        await tap(page, "Run query");
        await expect(cells(page)).toHaveText(["Black duck", "1", "Song sparrow", "1", "Wood thrush", "12"]);
        await center(table(page));
      },
    );

    await merge(
      10,
      "As written",
      "Switch to As written. The tablet saw seven egrets. Export that copy to recover the count without changing the live database.",
      page,
      async () => {
        await tap(page, "As written");
        const egret = table(page).locator("tr").filter({ hasText: "Egret" });
        await expect(egret.locator("td")).toHaveText(["Egret", "7"]);
        await center(egret);
        await point(egret, 0.64);
        await wait(850);
        const copy = await bytes(page, () => tap(page, "Export this copy"));
        expect(copy.name).toMatch(/-device\.sqlite$/);
        expect(copy.data.includes("Egret")).toBe(true);
      },
    );
    await sql(page, totals, 0);
    await expect(cells(page)).toHaveText(["Black duck", "1", "Song sparrow", "1", "Wood thrush", "12"]);
  } finally {
    await tablet.close();
  }
});

// Creating and immediately revoking a temporary share promotes this folder
// to its own space. No link, confirmation or pairing screen goes on camera.
async function independentSpace(p: Page, label: string) {
  await newFolder(p, label);
  await createLink(p, label);
  await action(p, label, "Share");
  await button(p, "Revoke link").click();
  await button(p, "Confirm removal").click();
  await expect(button(p, "Create view-only link")).toBeEnabled();
  await close(p);
  await open(p, label).click();
  await expect(heading(p, label)).toBeVisible();
}

test("12 · Offline and private · A pinned database", async ({ page, drive, context, browser }) => {
  await prepare(page);
  await register(page, drive.setup, "finley");
  await independentSpace(page, "Field research");
  await app(page);
  const ddl = "CREATE TABLE recordings (site TEXT PRIMARY KEY, species TEXT, sample BLOB) STRICT;";
  const species = "Western meadowlark";
  const query = "SELECT species, length(sample) AS bytes FROM recordings;";
  await newDatabase(page, "Field recordings", ddl);
  await tap(page, "Check schema");
  await tap(page, "Create database");
  await sql(page, "INSERT INTO recordings VALUES ('Ridge', 'Western meadowlark', randomblob(1572864));", 0);
  await saved(page);
  await settled(page);
  await sql(page, query, 0);
  await expect(cells(page)).toHaveText([species, "1572864"]);

  await offline(
    1,
    "Pin a database",
    "This field log includes a large binary sample. Keep the database offline to protect this version from ordinary cache eviction.",
    page,
    async () => {
      await tap(page, "Keep database offline");
      await expect(button(page, "Remove offline database")).toBeEnabled();
      await tap(page, "Schema");
      const copy = dialog(page).getByRole("region", { name: "Offline copy" });
      await expect(copy).toContainText("Available offline");
      await expect(copy).toContainText(/events? · .* MB of data/);
      await center(copy);
      await point(copy, 0.43);
    },
  );

  await close(page);
  await sync(page);
  await signOut(page);
  expect(await clearCache(page, species)).toBeGreaterThan(1);
  await page.reload();
  await credentials(page, "finley", false);
  await expect(heading(page, "My drive")).toBeVisible();
  await expect(button(page, "Upload")).toBeEnabled();
  const chunkReads: string[] = [];
  context.on("request", (r) => {
    if (new URL(r.url()).pathname.endsWith("/chunks/read")) chunkReads.push(r.method());
  });
  await context.setOffline(true);
  try {
    await expect(button(page, "Sync details")).toHaveText("Offline");
    await offline(
      2,
      "Open after cache eviction",
      "We cleared the ordinary cache, signed back in, then disconnected. Offline files still lists the database. Review its schema before opening it.",
      page,
      async () => {
        await tap(page, "Offline files");
        const entry = button(page, "Open offline database Field recordings v1 in Field research");
        await expect(entry).toContainText("Available offline");
        await hit(entry, 670);
        await expect(field(page, "Schema SQL")).toHaveValue(ddl);
        await tap(page, "Review merge rules", 660);
        await tap(page, "Open database");
        await expect(status(page)).toHaveText("Offline");
        await expect(table(page)).toContainText(species);
      },
    );

    await offline(
      3,
      "Read and edit offline",
      "Measure the sample, then correct the species while offline. The byte count stays the same and the edit waits for a connection.",
      page,
      async () => {
        await sql(page, query);
        await expect(cells(page)).toHaveText([species, "1572864"]);
        await center(table(page));
        await wait(680);
        await sql(page, "UPDATE recordings SET species = 'Eastern meadowlark';\n" + query, 0);
        await expect(cells(page)).toHaveText(["Eastern meadowlark", "1572864"]);
        await expect(status(page)).toHaveText("Offline");
        await center(table(page));
        expect(chunkReads).toHaveLength(0);
      },
    );
  } finally {
    await context.setOffline(false);
  }
  await settled(page);
  await close(page);
  await expect(button(page, "Sync details")).toHaveText("Synced", { timeout: 30000 });
  await expect(page.getByRole("alert")).toHaveCount(0);
  await sync(page);
  await hit(button(page, "Open offline database Field recordings v1 in Field research"));
  await tap(page, "Review merge rules");
  await tap(page, "Open database");
  await sql(page, query, 0);
  await expect(cells(page)).toHaveText(["Eastern meadowlark", "1572864"]);
  await close(page);

  // A newly paired client has no copy of the pin or the original outbox.
  // Opening the database here verifies that the offline edit reached the host.
  const fresh = await profile(browser);
  try {
    await pair(page, fresh, drive.origin, "finley", "Field review");
    await sync(fresh);
    await open(fresh, "Field research").click();
    await expect(heading(fresh, "Field research")).toBeVisible();
    await openCustom(fresh, "Field recordings");
    await sql(fresh, query, 0);
    await expect(cells(fresh)).toHaveText(["Eastern meadowlark", "1572864"]);
  } finally {
    await fresh.close();
  }
});

// The camera is stopped for the complete invitation and identity-check flow.
// Compare the two actual confirmation codes before granting reader access.
async function grantReader(owner: Page, guest: Page) {
  await button(owner, "Create invitation").click();
  const link = await field(owner, "Private invitation").inputValue();
  await button(owner, "Manage access").click();
  if (await button(guest, "Open navigation").isVisible()) await button(guest, "Open navigation").click();
  await button(guest, "Shared").click();
  await button(guest, "Open invitation").click();
  await field(guest, "Invitation link").fill(link);
  await button(guest, "Check invitation").click();
  await button(guest, "Accept invitation").click();
  const check = await dialog(guest).locator("code").innerText();
  await button(guest, "Done").click();
  await button(owner, "Refresh access").click();
  await button(owner, "Review request").click();
  expect(check.length > 0 && (await dialog(owner).locator("code").first().innerText()) === check).toBe(true);
  await button(owner, "Grant access").click();
  await expect(field(owner, "Member permission")).toHaveValue("reader");
  await close(owner);
  await sync(owner);
  await sync(guest);
  await open(guest, "Excursions").click();
  await app(guest);
  await expect(dialog(guest)).toContainText("View only");
  await expect(button(guest, "Open trip planner")).toHaveCount(0);
  await expect(button(guest, "New database")).toHaveCount(0);
}

test("12 · Offline and private · A grant without history", async ({ page, drive, browser }) => {
  await prepare(page);
  await register(page, drive.setup, "darwin");
  const guest = await profile(browser);
  const tablet = await profile(browser);
  // This tablet stays disconnected when the host returns for the other profiles.
  await inspectWorker(tablet);
  const trip = "Excursions";
  const privateNote = "Private plans for Sunday";
  const lakeQuery = "SELECT name, votes, notes FROM stops WHERE id = 'lake';";
  try {
    await register(guest, drive.invite(), "cora");
    await independentSpace(page, trip);
    await openPlanner(page, true);
    await hit(lake(page));
    await expect(lake(page)).toContainText("5 votes");
    await close(page);
    await sync(page);
    await home(page);
    await pair(page, tablet, drive.origin, "darwin", "Trail tablet");
    await sync(tablet);
    await open(tablet, trip).click();
    await expect(heading(tablet, trip)).toBeVisible();
    await openPlanner(tablet);
    await disconnect(drive, tablet);

    await offline(
      4,
      "An offline edit",
      "Back in the trip planner, five votes have synced. A tablet goes offline, adds a sixth vote and writes a private note.",
      tablet,
      async () => {
        await hit(lake(tablet));
        await expect(lake(tablet)).toContainText("6 votes");
        await sql(tablet, "UPDATE stops\nSET notes = '" + privateNote + "'\nWHERE id = 'lake';");
        await saved(tablet);
        await tap(tablet, "Planner");
        await expect(dialog(tablet).locator(".notes")).toHaveText(privateNote);
        await center(dialog(tablet).locator(".notes"));
      },
    );
    await drive.start(false);
    await sync(page);
    await action(page, trip, "Share");
    await offline(
      5,
      "An invitation without history",
      "Before that tablet reconnects, the owner invites Cora to view the trip. Turn off version history for this invitation.",
      page,
      async () => {
        await type(page, "Username or email", "cora", 105);
        await expect(field(page, "Permission")).toHaveValue("reader");
        const history = field(page, "Include version history");
        await expect(history).toBeChecked();
        await hit(history, 730);
        await expect(history).not.toBeChecked();
        await point(dialog(page).locator("#history-help"), 0.88);
      },
    );
    await grantReader(page, guest);
    await open(page, trip).click();
    await openPlanner(page);
    await expect(button(page, "Share current rows")).toBeEnabled();

    await offline(
      6,
      "Publish current rows",
      "Cora starts with an empty catalogue. The owner reviews the earlier copy, then explicitly shares the visible rows and schema.",
      both(page, guest, "Owner", "Cora · Viewer"),
      async () => {
        await expect(dialog(guest)).toContainText("No databases have been shared here.");
        await tap(page, "Share current rows", 800);
        await tap(page, "Confirm sharing");
        await expect(dialog(page)).toContainText("Current members can now find this database");
        await tap(guest, "Refresh databases");
        await expect(button(guest, "Open trip planner")).toBeEnabled({ timeout: 30000 });
      },
    );
    await close(page);
    await sync(page);

    await offline(
      7,
      "Read-only access",
      "Cora sees five votes and the original note. She can query the data, but the vote button is disabled.",
      guest,
      async () => {
        await tap(guest, "Open trip planner");
        await expect(lake(guest)).toBeDisabled();
        await expect(lake(guest)).toContainText("5 votes");
        await expect(button(guest, "Edit stop")).toHaveCount(0);
        await point(lake(guest));
        await wait(820);
        await sql(guest, lakeQuery);
        await expect(cells(guest)).toHaveText([
          "Lago di Braies",
          "5",
          "Meet at the boathouse before the first boats go out.",
        ]);
        await expect(status(guest)).toHaveText("View only");
        await center(table(guest));
      },
    );
    await tablet.context().setOffline(false);
    await expect(button(tablet, "Review drafts")).toBeVisible({ timeout: 30000 });
    await expect(dialog(tablet)).toContainText("2 private drafts");

    await offline(
      8,
      "Private drafts",
      "The tablet reconnects under the new permissions. Its two edits stay private. Inspect the latest draft beside Cora’s shared copy.",
      both(tablet, guest, "Tablet · Private draft", "Cora · Shared copy"),
      async () => {
        await tap(tablet, "Review drafts");
        await expect(dialog(tablet)).toContainText("Private drafts · 2");
        await tap(tablet, "Inspect private draft");
        await type(tablet, "Private draft query", lakeQuery, 0);
        await tap(tablet, "Run draft query");
        await expect(cells(tablet)).toHaveText(["Lago di Braies", "6", privateNote]);
        await expect(dialog(guest)).not.toContainText(privateNote);
        await expect(button(guest, "Review drafts")).toHaveCount(0);
        await together(tablet, guest, async (p) => {
          await center(table(p));
          await point(cells(p).nth(1), 0.82);
        });
      },
    );

    await offline(
      9,
      "Recover the draft locally",
      "Save the private database or just the raw change. Both downloads are unencrypted, and neither sends the draft to Cora.",
      tablet,
      async () => {
        const copy = await bytes(tablet, () => tap(tablet, "Export draft SQLite", 800));
        expect(copy.data.subarray(0, 16).toString()).toBe("SQLite format 3\0");
        expect(copy.data.includes(privateNote)).toBe(true);
        const raw = await bytes(tablet, () => tap(tablet, "Export raw change", 650));
        expect(raw.name).toMatch(/\.cbor$/);
        expect(raw.data.length).toBeGreaterThan(50);
        await expect(dialog(tablet)).toContainText("Private drafts · 2");
      },
    );

    await close(guest);
    await home(page);
    await action(page, trip, "Share");
    const permission = field(page, "Member permission");
    await expect(permission).toHaveValue("reader");
    await center(permission);
    await expect(dialog(page).locator("code")).toHaveCount(0);
    await expect(field(page, "Private invitation")).toHaveCount(0);
    await offline(
      10,
      "Allow new edits",
      "Give Cora editing access. She can now vote for another stop. The private note stays on the original tablet.",
      both(page, guest, "Owner", "Cora"),
      async () => {
        await select(page, "Member permission", "writer");
        await expect(permission).toBeEnabled();
        await expect(permission).toHaveValue("writer");
        await sync(guest);
        await openPlanner(guest);
        await expect(lake(guest)).toBeEnabled();
        await hit(dialog(guest).locator(".stop").filter({ hasText: "Val di Funes" }));
        const vote = button(guest, "Vote for Val di Funes");
        await hit(vote);
        await expect(vote).toContainText("3 votes");
      },
    );
    await close(page);
    await close(guest);
    await sync(guest);
    await sync(page);
    await open(page, trip).click();
    await openPlanner(page);
    await expect(
      dialog(page).locator(".stop").filter({ hasText: "Val di Funes" }).locator("small"),
    ).toHaveText("3");
    await expect(dialog(page)).not.toContainText(privateNote);
    await expect(dialog(tablet)).toContainText("Private drafts · 2");
  } finally {
    await tablet.close();
    await guest.close();
  }
});

test("11 · Merging and recovery · Key changes", async ({ page, drive, browser }) => {
  await prepare(page);
  await register(page, drive.setup, "nell");
  const tablet = await profile(browser, "pair");
  const screens = both(page, tablet);
  const ddl = `CREATE TABLE samples (
  number INTEGER, place TEXT, count INTEGER,
  last_seen TEXT, edits INTEGER DEFAULT 0,
  PRIMARY KEY(place, number)
) WITHOUT ROWID;
CREATE TRIGGER touch AFTER UPDATE ON samples BEGIN
  UPDATE samples SET last_seen='Recorded', edits=edits+1
  WHERE place=NEW.place AND number=NEW.number;
END;`;
  const query = "SELECT place, number, count, last_seen, edits\nFROM samples;";
  try {
    await app(page);
    await newDatabase(page, "Habitat survey", ddl);
    await tap(page, "Check schema");
    await select(page, "Merge rule for samples.count", "counter");
    await select(page, "Merge rule for samples.edits", "counter");
    await tap(page, "Create database");
    await sql(page, "INSERT INTO samples(number,place,count) VALUES(1,'Lake',3);", 0);
    await saved(page);
    await close(page);
    await sync(page);
    await pair(page, tablet, drive.origin, "nell", "Survey tablet");
    await together(page, tablet, async (p) => {
      await openCustom(p, "Habitat survey");
      await expect(table(p)).toContainText("Lake");
      await settled(p);
    });

    await merge(
      11,
      "A key with two parts",
      "Here the primary key contains both a place and a number. A trigger counts updates. We start with three sightings at the lake.",
      detail(page),
      async () => {
        await tap(page, "Schema");
        await hit(dialog(page).locator("summary").filter({ hasText: "Schema SQL" }));
        const code = dialog(page).locator("pre").filter({ hasText: "CREATE TRIGGER" });
        await center(code);
        await point(code, 0.45);
        await wait(1150);
        await sql(page, query, 0);
        await expect(cells(page).nth(2)).toHaveText("3");
        await center(table(page));
      },
    );
    await together(page, tablet, async (p) => {
      await tap(p, "Tables");
    });
    await disconnect(drive, page, tablet);
    await merge(
      12,
      "Move the same row twice",
      "Offline, both teams add one sighting. One corrects the location to Wetlands seven. The other picks River eight.",
      screens,
      async () => {
        await together(page, tablet, async (p, i) => {
          const target = i ? "place='River', number=8" : "place='Wetlands', number=7";
          await sql(p, "UPDATE samples SET\n  " + target + ",\n  count=count+1;", 25);
          await saved(p);
          await tap(p, "Tables");
          await expect(table(p)).toContainText(i ? "River" : "Wetlands");
          await center(table(p));
        });
      },
    );
    await reconnect(drive, page, tablet);
    await together(page, tablet, async (p) => {
      await showConflicts(p);
      await expect(button(p, "Use this key")).toHaveCount(2);
      await settled(p);
    });
    const option = dialog(page).locator(".option").first();
    const expected = await option.locator("bdi").allTextContents();
    expect([
      ["Wetlands", "7"],
      ["River", "8"],
    ]).toContainEqual(expected);
    await merge(
      13,
      "Choose a complete key",
      "Each choice preserves the place and number together. Pick the other location. The row takes both edits with it.",
      screens,
      async () => {
        await together(page, tablet, async (p) => {
          await center(dialog(p).locator(".option").first());
          await point(dialog(p).locator(".option").first(), 0.25);
        });
        await wait(950);
        await hit(option.getByRole("button", { name: "Use this key" }));
        await together(page, tablet, async (p) => {
          await expect(heading(p, "No unresolved conflicts")).toBeVisible({ timeout: 30000 });
        });
      },
    );
    await merge(
      14,
      "One row, five sightings",
      "Both devices agree on five sightings. The trigger recorded three updates, one from each team and one for the final move.",
      screens,
      async () => {
        await together(page, tablet, async (p) => {
          await sql(p, query, 25);
          await expect(cells(p)).toHaveText([...expected, "5", "Recorded", "3"]);
          await center(table(p));
          await point(cells(p).nth(2));
          await wait(560);
          await point(cells(p).last());
        });
      },
    );
  } finally {
    await tablet.close();
  }
});
