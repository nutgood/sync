// Record real Drive files. The optional full editor uses a verified local mirror.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { unzipSync } from "fflate";
import { add, button, bytes, dialog, field, open, pair, sync } from "../tests/actions";
import { expect, Instance, register, test } from "../tests/fixtures";
import {
  both, chapter, close, enter, hit, more, out, pick, point, prepare, profile, tap, type, wait,
} from "./film";

const create = chapter(1, "Office files in Drive");
const previews = chapter(2, "Search and quick edits");
const recovery = chapter(3, "Drafts and competing edits");
const layout = chapter(4, "The full editor");
const doc = "Field notes.docx";
const book = "Tide pools.xlsx";
const deck = "Field program.pptx";
const log = "Survey log.odt";

async function sample(p: Page, name: string) {
  await add(p, name, await readFile(join(out, "samples", name)), "application/octet-stream");
}

function part(file: Buffer, path = "content.xml") {
  // A typed space in OpenDocument can be represented by an empty text:s element.
  const xml = new TextDecoder().decode(unzipSync(file)[path]);
  return path === "content.xml" ? xml.replaceAll("<text:s/>", " ") : xml;
}

async function newOffice(p: Page, format: string, name: string) {
  await tap(p, "New Office file");
  await hit(p.getByRole("button", { name: new RegExp("^" + format) }));
  await type(p, "Name", name);
  await tap(p, "Create and edit");
  await expect(button(p, "Save")).toBeEnabled();
}

async function finish(p: Page) {
  await tap(p, "Close file");
  await expect(dialog(p)).toHaveCount(0);
}

async function save(p: Page) {
  await tap(p, "Save");
  await expect(p.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
  await wait(640);
  await finish(p);
  await sync(p);
}

async function edit(p: Page, name: string) {
  await enter(p, name);
  await tap(p, "Edit");
  await expect(button(p, "Save")).toBeEnabled();
}

test("Create and check three OpenDocument files", async ({ page, drive }) => {
  await prepare(page);
  await register(page, drive.setup);
  await create(
    1,
    "Create a document",
    "The survey team needs a log, a spreadsheet and a short presentation. Start with New Office file and name the log.",
    page,
    async () => newOffice(page, "Document", "Survey log"),
  );
  await create(
    2,
    "Change the title and text",
    "Quick edit runs in the browser with no extra install. Replace the title and the first paragraph, then save a version.",
    page,
    async () => {
      await type(page, "Paragraph 1", "North Shore survey");
      await type(page, "Paragraph 2", "Start at the east dock before sunrise.", 39);
      await save(page);
    },
  );
  await create(
    3,
    "Enter spreadsheet values",
    "Create a spreadsheet. Record the site and its sample count in the first two columns.",
    page,
    async () => {
      await newOffice(page, "Spreadsheet", "Marsh samples");
      for (const [cell, value] of [["A1", "Site"], ["B1", "Samples"], ["A2", "Marsh"], ["B2", "32"]])
        await type(page, cell, value);
      await save(page);
    },
  );
  await create(
    4,
    "Prepare a title slide",
    "The presentation also uses OpenDocument. Add a title and a subtitle. All three files now have encrypted copies in Drive.",
    page,
    async () => {
      await newOffice(page, "Presentation", "Briefing");
      await type(page, "Text 1", "Ocean monitoring");
      await type(page, "Text 2", "North Shore field team");
      await save(page);
      await expect(page.locator("img.office-cover")).toHaveCount(3);
    },
  );
  for (const [name, text] of [["Marsh samples.ods", "Marsh"], ["Briefing.odp", "Ocean monitoring"]]) {
    await open(page, name).click();
    const file = await bytes(page, () => button(page, "Download original").click());
    expect(part(file.data)).toContain(text);
    await finish(page);
  }
  await create(
    5,
    "Check the original and its history",
    "Open the saved log. Download the original and check its text. The version list also keeps the starting file.",
    page,
    async () => {
      await enter(page, log);
      await expect(page.getByText("North Shore survey", { exact: true })).toBeVisible();
      const file = await bytes(page, () => tap(page, "Download original"));
      expect(file.name).toBe(log);
      expect(part(file.data)).toContain("east dock");
      await finish(page);
      await more(page, log, "Version history");
      await expect(button(page, "Restore")).toHaveCount(1);
      await wait(1080);
      await close(page);
    },
  );
});

test("Encrypted previews, Office formats and search from a paired browser", async ({ page, drive, browser }) => {
  await prepare(page);
  await register(page, drive.setup);
  const peer = await profile(browser);
  try {
    await pair(page, peer, drive.origin);
    for (const name of [doc, book, deck]) await sample(page, name);
    await sync(page);
    await expect(peer.locator("img.office-cover")).toHaveCount(3);
    await previews(
      1,
      "Search inside a document",
      "These files came from another device. Search for salinity. Drive finds a word inside the document and opens the matching file.",
      peer,
      async () => {
        await type(peer, "Search files and folders", "salinity", 116);
        await expect(open(peer, doc)).toBeVisible();
        await expect(open(peer, book)).toHaveCount(0);
        await wait(880);
        await enter(peer, doc);
        await expect(peer.getByText("North Shore field notes", { exact: true })).toBeVisible();
        await wait(820);
      },
    );
    await previews(
      2,
      "Quick edit a Word file",
      "The built-in preview shows text and tables. Change the heading and keep the original Word file format.",
      peer,
      async () => {
        await tap(peer, "Edit");
        await type(peer, "Paragraph 1", "December field notes");
        await save(peer);
        await field(peer, "Search files and folders").clear();
      },
    );
    await previews(
      3,
      "Follow the new version",
      "Back on the first device, search for the new heading. The encrypted preview follows the current version of the file.",
      page,
      async () => {
        await type(page, "Search files and folders", "December field notes", 68);
        await expect(open(page, doc)).toBeVisible();
        await enter(page, doc);
        await expect(page.getByText("December field notes", { exact: true })).toBeVisible();
        const copy = await bytes(page, () => tap(page, "Download original"));
        expect(part(copy.data, "word/document.xml")).toContain("December field notes");
        await finish(page);
        await field(page, "Search files and folders").clear();
      },
    );
    await previews(
      4,
      "Preserve a spreadsheet formula",
      "Correct a count in the Excel workbook. Quick edit protects the total. The downloaded sheet still contains the sum formula.",
      page,
      async () => {
        await edit(page, book);
        await type(page, "B3", "48", 210);
        await expect(field(page, "B4")).toHaveCount(0);
        await save(page);
        await enter(page, book);
        const copy = await bytes(page, () => tap(page, "Download original"));
        const sheet = part(copy.data, "xl/worksheets/sheet1.xml");
        expect(sheet).toContain("<v>48</v>");
        expect(sheet).toContain("<f>SUM(B2:B3)</f>");
        await finish(page);
      },
    );
    await previews(
      5,
      "Review a slide deck",
      "Open a PowerPoint deck. Update its title, then step through the slides. The quick preview focuses on text.",
      page,
      async () => {
        await edit(page, deck);
        await type(page, "Text 1", "A season on the coast");
        await save(page);
        await enter(page, deck);
        await expect(page.getByText("A season on the coast", { exact: true })).toBeVisible();
        await tap(page, "Present");
        await tap(page, "Next slide", 1080);
        await tap(page, "End presentation");
        await finish(page);
      },
    );
  } finally {
    await peer.close();
  }
});

test("Recover a local draft and preserve both sides of a version conflict", async ({ page, drive, context, browser }) => {
  await prepare(page);
  await register(page, drive.setup);
  await newOffice(page, "Document", "Survey log");
  await field(page, "Paragraph 1").fill("Survey log");
  await field(page, "Paragraph 2").fill("December at the east dock.");
  await save(page);
  const tab = await context.newPage();
  await prepare(tab);
  await tab.goto(drive.origin);
  await expect(open(tab, log)).toBeVisible();
  await recovery(
    1,
    "One file open in two tabs",
    "Drive shares the account across tabs. This Office file has one editor at a time. The other tab can still read it.",
    both(page, tab, "Editing tab", "Second tab"),
    async () => {
      await edit(page, log);
      await enter(tab, log);
      await tap(tab, "Edit");
      await expect(tab.getByText(/being edited in another tab/)).toBeVisible();
      await wait(1220);
      await finish(tab);
    },
  );
  await page.bringToFront();
  await drive.stop();
  const note = "At low tide, we counted twelve anemones.";
  try {
    await recovery(
      2,
      "Keep typing offline",
      "The host is stopped. Type a new observation and wait for the encrypted draft to reach local storage. Now close this tab without saving.",
      page,
      async () => {
        await type(page, "Paragraph 2", note, 63);
        await expect(dialog(page).locator(".meta")).toContainText("Draft saved on this device");
        await point(dialog(page).locator(".meta"));
        await wait(1320);
      },
    );
    await page.close();
  } finally {
    await drive.start(false);
  }
  await recovery(
    3,
    "Recover in the second tab",
    "Reopen the log in the same browser. The draft can be downloaded or recovered. Keep the observation and publish it as a new version.",
    tab,
    async () => {
      await enter(tab, log);
      await expect(button(tab, "Recover draft")).toBeVisible();
      const copy = await bytes(tab, () => tap(tab, "Download draft"));
      expect(part(copy.data)).toContain("twelve anemones");
      await tap(tab, "Recover draft");
      await expect(field(tab, "Paragraph 2")).toHaveValue(note);
      await wait(700);
      await save(tab);
    },
  );
  const remote = await browser.newContext();
  const other = await remote.newPage();
  await prepare(other);
  try {
    await pair(tab, other, drive.origin);
    await edit(tab, log);
    await edit(other, log);
    const left = "Field team notes";
    const right = "Station log";
    const views = both(tab, other, "First device", "Paired device");
    await recovery(
      4,
      "A second device has an older version",
      "Two devices opened the same version. The first device changes the title and saves. The paired device still has the original open.",
      views,
      async () => {
        await type(tab, "Paragraph 1", left);
        await save(tab);
      },
    );
    // Prove the peer has received the new head while its editor holds the old one.
    const check = await other.context().newPage();
    try {
      await check.goto(drive.origin);
      await expect(open(check, log)).toBeVisible();
      await sync(check);
      await open(check, log).click();
      await expect(check.getByText(left, { exact: true })).toBeVisible();
    } finally {
      await check.close();
    }
    await other.bringToFront();
    await recovery(
      5,
      "Keep both copies",
      "The second save would overwrite a newer version. Drive warns us and offers to save a conflict copy. Open both files to check their titles.",
      other,
      async () => {
        await type(other, "Paragraph 1", right);
        await tap(other, "Save");
        await expect(other.getByText(/The original changed/)).toBeVisible();
        await wait(1170);
        await tap(other, "Save a copy to My drive");
        const copy = "Survey log (conflict copy).odt";
        await expect(open(other, copy)).toBeVisible();
        for (const [name, title] of [[log, left], [copy, right]]) {
          await enter(other, name);
          await expect(other.getByText(title, { exact: true })).toBeVisible();
          await wait(880);
          await finish(other);
        }
      },
    );
  } finally {
    await remote.close();
    await tab.close();
  }
});

test("Install the full editor, work offline, export PDF and reopen the original formats", async ({ page, context }) => {
  const mirror = process.env.DRIVE_TEST_OFFICE_DIR;
  if (!mirror) throw new Error("Provide a verified Office mirror in DRIVE_TEST_OFFICE_DIR");
  const drive = new Instance([], { DRIVE_OFFICE: mirror });
  await drive.start();
  try {
    await prepare(page);
    const external = new Set<string>();
    const assets = new Set<string>();
    context.on("request", (req) => {
      const url = new URL(req.url());
      if (url.pathname.startsWith("/office/v1/assets/")) assets.add(url.pathname);
      if (/^https?:$/.test(url.protocol) && url.origin !== drive.origin) external.add(url.origin);
    });
    await register(page, drive.setup);
    for (const name of [doc, book, deck]) await sample(page, name);
    await sync(page);
    const preview = page.locator("dialog[open] canvas");
    await layout(
      1,
      "Choose where Office comes from",
      "This host mirrors the full editor. Other hosts can offer the verified download from the vendor, or keep just Quick edit.",
      page,
      async () => {
        await enter(page, doc);
        await tap(page, "Get Office");
        await expect(page.getByText(/downloads from this Drive host/)).toBeVisible();
        await point(button(page, "Install Office"));
        await wait(1200);
      },
    );
    await layout(
      2,
      "Load the layout engine",
      "Drive checks the downloaded components and starts LibreOffice inside this browser. The document opens with its page layout and table styles.",
      page,
      async () => {
        await tap(page, "Install Office");
        await expect(preview).toBeVisible({ timeout: 60_000 });
        await tap(page, "Fit page");
        await wait(1250);
      },
    );
    let pdf: Buffer;
    await layout(
      3,
      "Export the document as a PDF",
      "Page through the report and export a PDF. The browser converts the file locally. In this run every network request stayed on our host.",
      page,
      async () => {
        await tap(page, "Next page", 960);
        await expect(page.getByText("Page 2 of 2")).toBeVisible();
        await tap(page, "Previous page");
        await tap(page, "File options", 840);
        pdf = (await bytes(page, () => tap(page, "Export PDF"))).data;
        expect(pdf.subarray(0, 5).toString()).toBe("%PDF-");
        expect([...external]).toEqual([]);
      },
    );
    await layout(
      4,
      "Open Writer",
      "Choose Edit for full formatting controls. The editor runs inside an isolated frame. We’ll stop the server before typing.",
      page,
      async () => {
        await tap(page, "Edit");
        await expect(page.getByText("Full editor", { exact: true })).toBeVisible();
        await expect(page.frames().find((f) => f.url().endsWith("/office/v1/editor"))!.locator("canvas")).toBeFocused();
        await wait(1040);
      },
    );
    await drive.stop();
    try {
      await layout(
        5,
        "Save while disconnected",
        "Mark the report as revised. The draft is encrypted on this device. Save the Word file while the host is still offline.",
        page,
        async () => {
          await page.keyboard.type("Revised ", { delay: 133 });
          await expect(dialog(page).locator(".meta")).toContainText("Draft saved on this device");
          await wait(860);
          await tap(page, "Save");
          await expect(page.getByText("Saved locally", { exact: true })).toBeVisible();
          await wait(960);
        },
      );
    } finally {
      await drive.start(false);
    }
    await layout(
      6,
      "Verify the synced Word file",
      "The server is back. Wait for sync and reopen the report. We also check the revised text in the downloaded Word file.",
      page,
      async () => {
        await finish(page);
        await sync(page);
        await enter(page, doc);
        await expect(preview).toBeVisible();
        const file = await bytes(page, () => tap(page, "Download original"));
        expect(part(file.data, "word/document.xml")).toContain("Revised");
        await wait(1020);
        await finish(page);
      },
    );
    await layout(
      7,
      "Save the active spreadsheet cell",
      "Open the workbook in Calc. Type a new column heading and use the save shortcut while the cell is still active.",
      page,
      async () => {
        await enter(page, book);
        await expect(preview).toBeVisible();
        await tap(page, "Edit");
        await expect(page.getByText("Full editor", { exact: true })).toBeVisible();
        await page.keyboard.type("Station", { delay: 140 });
        await expect(page.getByText(/Editing cell/)).toBeVisible();
        await wait(840);
        await page.keyboard.press("Control+s");
        await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
        await wait(950);
        await finish(page);
        await sync(page);
      },
    );
    await enter(page, book);
    await expect(preview).toBeVisible();
    const sheet = await bytes(page, () => button(page, "Download original").click());
    const contents = unzipSync(sheet.data);
    const strings = Object.keys(contents).filter((key) => key.startsWith("xl/") && key.endsWith(".xml"))
      .map((key) => new TextDecoder().decode(contents[key])).join("\n");
    expect(strings).toContain("Station");
    expect(strings).toContain("SUM(B2:B3)");
    await finish(page);
    await layout(
      8,
      "Present with the full layout",
      "Present the slide deck with its original colors and typography. Exit the presentation and open the slide editor.",
      page,
      async () => {
        await enter(page, deck);
        await expect(preview).toBeVisible();
        await tap(page, "Present", 1150);
        await tap(page, "Next slide", 1020);
        await tap(page, "Next slide", 1020);
        await tap(page, "End presentation");
        await tap(page, "Edit");
        await expect(page.getByText("Full editor", { exact: true })).toBeVisible();
        await wait(1200);
        await finish(page);
      },
    );
    await add(page, "Report.pdf", pdf!, "application/pdf");
    await sync(page);
    await layout(
      9,
      "Read the PDF in Drive",
      "The exported PDF is now a separate encrypted file. Open it in the browser, move to the appendix and check the original download.",
      page,
      async () => {
        await enter(page, "Report.pdf");
        await expect(preview).toBeVisible();
        await tap(page, "Fit page");
        await tap(page, "Next page", 1330);
        const file = await bytes(page, () => tap(page, "Download original"));
        expect(file.data.equals(pdf)).toBe(true);
        await finish(page);
      },
    );
    await layout(
      10,
      "Remove the optional download",
      "Office settings lists the local installation. Remove it to reclaim space. Quick edit still opens the same report.",
      page,
      async () => {
        await hit(page.getByRole("button", { name: /Account menu for/ }));
        await pick(page, "Office settings");
        await expect(page.getByText("Installed in this browser")).toBeVisible();
        await tap(page, "Remove download", 850);
        await edit(page, doc);
        await expect(field(page, "Paragraph 1")).toHaveValue(/Revised/);
        await wait(980);
      },
    );
    expect(assets.size).toBe(4);
    expect([...external]).toEqual([]);
  } finally {
    await drive.cleanup();
  }
});
