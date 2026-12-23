import { readFileSync } from "node:fs";
import type { Page } from "@playwright/test";
import { credentials, expect, inspectWorker, register, test } from "../tests/fixtures";
import {
  action,
  add,
  button,
  bytes,
  clearCache,
  createLink,
  dialog,
  edit,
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
  enter,
  hit,
  home,
  more,
  phone,
  point,
  prepare,
  profile,
  rehearse,
  tap,
  type,
  wait,
} from "./film";

const lake = "First light.jpg";
const photo = readFileSync("src/art/rowboat.jpg");
const flight = readFileSync("src/art/flight.webp");

async function photos(p: Page, folder: string) {
  await newFolder(p, folder);
  await open(p, folder).click();
  await add(p, lake, photo, "image/jpeg");
  await add(p, "Alpine flight.webp", flight, "image/webp");
}

async function navigate(p: Page, name: string) {
  if (await button(p, "Open navigation").isVisible()) await tap(p, "Open navigation");
  const entry = p.getByRole("navigation", { name: "Drive" }).getByRole("button", { name, exact: true });
  await expect(entry).toBeVisible();
  await hit(entry);
}

async function upload(p: Page, name: string, text: string | Buffer) {
  await expect(button(p, "Upload")).toBeEnabled();
  const selection = p.waitForEvent("filechooser");
  await tap(p, "Upload");
  await (await selection).setFiles({ name, mimeType: "text/plain", buffer: Buffer.from(text) });
  await expect(open(p, name)).toBeVisible();
  await expect(p.locator(".transfer")).toHaveCount(0);
}

const pinned = (p: Page, name: string) => open(p, name).locator('[aria-label="Available offline"]');

test("offline files and file views", async ({ page, drive, browser, context }) => {
  const scene = chapter(4, "Offline files and file views");
  const folder = "Travel plans";
  const marker = "Bring two oars and a dry bag.";
  const ferry = "Ferry notes.txt";
  const note = "Ferries leave the west pier every hour.";
  const weather = "Weather.txt";
  await prepare(page);
  // Keep the paired tablet online while Playwright disconnects just this laptop.
  await inspectWorker(page);
  await register(page, drive.setup, "robin");
  await photos(page, folder);
  await add(page, "Packing list.txt", marker);
  await home(page);
  await add(page, "Trip budget.csv", "Item,Cost\nRowboat,30\nCabin,120\n", "text/csv");
  await sync(page);
  const tablet = await profile(browser, "pair");
  const devices = both(page, tablet);
  try {
    await pair(page, tablet, drive.origin, "robin", "Trip tablet");
    await open(tablet, folder).click();
    await expect(open(tablet, lake)).toBeVisible();
    await scene(
      1,
      "Keep a folder offline",
      "Before leaving for the lake, pin the travel folder. Offline files shows how much storage it uses on this laptop.",
      page,
      async () => {
        await more(page, folder, "Make available offline");
        await expect(pinned(page, folder)).toHaveCount(1);
        await navigate(page, "Offline files");
        await expect(page.getByRole("progressbar", { name: "Offline storage used" })).toBeVisible();
        await expect(pinned(page, folder)).toHaveCount(1);
      },
    );

    // Remove the regular blob cache while the account is locked. Leave the
    // encrypted offline copies in place, then unlock before disconnecting.
    await signOut(page);
    expect(await clearCache(page, marker)).toBeGreaterThan(1);
    await page.reload();
    await credentials(page, "robin", false);
    await expect(pinned(page, folder)).toHaveCount(1);
    let reads = 0;
    context.on("request", (request) => {
      if (request.url().endsWith("/chunks/read")) reads++;
    });

    await scene(
      2,
      "Read without the network",
      "We cleared the ordinary cache and signed back in. With the network off, the photo still opens and downloads byte for byte.",
      page,
      async () => {
        await context.setOffline(true);
        await expect(button(page, "Sync details")).toHaveText("Offline");
        await wait(620);
        await navigate(page, "Offline files");
        await enter(page, folder);
        await expect(open(page, lake).locator('[aria-label="Available offline with folder"]')).toHaveCount(1);
        await enter(page, lake);
        await expect(dialog(page).getByRole("img")).toBeVisible();
        await wait(820);
        const file = await bytes(page, () => tap(page, "Download"));
        expect(file.data.equals(photo)).toBe(true);
        expect(reads).toBe(0);
      },
    );

    await scene(
      3,
      "Queue a new file",
      "Add a note while disconnected. Sync details shows the change waiting on this laptop until the connection returns.",
      page,
      async () => {
        await close(page);
        await upload(page, ferry, note);
        await tap(page, "Sync details");
        await expect(dialog(page).getByRole("status")).toHaveText("Offline");
        await expect(dialog(page)).toContainText("Saved locally · waiting for connection");
        await expect(open(tablet, ferry)).toHaveCount(0);
      },
    );

    await scene(
      4,
      "Catch up on the tablet",
      "Reconnect the laptop and watch the queue clear. The new file arrives on the paired tablet, ready to open.",
      devices,
      async () => {
        await context.setOffline(false);
        await wait(640);
        if (
          (await button(page, "Retry sync").isEnabled()) &&
          !(await dialog(page).getByText("No pending changes").isVisible())
        )
          await tap(page, "Retry sync");
        await expect(dialog(page)).toContainText("No pending changes");
        await wait(680);
        await close(page);
        await expect(open(tablet, ferry)).toBeVisible();
        await enter(tablet, ferry);
        await expect(dialog(tablet)).toContainText(note);
      },
    );

    await scene(
      5,
      "Keep just the photo",
      "Keep one photo separately, then remove the folder’s offline copy. The photo stays pinned and the original folder stays in Drive.",
      page,
      async () => {
        await more(page, lake, "Keep offline separately");
        await expect(pinned(page, lake)).toHaveCount(1);
        await navigate(page, "Offline files");
        await more(page, folder, "Remove offline copy");
        await expect(open(page, folder)).toHaveCount(0);
        await expect(pinned(page, lake)).toHaveCount(1);
        await wait(880);
        await home(page);
        await expect(open(page, folder)).toBeVisible();
      },
    );
    await close(tablet);
    await home(tablet);

    await scene(
      6,
      "Publish a file view",
      "File views looks across folders. Filter by size or type, then publish an encrypted index for other devices in this space.",
      page,
      async () => {
        await navigate(page, "File views");
        await expect(dialog(page)).toContainText("Local view");
        await expect(dialog(page)).toContainText("5 files");
        await tap(page, "Size");
        await tap(page, "100 KB–1 MB", 780);
        await expect(dialog(page)).toContainText("2 of 5 files");
        await tap(page, "File type");
        await tap(page, "Images", 670);
        await tap(page, "Publish index");
        await expect(dialog(page)).toContainText("Published index");
      },
    );

    await scene(
      7,
      "Verify the published index",
      "Open the same view on the tablet. Verify index checks the published results against the tablet’s own local data.",
      devices,
      async () => {
        await navigate(tablet, "File views");
        await expect(dialog(tablet)).toContainText("Published index");
        await tap(tablet, "Images");
        await expect(dialog(tablet)).toContainText("2 of 5 files");
        await tap(tablet, "Verify index");
        await expect(dialog(tablet)).toContainText("Verified index");
      },
    );

    await scene(
      8,
      "Refresh after a change",
      "A new file makes the index stale. The tablet switches to a local view until we publish the updated index.",
      devices,
      async () => {
        await close(page);
        await upload(page, weather, "Light wind on the lake. Clear until noon.");
        await expect(dialog(tablet)).toContainText("2 of 6 files");
        await expect(dialog(tablet)).toContainText("Local view");
        await wait(800);
        await tap(tablet, "Update index");
        await expect(dialog(tablet)).toContainText("Published index");
        await tap(tablet, "Documents");
        await expect(dialog(tablet)).toContainText(weather);
        await hit(dialog(tablet).getByRole("button", { name: "Open " + weather }));
        await expect(dialog(tablet)).toContainText("Clear until noon.");
      },
    );
  } finally {
    await context.setOffline(false);
    await tablet.close();
  }
});

const journal = "Field journal";
const title = "Morning crossing";
const route = "Meet by the pier at 08:15.";
const first = title + "\n\n" + route;
const surface = (p: Page) => p.getByRole("textbox", { name: "Document text" });
const status = (p: Page) => dialog(p).getByRole("status");
const saved = (p: Page) =>
  expect(status(p)).toHaveText(/^\s*(Synced|Saved locally|Offline · Saved locally)\s*$/);

async function newJournal(p: Page) {
  await tap(p, "New document");
  await type(p, "Document name", journal);
  await tap(p, "Create document");
  await expect(surface(p)).toBeEditable();
  await hit(surface(p));
  await p.keyboard.type(title, { delay: rehearse ? 0 : 64 });
  await p.keyboard.press("Enter");
  await p.keyboard.press("Enter");
  await p.keyboard.type(route, { delay: rehearse ? 0 : 58 });
  await saved(p);
  await expect.poll(() => surface(p).textContent()).toBe(first);
}

async function formatJournal(p: Page) {
  await p.keyboard.press("Control+Home");
  await p.keyboard.press("Shift+End");
  await expect(button(p, "Bold")).toBeEnabled();
  await wait(450);
  await tap(p, "Bold");
  await expect(surface(p).locator(".bold")).toHaveText(title);
  await p.keyboard.press("Control+End");
  await p.keyboard.press("ArrowLeft"); // Skip the full stop.
  for (let i = 0; i < "08:15".length; i++) {
    await p.keyboard.press("Shift+ArrowLeft");
    await wait(77);
  }
  await expect(button(p, "Highlight")).toBeEnabled();
  await wait(400);
  await tap(p, "Highlight");
  await expect(surface(p).locator(".highlight")).toHaveText("08:15");
  await p.keyboard.press("Control+End");
  await saved(p);
}

async function insert(p: Page, value: string, start = false) {
  await hit(surface(p), 100);
  await p.keyboard.press(start ? "Control+Home" : "Control+End");
  await p.keyboard.type(value, { delay: rehearse ? 0 : 78 });
  await saved(p);
}

test("collaborative documents", async ({ page, drive, browser }) => {
  const scene = chapter(5, "Collaborative documents");
  await prepare(page);
  await register(page, drive.setup, "robin");
  await scene(
    1,
    "Write a field journal",
    "Create a collaborative document for the trip. Start with a heading and a meeting time. Drive saves as you type.",
    page,
    async () => {
      await newJournal(page);
      await expect(status(page)).toHaveText("Synced");
    },
  );
  await scene(
    2,
    "Format selected text",
    "Select the first line and make it bold. Highlight the departure time so it stands out when the plan changes.",
    page,
    async () => {
      await formatJournal(page);
    },
  );
  await scene(
    3,
    "Add structure",
    "A document can also hold fields and an ordered list. Add the meeting point and move the tide check to the top.",
    page,
    async () => {
      await tap(page, "Fields and list");
      await type(page, "Field name", "Meeting point");
      await type(page, "Field value", "West pier");
      await tap(page, "Add field");
      await expect(dialog(page).getByText("West pier", { exact: true })).toBeVisible();
      for (const item of ["Pack the map", "Check the tide"]) {
        await type(page, "List item", item);
        await tap(page, "Add item");
        await expect(dialog(page).getByText(item, { exact: true })).toBeVisible();
      }
      await tap(page, "Move item 2 up");
      await expect(dialog(page).locator(".data bdi.grow")).toHaveText(["Check the tide", "Pack the map"]);
    },
  );

  await scene(
    4,
    "Name a version",
    "Save this version as First draft. After a change of plans, open that draft to preview the earlier text and formatting.",
    page,
    async () => {
      await tap(page, "Document versions");
      await type(page, "Version name", "First draft");
      await tap(page, "Save version");
      await expect(button(page, "First draft")).toBeEnabled();
      await hit(surface(page));
      await page.keyboard.press("Control+a");
      await wait(370);
      await page.keyboard.type("Postpone until noon.", { delay: rehearse ? 0 : 64 });
      await saved(page);
      await expect(surface(page)).toHaveText("Postpone until noon.");
      await wait(730);
      await tap(page, "First draft");
      await expect(surface(page)).toHaveAttribute("aria-readonly", "true");
      await expect(surface(page).locator(".bold")).toHaveText(title);
    },
  );

  await scene(
    5,
    "Restore and export",
    "Restore the original plan and download it as plain text. Open that export in Drive to check the fields and list.",
    page,
    async () => {
      await tap(page, "Restore version", 730);
      await tap(page, "Confirm restore");
      await expect(surface(page)).toHaveAttribute("aria-readonly", "false");
      await expect(surface(page).locator(".highlight")).toHaveText("08:15");
      await tap(page, "Close panel");
      const file = await bytes(page, () => tap(page, "Download plain text", 660));
      expect(file.name).toBe(journal + ".txt");
      expect(file.data.toString()).toBe(
        first + "\n\nMeeting point: West pier\n\n• Check the tide\n• Pack the map",
      );
      await tap(page, "Done");
      await upload(page, file.name, file.data);
      await enter(page, file.name);
      await expect(dialog(page)).toContainText("Meeting point: West pier");
      await expect(dialog(page)).toContainText("Check the tide");
    },
  );
  await close(page);
  await sync(page);
  const tablet = await profile(browser, "pair");
  const devices = both(page, tablet);
  const editors = [page, tablet];
  const online = " Bring a compass.";
  const end = " Pack the oars.";
  const prefix = "Friday | ";
  try {
    await pair(page, tablet, drive.origin, "robin", "Trip tablet");
    await expect(open(tablet, journal)).toBeVisible();
    await scene(
      6,
      "Edit together",
      "Two paired browsers open the same journal. Watch the editor count rise and a new sentence appear on both screens.",
      devices,
      async () => {
        await enter(page, journal);
        await enter(tablet, journal);
        for (const editor of editors) await expect(dialog(editor)).toContainText("2 editing");
        await insert(page, online);
        await expect(surface(tablet)).toHaveText(first + online);
        for (const editor of editors) await expect(status(editor)).toHaveText("Synced");
      },
    );

    // Stop the host too, so already-open WebSockets cannot carry these edits.
    await scene(
      7,
      "Two disconnected edits",
      "We stopped the host and took both browsers offline. One adds a packing reminder while the other adds the day.",
      devices,
      async () => {
        await drive.stop();
        await Promise.all(editors.map((p) => p.context().setOffline(true)));
        for (const editor of editors) await expect(status(editor)).toContainText("Offline");
        await Promise.all([insert(page, end), insert(tablet, prefix, true)]);
        await expect(surface(page)).toHaveText(first + online + end);
        await expect(surface(tablet)).toHaveText(prefix + first + online);
        for (const editor of editors) await expect(status(editor)).toHaveText("Offline · Saved locally");
      },
    );

    await scene(
      8,
      "Merge on reconnect",
      "Bring the host and browsers back online. Both edits merge into the same journal, with the highlighted time still intact.",
      devices,
      async () => {
        await drive.start(false);
        await Promise.all(editors.map((p) => p.context().setOffline(false)));
        const merged = prefix + first + online + end;
        for (const editor of editors) {
          // Allow an automatic WebSocket reconnect after the server restart.
          await expect(surface(editor)).toHaveText(merged, { timeout: 60_000 });
          await expect(surface(editor).locator(".highlight")).toHaveText("08:15");
          await expect(status(editor)).toHaveText("Synced");
          await expect(dialog(editor)).toContainText("2 editing", { timeout: 60_000 });
        }
        expect(await surface(page).textContent()).toBe(await surface(tablet).textContent());
        await wait(650);
      },
    );
  } finally {
    await page.context().setOffline(false);
    await tablet.close();
  }
});

// Keep every navigation carrying a link and every invitation exchange outside
// the camera windows. Confirm that the address fragment is gone before a take.
async function follow(viewer: Page, link: string) {
  await viewer.goto(link);
  await expect.poll(() => new URL(viewer.url()).hash.length).toBe(0);
}

async function hiddenCodes(p: Page, count: number) {
  const codes = dialog(p).locator("code");
  await expect(codes).toHaveCount(count);
  expect(
    await codes.evaluateAll((nodes) =>
      nodes.every((node) => {
        const style = getComputedStyle(node);
        return (
          style.webkitTextFillColor === "rgba(0, 0, 0, 0)" && style.backgroundColor === "rgb(201, 214, 234)"
        );
      }),
    ),
  ).toBe(true);
  return codes.first().innerText();
}

async function setPermission(p: Page, label: string, role: "reader" | "writer") {
  const select = field(p, label);
  await expect(select).toBeEnabled();
  await point(select);
  await wait(350);
  await select.selectOption(role);
  await expect(select).toBeEnabled();
  await expect(select).toHaveValue(role);
  await wait(640);
}

test("links and people", async ({ page, drive, browser }) => {
  const scene = chapter(6, "Links and people");
  const folder = "Lake trip";
  const schedule = "Ferry times.txt";
  const early = "First boat at 08:30.";
  const latest = "First boat at 09:00. Meet on the west pier.";
  const privateFile = "Private budget.csv";
  await prepare(page);
  await register(page, drive.setup, "robin");
  await photos(page, folder);
  await home(page);
  await add(page, privateFile, "Item,Cost\nCabin,120\n", "text/csv");
  await add(page, schedule, early);
  await newJournal(page);
  await formatJournal(page);
  await tap(page, "Done");
  await sync(page);

  const viewer = await profile(browser, "phone");
  const screens = phone(page, viewer, "Robin · Owner", "Guest phone");
  try {
    await scene(
      1,
      "Share one folder",
      "Open Share on the lake folder. Anyone with a view-only link can download its contents, so send the link privately.",
      page,
      async () => {
        await more(page, folder, "Share");
        await expect(button(page, "Create view-only link")).toBeEnabled();
        await point(button(page, "Create view-only link"));
        await wait(700);
      },
    );
    await button(page, "Create view-only link").click();
    const link = await field(page, "View-only link").inputValue();
    expect(new URL(link).hash.length).toBeGreaterThan(12);
    await button(page, "Manage access").click();
    await expect(button(page, "Revoke link")).toBeEnabled();
    await follow(viewer, link);
    await expect(open(viewer, lake)).toBeVisible();
    await expect(open(viewer, privateFile)).toHaveCount(0);
    await expect(button(viewer, "Upload")).toHaveCount(0);
    await scene(
      2,
      "Open and revoke a link",
      "The phone can download a photo without an account. Revoking the link stops future access, but the downloaded copy stays.",
      screens,
      async () => {
        await enter(viewer, lake);
        await expect(dialog(viewer).getByRole("img")).toBeVisible();
        const file = await bytes(viewer, () => tap(viewer, "Download", 650));
        expect(file.data.equals(photo)).toBe(true);
        await close(viewer);
        await tap(page, "Revoke link", 730);
        await tap(page, "Confirm removal");
        await expect(button(page, "Create view-only link")).toBeEnabled();
        if (await button(viewer, "Sync now").isVisible()) await tap(viewer, "Sync now");
        await expect(heading(viewer, "Link unavailable")).toBeVisible();
      },
    );
    await close(page);

    await follow(viewer, await createLink(page, schedule));
    const preview = viewer.getByRole("region", { name: "File preview" });
    await expect(preview).toContainText(early);
    await expect(button(viewer, "Edit")).toHaveCount(0);
    await scene(
      3,
      "Follow a single file",
      "A separate link opens just the ferry schedule. Save a new version, then refresh the phone to see the later departure.",
      screens,
      async () => {
        await enter(page, schedule);
        await tap(page, "Edit");
        await type(page, "Contents", latest);
        await tap(page, "Save version");
        await expect(dialog(page)).toHaveCount(0);
        await tap(page, "Sync now");
        await expect(button(page, "Sync now")).toBeEnabled();
        await tap(viewer, "Sync now");
        await expect(preview).toContainText(latest);
      },
    );

    await follow(viewer, await createLink(page, journal));
    await expect(surface(viewer)).toHaveText(first);
    await expect(surface(viewer)).toHaveAttribute("aria-readonly", "true");
    await expect(button(viewer, "Document versions")).toHaveCount(0);
    await scene(
      4,
      "Read a shared document",
      "The field journal has its own link. Readers see formatting and new sentences, while the editing controls stay with the owner.",
      screens,
      async () => {
        const extra = " Bring a warm jacket.";
        await enter(page, journal);
        await expect(surface(page)).toBeEditable();
        await insert(page, extra);
        await expect(status(page)).toHaveText("Synced");
        await tap(viewer, "Sync now");
        await expect(surface(viewer)).toHaveText(first + extra);
        await expect(surface(viewer).locator(".highlight")).toHaveText("08:15");
        await expect(surface(viewer)).toHaveAttribute("aria-readonly", "true");
        expect(await viewer.evaluate(async () => (await indexedDB.databases()).length)).toBe(0);
      },
    );
    await tap(page, "Done");
  } finally {
    await viewer.close();
  }

  // Both versions must be authored in the new space after the folder was
  // separated from My drive. Later we compare what each account can see.
  const plan = "Crew plan.txt";
  const update = "Route update.txt";
  await open(page, folder).click();
  await add(page, plan, "Proposed route via the old bridge.");
  await sync(page);
  await edit(page, plan, "Confirmed route via the west pier.");
  await sync(page);
  await action(page, plan, "Version history");
  await expect(dialog(page).locator(".activity-row")).toHaveCount(2);
  await close(page);
  await home(page);

  const guest = await profile(browser, "pair");
  const people = both(page, guest, "Robin · Owner", "Rowan · Guest");
  try {
    await register(guest, drive.invite(), "rowan");
    await scene(
      5,
      "Choose what to share",
      "Invite Rowan by local username and allow edits. Turn off version history to share current contents and future changes only.",
      page,
      async () => {
        await more(page, folder, "Share");
        await type(page, "Username or email", "rowan", 99);
        await setPermission(page, "Permission", "writer");
        const history = field(page, "Include version history");
        await expect(history).toBeChecked();
        await hit(history);
        await expect(history).not.toBeChecked();
        await expect(dialog(page)).toContainText("Share the contents at approval and future updates.");
        await point(button(page, "Create invitation"));
        await wait(630);
      },
    );
    await button(page, "Create invitation").click();
    const invitation = await field(page, "Private invitation").inputValue();
    await button(page, "Manage access").click();
    await navigate(guest, "Shared");
    await button(guest, "Open invitation").click();
    await field(guest, "Invitation link").fill(invitation);
    await button(guest, "Check invitation").click();
    await button(guest, "Accept invitation").click();
    const account = await hiddenCodes(guest, 1);
    await button(page, "Refresh access").click();
    await button(page, "Review request").click();
    await expect(dialog(page)).toContainText("Current contents and future updates only");
    const requested = await hiddenCodes(page, 2);
    expect(account.length > 0 && account === requested).toBe(true);

    await scene(
      6,
      "Verify the recipient",
      "Rowan accepted the invitation. Compare the account IDs over a trusted channel before granting access. The values are hidden here.",
      people,
      async () => {
        await wait(900);
        await tap(page, "Grant access");
        await expect(field(page, "Member permission")).toHaveValue("writer");
        await tap(guest, "Done");
        await close(page);
        await tap(page, "Sync now");
        await expect(button(page, "Sync now")).toBeEnabled();
        await tap(guest, "Sync now");
        await expect(open(guest, folder)).toBeVisible();
        await expect(open(guest, privateFile)).toHaveCount(0);
      },
    );

    await scene(
      7,
      "Compare history and contribute",
      "Robin sees two versions of the crew plan. Rowan sees just the current one and can add a route update.",
      people,
      async () => {
        await Promise.all([enter(page, folder), enter(guest, folder)]);
        await Promise.all([more(page, plan, "Version history"), more(guest, plan, "Version history")]);
        await expect(dialog(page).locator(".activity-row")).toHaveCount(2);
        await expect(dialog(guest).locator(".activity-row")).toHaveCount(1);
        await expect(dialog(guest)).toContainText("Current version");
        await expect(button(guest, "Restore")).toHaveCount(0);
        await wait(1350);
        await Promise.all([close(page), close(guest)]);
        await upload(guest, update, "The west pier is open. See you there!");
        await expect(open(page, update)).toBeVisible();
        await enter(page, update);
        await expect(dialog(page).locator("pre")).toHaveText("The west pier is open. See you there!");
      },
    );
    await close(page);
    await navigate(page, "Shared");
    await action(page, folder, "Share");
    await expect(field(page, "Member permission")).toHaveValue("writer");
    await point(field(page, "Member permission"));

    await scene(
      8,
      "Change or end access",
      "Switch Rowan to view only and the upload button disappears. Remove access, then sync to see the folder leave Rowan’s account.",
      people,
      async () => {
        await setPermission(page, "Member permission", "reader");
        await tap(guest, "Sync now");
        await expect(button(guest, "Upload")).toHaveCount(0);
        await expect(guest.getByText("View only")).toBeVisible();
        await wait(920);
        await tap(page, "Remove", 870);
        await tap(page, "Confirm removal");
        await expect(dialog(page)).toContainText("No direct invitations");
        await tap(guest, "Sync now");
        await expect(open(guest, update)).toHaveCount(0);
        await navigate(guest, "Shared");
        await expect(heading(guest, "Shared")).toBeVisible();
        await expect(open(guest, folder)).toHaveCount(0);
      },
    );
  } finally {
    await guest.close();
  }
});
