import type { Page } from "@playwright/test";
import { expect, test } from "../tests/fixtures";
import { chapter, wait } from "./film";
import { board, ConsoleView, run } from "./slate";

const sdk = chapter(13, "The Rust client");
const api = chapter(14, "All 40 protocol calls");
const example = (name: string) => "cargo run --quiet --locked -p fsync-e2e --example " + name;
const withoutBlanks = (lines: string[]) => lines.filter((line) => line.trim().length > 0);

// Each command runs exactly once. The movie paces the resulting standard
// output so the reader has time to follow individual stages of the example.
async function native(name: string, fragment: string) {
  const cmd = example(name);
  const output = await run(cmd);
  expect(output.join("\n")).toContain(fragment);
  return { cmd, output };
}

async function library(p: Page, term: ConsoleView) {
  const view = board(p);
  await term.source("sqlite", "CREATE TABLE tracks (", ") STRICT, WITHOUT ROWID;");
  await sdk(
    1,
    "Start with your own tables",
    "Here’s the Rust behind another app. A music library uses a foreign key, checks on play counts, and a composite primary key.",
    view,
    async () => {
      await term.focus(1, 1, 1120);
      await term.focus(4, 4, 1240);
      await term.focus(7, 8, 1330);
    },
  );
  await term.source("sqlite", "CREATE VIEW rotation AS", '.column("tracks", "notes"');
  await sdk(
    2,
    "Assign a merge policy",
    "Keep the join as an ordinary SQLite view. Play counts add, tags merge as a set, and notes use collaborative text. Titles retain competing values.",
    view,
    async () => {
      await term.focus(0, 2, 1050);
      await term.focus(4, 4, 900);
      await term.focus(5, 5, 900);
      await term.focus(6, 6, 1300);
    },
  );
  await term.source("sqlite", "desk.net.set_offline(true);", '["Low Water (edit)", ALBUM]');
  await sdk(
    3,
    "Ordinary SQL updates",
    "We cut off both network connections. The desk adds two plays. The phone adds three. Each device edits a different end of the note.",
    view,
    async () => {
      await term.focus(0, 1, 1030);
      await term.focus(4, 6, 1850);
      await term.focus(11, 13, 1850);
    },
  );
  const { cmd, output } = await native("sqlite", "All four changes verified");
  const start = withoutBlanks(output.slice(0, 9));
  const rest = withoutBlanks(output.slice(10));
  expect(start.at(-1)).toContain("restarted offline");
  expect(rest[0]).toContain("Reconnected");
  await term.open("Listening room", "Native example   /   SQLite");
  await sdk(
    4,
    "Restart while disconnected",
    "Run the example against a temporary server. Watch the phone restart without a network connection. It reopens with the pending edit intact.",
    view,
    async () => {
      await term.display(cmd, start, { animate: true, pace: 260 });
      await term.focus(3, 5, 1100);
      await term.focus(6, 6, 1250);
    },
  );
  await sdk(
    5,
    "One library on three devices",
    "Eight plays become thirteen. The app resolves the title, joins the two tables, and verifies the chart on a newly enrolled tablet.",
    view,
    async () => {
      await term.display(cmd, rest, { animate: true, pace: 185 });
      await term.focus(0, 3, 1510);
      await term.focus(4, 9, 1560);
      await term.focus(10, 11, 990);
    },
  );
}

test("13 · Rust · SQLite, metadata, views, reducers and documents", async ({ page }) => {
  const term = new ConsoleView(page);
  const view = board(page);
  await library(page, term);

  await term.source("application", "fn schema() -> MetaSchema", '.optional("tags",');
  await sdk(
    6,
    "Typed file metadata",
    "You can use the file API independently. This recording app requires a place and an integer rating. It also accepts notes and a list of tags.",
    view,
    async () => {
      await term.focus(1, 1, 770);
      await term.focus(2, 3, 1120);
      await term.focus(4, 5, 1040);
    },
  );
  await term.source("application", "let recordings = library.define_metadata", "let empty = watch.next()");
  await sdk(
    7,
    "Subscribe to a local view",
    "Index the files by place and rating. Subscribe to the Breakwater prefix. The app can redraw the results when matching metadata changes.",
    view,
    async () => {
      await term.focus(1, 8, 1720);
      await term.focus(9, 13, 1600);
    },
  );
  const app = await native("application", "reducer replayed 4 plays");
  await term.open("Field recordings", "Native example   /   Typed files");
  const validation = app.output.slice(0, 9);
  await sdk(
    8,
    "Validate and retrieve",
    "A text rating fails locally. The four star entry appears in the view. The phone follows the encrypted blob reference and verifies the original note.",
    view,
    async () => {
      await term.display(app.cmd, validation, { animate: true, pace: 180 });
      await term.focus(4, 4, 1150);
      await term.focus(5, 5, 920);
      await term.focus(7, 8, 1250);
    },
  );
  await term.source("application", "let stream = ", "let attachment = BlobRef");
  await sdk(
    9,
    "Register an application reducer",
    "The app registers its own play counter on both devices. The phone opens the file by stable identity and reads the typed attachment reference.",
    view,
    async () => {
      await term.focus(0, 2, 1320);
      await term.focus(9, 10, 1360);
      await term.focus(11, 15, 1440);
    },
  );
  await term.open("Field recordings", "Native example   /   Signed operations");
  await term.display(app.cmd, validation.slice(0, 2));
  await sdk(
    10,
    "Read from a cursor",
    "After reconnecting, both counters show four plays. Read the signed log from the previous cursor. The app opens three operations and verifies replay after a checkpoint.",
    view,
    async () => {
      await term.display(app.cmd, [...validation.slice(0, 2), "", ...app.output.slice(10)], {
        animate: true,
        start: 3,
        pace: 230,
      });
      await term.focus(3, 4, 1050);
      await term.focus(6, 7, 1760);
      await term.focus(9, 9, 1430);
    },
  );
  const notes = await native("documents", "Restored as a new change");
  await term.source("documents", "let mobile = remote.doc", "laptop.flush().await;");
  await sdk(
    11,
    "Edit a shared document",
    "The document API edits from a shared starting revision. The phone inserts a time at the end, and the laptop adds a word at the beginning.",
    view,
    async () => {
      await term.focus(0, 1, 1000);
      await term.focus(3, 4, 1230);
      await term.focus(5, 5, 1310);
    },
  );
  await term.open("Itinerary", "Native example   /   Documents");
  await sdk(
    12,
    "Restore with a new change",
    "Both changes survive, along with the location field. Restoring the saved itinerary adds another change to the document’s history.",
    view,
    async () => {
      await term.display(notes.cmd, notes.output, { animate: true, pace: 350 });
      await term.focus(1, 2, 980);
      await term.focus(3, 3, 1100);
      await term.focus(4, 4, 1100);
    },
  );
});

test("14 · Protocol · Exercise every reference call", async ({ page }) => {
  const cmd = example("protocol") + " -- --routes";
  const output = await run(cmd);
  const routeLines = output.filter((s) => /^\d\d   (GET|POST|PUT|DELETE) /.test(s));
  expect(routeLines).toHaveLength(40);
  for (const [i, row] of routeLines.entries()) {
    expect(Number(row.slice(0, 2))).toBe(i + 1);
    expect(Number(row.split(/ +/).at(-1))).toBeGreaterThan(0);
  }
  expect(output.at(-1)).toMatch(/^PASS   40 \/ 40 distinct calls/);
  const view = board(page);
  const term = new ConsoleView(page);
  await term.source("protocol", "let mut tx = parent.tx();", "tx.commit().await?;");
  await api(
    1,
    "Two writes in one batch",
    "The protocol example runs real clients against one local server. Start a transaction offline. Add a map and a team plan. Commit both together.",
    view,
    async () => {
      await term.focus(0, 0, 920);
      await term.focus(1, 7, 1030);
      await term.focus(8, 13, 1150);
      await term.focus(14, 14, 950);
    },
  );
  await term.source(
    "protocol",
    "assert!(map.read_all()",
    "assert_eq!(owner.sync.status().pending_bytes, 0);",
  );
  await api(
    2,
    "Verify the outbox",
    "Local reads work immediately. The status subscription reports pending bytes. On reconnect, the example checks that exactly one batch reached the log.",
    view,
    async () => {
      await term.focus(0, 1, 870);
      await term.focus(2, 5, 1120);
      await term.focus(6, 9, 1100);
    },
  );
  const first = output.findIndex((s) => s.includes("Reference call"));
  const summary = output.findIndex((s) => s.includes("Reference area"));
  expect(first).toBeGreaterThan(10);
  expect(summary).toBeGreaterThan(first + 40);
  const transcript = output.slice(0, first - 1);
  await term.open("Draft 0.3", "Wire API   /   Two accounts");
  await api(
    3,
    "Run the reference scenario",
    "The run pairs a phone, verifies a range of the pinned file offline, and forces a lease with three concurrent writes. A guest then sends a live cursor.",
    view,
    async () => {
      await term.display(cmd, transcript, { animate: true, pace: 185 });
      await term.focus(4, 6, 1360);
      await term.focus(7, 7, 1330);
      await term.focus(8, 9, 1350);
    },
  );
  const routes = async (
    i: number,
    start: number,
    end: number,
    title: string,
    voice: string,
    focus: number[][],
  ) => {
    await term.open(
      "Verified replies",
      "Reference calls   /   " +
        String(start).padStart(2, "0") +
        " – " +
        String(end).padStart(2, "0") +
        " of 40",
    );
    const header = output[first];
    await term.display(cmd, [header]);
    await api(i, title, voice, view, async () => {
      await term.display(cmd, [header, ...routeLines.slice(start - 1, end)], {
        start: 1,
        animate: true,
        pace: 177,
      });
      for (const [lo, hi] of focus) await term.focus(lo - start + 1, hi - start + 1, 1110);
    });
  };
  await routes(
    4,
    1,
    8,
    "Discovery and sessions",
    "These are successful replies for each method and path. The run discovers the instance, opens and proves sessions, and reads and extends signed account chains.",
    [
      [1, 4],
      [5, 8],
    ],
  );
  await routes(
    5,
    9,
    16,
    "Enrollment and recovery",
    "Decline one enrollment, approve another, retrieve and replace the protected recovery data, then exercise both starting and cancelling an account reset.",
    [
      [9, 12],
      [13, 14],
      [15, 16],
    ],
  );
  await routes(
    6,
    17,
    24,
    "Usage, spaces and keys",
    "The clients fetch namespace rules and usage for both an account and a space. They create and list spaces, read keyrings and append a membership change.",
    [
      [17, 19],
      [20, 22],
      [23, 24],
    ],
  );
  await routes(
    7,
    25,
    34,
    "The log and invitations",
    "Log reads and appends, a lease, and checkpoint listing all succeed. The run also checks scratch space deletion and all five invitation calls.",
    [
      [25, 28],
      [29, 29],
      [30, 34],
    ],
  );
  await routes(
    8,
    35,
    40,
    "Objects and realtime",
    "Reserve space, check which chunks exist, upload missing ciphertext, and record manifest edges. The final count measures successful WebSocket welcomes.",
    [
      [35, 36],
      [37, 39],
      [40, 40],
    ],
  );
  await term.open("Coverage", "Draft 0.3   /   Single-node instance");
  await api(
    9,
    "Forty distinct successes",
    "All thirty-nine HTTP routes and the WebSocket upgrade succeeded. This measures the routes exercised in this run. It does not certify every failure mode or deployment.",
    view,
    async () => {
      const recap = output.slice(summary);
      await term.display(cmd, recap, { animate: true, pace: 180 });
      await term.focus(1, 8, 1490);
      await term.focus(recap.length - 1, recap.length - 1, 1940);
    },
  );
});
