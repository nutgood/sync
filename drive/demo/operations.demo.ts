import { cp, readFile } from "node:fs/promises";
import type { Locator, Page } from "@playwright/test";
import { add, button, bytes, dialog, field, heading, open, pair } from "../tests/actions";
import { credentials, expect, finishSetup, Instance, register, test } from "../tests/fixtures";
import {
  both,
  chapter,
  close,
  enter,
  hit,
  home,
  more,
  pick,
  point,
  prepare,
  profile,
  shot,
  tap,
  type,
  wait,
} from "./film";

const devices = chapter(3, "Devices and recovery");
const services = chapter(7, "Service accounts");
const streams = chapter(8, "Streams and blobs");

async function account(page: Page, item: string) {
  await hit(page.getByRole("button", { name: /Account menu for/ }), 560);
  await pick(page, item);
}

async function synced(page: Page) {
  await expect(page.locator(".sync-state")).toContainText("Synced");
  await expect(page.locator(".transfer")).toHaveCount(0);
}

// Assert only a boolean so the test report cannot include the hidden text.
async function masked(value: Locator) {
  expect(
    await value.evaluate((el) => {
      const style = getComputedStyle(el);
      return (
        style.webkitTextFillColor === "rgba(0, 0, 0, 0)" && style.backgroundColor === "rgb(201, 214, 234)"
      );
    }),
  ).toBe(true);
}

const photo = () => readFile("src/art/rowboat.jpg");
const photoName = "First light.jpg";
const original = "Meetup.txt";
const copy = "Copy of " + original;
const revised = "Meet at the boathouse at nine.";
const draft = "Meet on the north pier at ten.";

test("pair, protect a stale draft and restore a stopped backup", async ({ drive, page, browser }) => {
  await prepare(page);
  await page.goto(drive.setup);
  await credentials(page, "robin", true, "Cabin laptop");
  const key = await finishSetup(page);
  await add(page, photoName, await photo(), "image/jpeg");
  await add(page, original, "Meet by the lake after breakfast.");
  await add(
    page,
    "Trip budget.csv",
    "Item,Estimate,Spent\nTrain,120,116\nCabin,320,320\nBoat,40,36",
    "text/csv",
  );
  await synced(page);

  const tablet = await profile(browser, "pair");
  const restored = new Instance();
  const fresh = await profile(browser);
  const panes = both(page, tablet, "Cabin laptop", "Travel tablet");
  try {
    // Complete password entry off camera. The second profile has no device key yet.
    await tablet.goto(drive.origin);
    await credentials(tablet, "robin", false, "Travel tablet");
    await expect(heading(tablet, "Unlock this browser")).toBeVisible();
    await devices(
      1,
      "Request access",
      "The tablet has signed in, but it still needs the account keys. Request pairing and open Devices on the trusted laptop.",
      panes,
      async () => {
        await tap(tablet, "Pair with another device", 650);
        await expect(heading(tablet, "Approve this browser")).toBeVisible();
        await account(page, "Devices");
        await expect(dialog(page).locator(".pair-values strong")).toHaveCount(2);
      },
    );

    const shown = tablet.locator(".pair-values strong");
    const received = dialog(page).locator(".pair-values strong");
    for (const i of [0, 1]) {
      await masked(shown.nth(i));
      await masked(received.nth(i));
      const expected = await shown.nth(i).innerText();
      expect(expected.length > 0 && expected === (await received.nth(i).innerText())).toBe(true);
    }
    await devices(
      2,
      "Check both values",
      "Compare the pairing code and fingerprint on both screens. We’ve hidden them here. Approve only when both match.",
      panes,
      async () => {
        await expect(button(page, "Approve device")).toBeDisabled();
        await point(shown.last());
        await wait(660);
        await hit(field(page, "Both values match my other device"), 610);
        await tap(page, "Approve device");
        await expect(open(tablet, original)).toBeVisible();
        await expect(dialog(page).locator(".activity-row")).toHaveCount(2);
        await expect(dialog(page)).toContainText("Travel tablet");
        await close(page);
        await expect(open(tablet, photoName).locator("img")).toBeVisible();
      },
    );

    await devices(
      3,
      "Two drafts of the same file",
      "Open the same text file on both devices. One draft says the boathouse at nine. The other says the pier at ten.",
      panes,
      async () => {
        await Promise.all(
          [page, tablet].map(async (p) => {
            await enter(p, original);
            await tap(p, "Edit");
            await expect(field(p, "Contents")).toHaveValue("Meet by the lake after breakfast.");
          }),
        );
        await type(page, "Contents", revised, 49);
        await type(tablet, "Contents", draft, 49);
      },
    );

    await devices(
      4,
      "Keep both versions",
      "The laptop saves first. The tablet detects the newer version and offers to save its own draft as a separate file.",
      panes,
      async () => {
        await tap(page, "Save version");
        // Wait for the live update, without a refresh or an explicit sync.
        await expect(tablet.locator(".text-mini").filter({ hasText: revised })).toHaveCount(1);
        await tap(tablet, "Save version");
        await expect(dialog(tablet).getByRole("alert")).toContainText(/reopen|changed/i);
        await wait(1230);
        await tap(tablet, "Save a copy", 780);
        await expect(field(tablet, "Name")).toHaveValue(copy);
        await tap(tablet, "Create file");
        for (const p of [page, tablet]) {
          await expect(open(p, copy)).toContainText(draft);
          await expect(open(p, original)).toContainText(revised);
          await synced(p);
        }
      },
    );

    await devices(
      5,
      "Sign a checkpoint",
      "Both files have synced. In Sync details, sign a checkpoint so a new device can rebuild this space after older records expire.",
      page,
      async () => {
        await tap(page, "Sync details");
        await expect(dialog(page)).toContainText("No pending changes");
        await tap(page, "Create checkpoint", 810);
        const row = dialog(page).locator(".activity-row").first();
        await expect(row).toContainText(/Revision [1-9]/);
        await point(row, 0.8);
        await wait(820);
      },
    );
    await close(page);

    await devices(
      6,
      "Back up the whole server",
      "Sign out on both devices. We stop the server, copy its entire data directory and restart from that backup.",
      panes,
      async () => {
        await Promise.all(
          [page, tablet].map(async (p) => {
            await account(p, "Sign out");
            await expect(button(p, "Sign in")).toBeVisible();
          }),
        );
        await drive.stop();
        await cp(drive.data, restored.data, { recursive: true });
        // Preserve the origin so the tablet retains its original browser store.
        restored.origin = drive.origin;
        await restored.start(false);
        expect(restored.origin === drive.origin).toBe(true);
        await wait(780);
      },
    );

    await fresh.goto(restored.origin);
    await credentials(fresh, "robin", false, "Replacement laptop");
    await expect(heading(fresh, "Unlock this browser")).toBeVisible();
    await devices(
      7,
      "Recover in a fresh browser",
      "After signing in on a replacement laptop, use the recovery key saved during setup. The restored drive contains both meeting plans.",
      fresh,
      async () => {
        await tap(fresh, "Use recovery key", 620);
        const recovery = field(fresh, "Recovery key");
        await masked(recovery);
        await hit(recovery);
        await recovery.fill(key);
        await masked(recovery);
        await wait(500);
        await tap(fresh, "Recover access");
        await expect(open(fresh, original)).toContainText(revised);
        await expect(open(fresh, copy)).toContainText(draft);
        await expect(open(fresh, photoName).locator("img")).toBeVisible();
        await wait(570);
      },
    );

    await devices(
      8,
      "Retire the tablet",
      "Recovery leaves the other devices enrolled. Remove the tablet to stop future updates. It can still keep copies it already downloaded.",
      fresh,
      async () => {
        await account(fresh, "Devices");
        const known = dialog(fresh).locator(".activity-row");
        await expect(known).toHaveCount(3);
        const retired = known.filter({ hasText: "Travel tablet" });
        await hit(retired.getByRole("button", { name: "Remove", exact: true }), 1180);
        await tap(fresh, "Remove device");
        await expect(known).toHaveCount(2);
        await expect(retired).toHaveCount(0);
        await expect(dialog(fresh).getByRole("alert")).toHaveCount(0);
      },
    );

    await close(fresh);
    await tablet.reload();
    await credentials(tablet, "robin", false);
    await expect(heading(tablet, "This browser was removed")).toBeVisible();
    await devices(
      9,
      "Verify the restored copy",
      "The tablet can no longer open this drive. On the replacement laptop, the saved copy still says ten at the pier.",
      both(fresh, tablet, "Replacement laptop", "Removed tablet"),
      async () => {
        await expect(open(tablet, original)).toHaveCount(0);
        await expect(button(tablet, "Clear removed device data")).toBeVisible();
        await enter(fresh, copy);
        await expect(dialog(fresh).locator("pre")).toHaveText(draft);
        const file = await bytes(fresh, () => tap(fresh, "Download"));
        expect(file.data.toString()).toBe(draft);
      },
    );
  } finally {
    await Promise.all([fresh.close(), tablet.close()]);
    await restored.cleanup();
  }
});

async function select(page: Page, name: string, label: string) {
  const choice = page.getByRole("combobox", { name, exact: true });
  await point(choice);
  await choice.selectOption({ label });
  await expect(choice.locator("option:checked")).toHaveText(label);
  await wait(630);
}

test("delegate an inventory to two services with different permissions", async ({ drive, page }) => {
  await prepare(page);
  await register(page, drive.setup);
  await button(page, "Add sample files").click();
  const folder = "Travel plans";
  const report = "Folder inventory.txt";
  const inventory = dialog(page).locator(".inventory");
  const contents = ["Packing list.txt", "Itinerary.txt", "Lake view.jpg"];
  const outside = "Trip budget.csv";
  await expect(open(page, folder)).toBeVisible();
  await synced(page);
  await open(page, folder).click();
  await add(page, contents[1], "Friday morning\nWalk to the lake.\nMeet at the boat rental at nine.");
  await add(page, contents[2], await photo(), "image/jpeg");
  await synced(page);
  await home(page);
  await expect(open(page, outside)).toBeVisible();
  await expect(page.locator(".thumb img")).toHaveCount(2);

  await services(
    1,
    "Choose a folder",
    "The trip budget sits outside Travel plans. Give a service its own keys and access to just the travel folder.",
    page,
    async () => {
      await point(open(page, outside), 0.3);
      await wait(670);
      await more(page, folder, "Service access");
      await expect(field(page, "Service name")).toHaveValue("Folder inventory");
      await expect(dialog(page).locator(".share-name")).toHaveText(folder);
    },
  );

  await services(
    2,
    "A reader for fifteen minutes",
    "Give this reader fifteen minutes. It can list all three items, but it cannot save a report or sign a checkpoint.",
    page,
    async () => {
      await type(page, "Service name", "Trip reader", 74);
      await expect(page.getByRole("combobox", { name: "Access", exact: true })).toHaveValue("reader");
      await select(page, "Expires in", "15 minutes");
      await tap(page, "Grant access");
      await tap(page, "Inspect folder");
      await expect(inventory).toContainText("3 items in this folder");
      for (const name of contents) await expect(inventory).toContainText(name);
      await expect(inventory).not.toContainText(outside);
      await expect(button(page, "Save report")).toHaveCount(0);
      await expect(button(page, "Sign checkpoint")).toHaveCount(0);
    },
  );

  await services(
    3,
    "Remove a grant",
    "Remove the reader’s access to this folder before the grant expires. Any copies the service already made can remain.",
    [shot(page, "", "detail")],
    async () => {
      await tap(page, "Remove access", 1050);
      await masked(dialog(page).locator(".verify-code"));
      await expect(dialog(page)).toContainText("Trip reader");
      await tap(page, "Confirm removal");
      await expect(button(page, "Grant access")).toBeVisible();
      await expect(button(page, "Inspect folder")).toHaveCount(0);
    },
  );

  await services(
    4,
    "Limit a writer",
    "Give a separate service permission to write. Set a one megabyte limit and explicitly allow it to sign checkpoints.",
    page,
    async () => {
      await select(page, "Service account", "Temporary folder inventory");
      await expect(field(page, "Service name")).toHaveValue("Folder inventory");
      await select(page, "Access", "Can write");
      await select(page, "Expires in", "1 hour");
      await select(page, "Writer limit", "1 MB");
      await hit(field(page, "Allow this service to sign checkpoints"), 890);
      await tap(page, "Grant access");
      await expect(dialog(page)).toContainText("1 MB limit");
      await expect(button(page, "Sign checkpoint")).toBeEnabled();
    },
  );

  await services(
    5,
    "Save and sign",
    "Inspect the folder again. This time the service can save its inventory as a text file and sign a checkpoint for the folder.",
    page,
    async () => {
      await tap(page, "Inspect folder", 850);
      await expect(inventory).toContainText("3 items in this folder");
      await tap(page, "Save report", 890);
      await expect(inventory.locator(".done")).toHaveText("Saved " + report);
      await tap(page, "Sign checkpoint");
      await expect(dialog(page)).toContainText(/Signed checkpoint at revision [1-9]/);
      await wait(800);
    },
  );

  await services(
    6,
    "Read the report",
    "Back in Travel plans, the report lists the itinerary, photo and packing list. The budget outside that folder stays out.",
    page,
    async () => {
      await tap(page, "Done");
      await enter(page, folder);
      await expect(open(page, report)).toBeVisible();
      await expect(open(page, contents[2]).locator("img")).toBeVisible();
      await wait(630);
      await enter(page, report);
      const text = dialog(page).locator("pre");
      await expect(text).toContainText("Service account");
      for (const name of contents) await expect(text).toContainText('"' + name + '"');
      await expect(text).not.toContainText(outside);
    },
  );

  await services(
    7,
    "Identify the author",
    "Version history credits the service by name and account. This demo keeps its separate keys in the browser until sign out or reload.",
    [shot(page, "", "detail")],
    async () => {
      await close(page);
      await more(page, report, "Version history");
      const author = dialog(page).locator(".activity-row");
      await expect(author).toContainText("Service · Folder inventory");
      await point(author, 0.6);
      await wait(1050);
    },
  );
  await close(page);

  await services(
    8,
    "Revoke the service account",
    "Revoke the writer across the instance. Its sessions end, while the saved report and the original attribution remain.",
    page,
    async () => {
      await account(page, "Service accounts");
      const writer = dialog(page).locator(".account").filter({ hasText: "Folder inventory" });
      await expect(writer).toContainText("Running here");
      await hit(writer.getByRole("button", { name: "Revoke account" }), 920);
      await masked(dialog(page).locator(".verify-code"));
      await tap(page, "Revoke everywhere", 710);
      await expect(writer).toHaveCount(0);
      await expect(dialog(page)).toContainText("Trip reader");
      await close(page);
      await more(page, report, "Version history");
      await expect(dialog(page)).toContainText("Service · Folder inventory");
    },
  );
});

async function tools(p: Page) {
  await account(p, "Developer tools");
  await expect(dialog(p)).toContainText("Verified log");
  await expect(dialog(p).locator("summary").first()).toBeVisible();
}

const pixel = (p: Page, i: number) => dialog(p).locator('[data-pixel="' + i + '"] rect');
const compare = async (left: Locator, right: Locator) => {
  await expect(left).toHaveText(/^[0-9a-f]{64}$/);
  await expect(right).toHaveText(await left.innerText());
};

async function uploadFromPicker(p: Page, label: string, name: string, buffer: Buffer) {
  const choose = p.waitForEvent("filechooser");
  await tap(p, label);
  await (await choose).setFiles({ name, mimeType: "image/webp", buffer });
}

test("replay pixel events on two devices and retrieve a blob by manifest", async ({
  drive,
  page,
  browser,
}) => {
  await prepare(page);
  await register(page, drive.setup);
  await add(page, "Lake view.jpg", await photo(), "image/jpeg");
  await add(page, "Shot list.txt", "From the air\nThe ridge, the lake and the trail through the pines.");
  await synced(page);
  const other = await profile(browser, "pair");
  const panes = both(page, other);
  const name = "Alpine flight.webp";
  const image = await readFile("src/art/flight.webp");
  try {
    await pair(page, other, drive.origin, "robin", "Tablet");
    await expect(open(other, "Lake view.jpg").locator("img")).toBeVisible();
    await tools(other);
    await streams(
      1,
      "Inspect a signed batch",
      "Open Developer tools from the account menu. The verified event log shows who signed each batch and which operations it contains.",
      page,
      async () => {
        await tools(page);
        const batch = dialog(page).locator("details").first();
        await hit(batch.locator("summary"));
        await expect(batch).toContainText("Batch hash");
        await expect(batch.locator("dd").first()).toHaveText(/^[0-9a-f]{64}$/);
        await point(batch.locator("dt").last());
        await wait(740);
      },
    );
    const initialBatches = await dialog(page).locator(".batches details").count();

    await streams(
      2,
      "An application event",
      "In Mosaic, saving the sunset appends one encrypted event to a stream. The same reducer applies the pixel changes on both devices.",
      panes,
      async () => {
        await Promise.all(
          [page, other].map(async (p) => {
            await tap(p, "Mosaic");
            await expect(pixel(p, 0)).toHaveAttribute("fill", "#ffffff");
          }),
        );
        await tap(page, "Try sunset", 970);
        await expect(pixel(page, 0)).toHaveAttribute("fill", "#72c0ff");
        await expect(pixel(other, 0)).toHaveAttribute("fill", "#ffffff");
        await tap(page, "Save mosaic");
        await expect(pixel(other, 0)).toHaveAttribute("fill", "#72c0ff");
        await expect(dialog(other)).toContainText("1 change · 1 device");
      },
    );

    await streams(
      3,
      "Paint in two places",
      "Leave a little white bird in the sky unsaved on the laptop. On the tablet, add a teal reflection to the lake.",
      panes,
      async () => {
        await tap(page, "Eraser");
        await tap(page, "Column 2, row 1", 160);
        await tap(page, "Column 3, row 2", 160);
        await tap(page, "Column 4, row 1");
        await tap(other, "Teal");
        await tap(other, "Column 4, row 7", 160);
        await tap(other, "Column 5, row 7", 160);
        await tap(other, "Column 5, row 8");
        for (const p of [page, other]) await expect(dialog(p)).toContainText("3 unsaved pixels");
        await expect(pixel(other, 14)).toHaveAttribute("fill", "#72c0ff");
        await expect(pixel(page, 76)).toHaveAttribute("fill", "#315fe7");
      },
    );

    await streams(
      4,
      "Combine the edits",
      "Save the reflection first. The laptop keeps its draft while accepting the tablet’s changes. Now save the bird and compare both canvases.",
      panes,
      async () => {
        await tap(other, "Save mosaic");
        await expect(pixel(page, 76)).toHaveAttribute("fill", "#0daf9f");
        await expect(pixel(page, 14)).toHaveAttribute("fill", "#ffffff");
        await expect(dialog(page)).toContainText("3 unsaved pixels");
        await wait(1090);
        await tap(page, "Save mosaic");
        for (const p of [page, other]) {
          await expect(dialog(p)).toContainText("3 changes · 2 devices");
          await expect(button(p, "Save mosaic")).toBeDisabled();
        }
        const colors = (p: Page) =>
          dialog(p)
            .locator("[data-pixel] rect")
            .evaluateAll((cells) => cells.map((c) => c.getAttribute("fill")));
        const pixels = await colors(page);
        expect(pixels).toHaveLength(96);
        expect(await colors(other)).toEqual(pixels);
        await point(dialog(other).locator(".counts"));
        await wait(590);
      },
    );

    await streams(
      5,
      "Compare the verified logs",
      "Expand the latest batch on both devices. The matching hash identifies the same signed update in each local log.",
      panes,
      async () => {
        const last = (p: Page) => dialog(p).locator(".batches details").last();
        await Promise.all(
          [page, other].map(async (p) => {
            await tap(p, "Event log", 740);
            const batches = dialog(p).locator(".batches details");
            await expect(batches).toHaveCount(initialBatches + 3);
            await expect(last(p).locator("summary .kinds")).toHaveText("meta");
            // The three mosaic saves came from laptop, tablet, then laptop.
            const authors = await batches.locator("dd:nth-of-type(3)").allTextContents();
            expect(authors.at(-1) === authors.at(-3) && authors.at(-1) !== authors.at(-2)).toBe(true);
            await hit(last(p).locator("summary"), 530);
            await point(last(p).locator("dt").last());
          }),
        );
        await compare(last(page).locator("dd").first(), last(other).locator("dd").first());
        await Promise.all([page, other].map((p) => point(last(p).locator("dd").first(), 0.7)));
        await wait(850);
      },
    );

    await streams(
      6,
      "Store an encrypted blob",
      "Applications can store binary data outside the file tree. Upload an illustration as a blob and watch it appear on the tablet.",
      panes,
      async () => {
        await Promise.all(
          [page, other].map(async (p) => {
            await tap(p, "Blobs");
            await expect(dialog(p)).toContainText("No blobs stored");
          }),
        );
        await wait(530);
        await uploadFromPicker(page, "Upload blob", name, image);
        for (const p of [page, other]) await expect(dialog(p).locator(".object")).toContainText(name);
      },
    );

    let download!: Buffer;
    await streams(
      7,
      "Fetch by manifest ID",
      "The manifest ID matches on both devices. Download the image on the tablet. We check that every byte matches the original.",
      panes,
      async () => {
        const manifest = (p: Page) => dialog(p).locator("code[title='Manifest ID']");
        await compare(manifest(page), manifest(other));
        await Promise.all([page, other].map((p) => point(manifest(p), 0.78)));
        await wait(900);
        const result = await bytes(other, () => tap(other, "Download " + name));
        expect(result.name).toBe(name);
        expect(result.data.equals(image)).toBe(true);
        download = result.data;
        await close(other);
        await expect(open(other, "Shot list.txt")).toBeVisible();
        await expect(open(other, name)).toHaveCount(0);
        await expect(dialog(page).locator(".object")).toContainText(name);
      },
    );

    await streams(
      8,
      "Make a file from the download",
      "To put the picture in My drive, upload the downloaded copy as a regular file. Now it has a thumbnail and a preview.",
      other,
      async () => {
        await uploadFromPicker(other, "Upload", name, download);
        await expect(open(other, name).locator("img")).toBeVisible();
        await synced(other);
        await wait(810);
        await enter(other, name);
        await expect(dialog(other).getByRole("img", { name })).toBeVisible();
        await expect(dialog(page).locator(".object")).toHaveCount(1);
        await wait(790);
      },
    );
  } finally {
    await other.close();
  }
});
