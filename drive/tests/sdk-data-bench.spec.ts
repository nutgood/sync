// Same attachment, either inside an encrypted SQL transaction or stored as
// an application blob whose ID is a SQL value. Verify the saved data separately.
import { mkdir, appendFile } from "node:fs/promises";
import { join } from "node:path";
import { expect } from "./fixtures";
import { test } from "./benchmark/devices";
import { profiles, type Profile } from "./benchmark/link";
import { openDevices } from "./benchmark/sdk";
import { fingerprints, prepareOutput, verifySaved } from "./benchmark/verify";

const env = process.env;
const enabled = env.DRIVE_SDK_DATA_BENCH === "1";
const networks = (env.DRIVE_BENCH_NETWORKS || "fiber").split(",") as Profile[];
const sizes = (env.DRIVE_BENCH_MB || "1,10,24").split(",").map(Number);
const repeat = Number(env.DRIVE_BENCH_REPEAT || 1);
const first = Number(env.DRIVE_BENCH_FIRST || 1);
if (enabled && (!Number.isSafeInteger(first) || first < 1 || !Number.isSafeInteger(first + repeat) ||
    !Number.isSafeInteger(repeat) || repeat < 1 || repeat > 100 ||
    sizes.some(s => !Number.isSafeInteger(s) || s < 1 || s > 32))) throw Error("Invalid attachment settings");

async function writeAttachment(kind: string) {
  const file = document.querySelector<HTMLInputElement>("#attachment")!.files![0];
  const {space, db} = window.example;
  const begin = performance.now();
  if (kind === "rows") {
    // Leave room in each row for the primary key and record framing.
    const data = new Uint8Array(await file.arrayBuffer());
    const rows = [];
    for (let i = 0; i < data.length; i += 2_000_000) rows.push(data.subarray(i, i + 2_000_000));
    const bindings = rows.map((_, i) => "(" + (i + 1) + ", ?)").join(",");
    await db.execute("INSERT INTO parts(id, data) VALUES " + bindings, rows);
  } else {
    const {id} = await space.putBlob("asset", file);
    await db.execute("INSERT INTO parts(ref) VALUES (?)", [id]);
  }
  const localMs = Math.round(performance.now() - begin);
  await space.flush();
  return {localMs, flushedMs: Math.round(performance.now() - begin)};
}

async function saveAttachment(kind: string) {
  const {sync, db, space} = window.example;
  await sync.flush();
  if (!(await db.refresh()).rows) throw Error("Missing attachment");
  const output = async () => {
    if (window.benchmarkStore) return window.benchmarkStore.open("asset");
    const root = await navigator.storage.getDirectory();
    return (await root.getFileHandle("asset", {create: true})).createWritable();
  };
  const sink = await output();
  if (kind === "blob") {
    const {rows} = await db.query("SELECT ref FROM parts");
    const id = rows[0][0];
    if (typeof id !== "string") throw Error("Missing attachment ID");
    await space.getBlobTo(id, sink);
  } else {
    // Keep each page within the query result budget.
    const writer = sink.getWriter();
    for (let id = 0; id < db.state.rows; ) {
      const {rows} = await db.query("SELECT data FROM parts WHERE id > ? ORDER BY id LIMIT 2", [id]);
      if (!rows.length) throw Error("Missing attachment data");
      for (const [bytes] of rows) {
        if (!(bytes instanceof Uint8Array)) throw Error("Expected binary data");
        await writer.write(bytes);
        id++;
      }
    }
    await writer.close();
  }
}

// Each device pair gets a new profile, with identical input across modes.
test.describe.configure({mode: "serial"});
for (const network of enabled ? networks : []) {
  if (!Object.hasOwn(profiles, network)) throw Error("Unknown attachment benchmark network");
  for (let trial = first; trial < first + repeat; trial++) for (const mb of sizes) {
    for (const mode of trial % 2 ? ["rows", "blob"] : ["blob", "rows"]) {
      test("SDK " + mode + " attachment " + mb + " MB over " + network + ", trial " + trial, async ({devices}, info) => {
        test.setTimeout(10 * 60_000);
        const {page, peer, profile} = devices;
        const {link, backend, cleanup} = await openDevices(page, peer);
        try {
          const directory = env.DRIVE_BENCH_FILES || join(info.project.outputDir, "attachments");
          await mkdir(directory, {recursive: true});
          const path = join(directory, "attachment-" + mb + "-" + trial + ".bin");
          const expected = await fingerprints(path, mb * 1_000_000, true);
          await Promise.all([page, peer].map(tab => tab.evaluate(async () => {
            const app = window.example;
            app.db = await app.space.sqlite.open("assets", {
              version: 1, ddl: "CREATE TABLE parts(id INTEGER PRIMARY KEY, data BLOB, ref TEXT)", rules: [],
            });
          })));
          await page.evaluate(() => {
            const input = document.createElement("input");
            input.id = "attachment";
            input.type = "file";
            document.body.append(input);
          });
          await page.locator("#attachment").setInputFiles(path);
          const output = await prepareOutput(peer);
          link.profile(network);
          const up = link.up.bytes, down = link.down.bytes;
          const start = performance.now();
          const {localMs, flushedMs} = await page.evaluate(writeAttachment, mode);
          await peer.evaluate(saveAttachment, mode);
          const savedMs = Math.round(performance.now() - start);
          const sent = link.up.bytes - up, received = link.down.bytes - down;
          expect(sent).toBeGreaterThanOrEqual(mb * 1_000_000);
          expect(received).toBeGreaterThanOrEqual(mb * 1_000_000);
          await verifySaved(peer, "asset", expected);
          const result = JSON.stringify({backend, profile, network, output, ...profiles[network], mode, mb,
            trial, localMs, flushedMs, savedMs, sent, received});
          console.log("ATTACHMENT", result);
          if (env.DRIVE_BENCH_REPORT) await appendFile(env.DRIVE_BENCH_REPORT, result + "\n");
        } finally { await cleanup(); }
      });
    }
  }
}
