import { randomBytes } from "node:crypto";
import type { Page } from "@playwright/test";
import { action, add, button, bytes, choose, dialog, field, newFolder, open, pair, screenshot, sync } from "./actions";
import { diagnose, expect, register, test } from "./fixtures";

async function tools(page: Page) {
  await page.getByRole("button", { name:/Account menu for/ }).click();
  await choose(page, "Developer tools");
  await expect(dialog(page)).toContainText("Verified log");
}

const pixel = (page: Page, i: number) => dialog(page).locator('[data-pixel="' + i + '"] rect');

test("two devices combine sparse mosaic edits and exchange an encrypted blob outside the tree", async ({ page, drive, browser }) => {
  diagnose(page);
  await register(page, drive.setup, "remy");
  await add(page, "Reading list.txt", "Three essays");
  const other = await browser.newPage();
  try {
    diagnose(other);
    await pair(page, other, drive.origin, "remy");
    await tools(page);
    await tools(other);
    await expect(dialog(page).locator("summary").first()).toBeVisible();
    await dialog(page).locator("summary").first().click();
    await expect(dialog(page)).toContainText("Batch hash");
    await expect(dialog(page).locator("dd").first()).toHaveText(/^[0-9a-f]{64}$/);

    await button(page, "Mosaic").click();
    await button(other, "Mosaic").click();
    await expect(pixel(other, 0)).toHaveAttribute("fill", "#ffffff");
    await button(page, "Try sunset").click();
    await expect(pixel(page, 0)).toHaveAttribute("fill", "#72c0ff");
    await button(page, "Reset").click();
    await expect(pixel(page, 0)).toHaveAttribute("fill", "#ffffff");
    await button(page, "Try sunset").click();
    await button(page, "Save mosaic").click();
    await expect(pixel(other, 0)).toHaveAttribute("fill", "#72c0ff");

    // Leave an unsaved mark in one browser. A different edit arriving over
    // the live connection must survive the first browser's eventual save.
    await button(page, "Violet").click();
    await button(page, "Column 1, row 5").click();
    await button(page, "Close").click();
    await button(page, "Keep editing").click();
    await expect(pixel(page, 48)).toHaveAttribute("fill", "#8761e9");
    await button(other, "Violet").click();
    await button(other, "Column 2, row 5").click();
    await button(other, "Save mosaic").click();
    await expect(pixel(page, 49)).toHaveAttribute("fill", "#8761e9");
    await expect(pixel(page, 48)).toHaveAttribute("fill", "#8761e9");
    await button(page, "Save mosaic").click();
    await expect(pixel(other, 48)).toHaveAttribute("fill", "#8761e9");
    await expect(pixel(other, 49)).toHaveAttribute("fill", "#8761e9");
    await expect(dialog(other)).toContainText("3 changes · 2 devices");
    await screenshot(other, "developer-mosaic");
    await other.setViewportSize({ width:390, height:844 });
    await expect.poll(() => dialog(other).evaluate(el => el.scrollWidth - el.clientWidth)).toBe(0);
    await screenshot(other, "developer-mosaic-mobile");

    await button(page, "Blobs").click();
    await button(other, "Blobs").click();
    await expect(dialog(other)).toContainText("No blobs stored");
    const name = "elevation.tile";
    const payload = randomBytes(131_103);
    const transmitted: Buffer[] = [];
    page.on("request", r => {
      const data = r.postDataBuffer();
      if (data) transmitted.push(data);
    });
    await field(page, "Select a blob").setInputFiles({ name, mimeType:"application/octet-stream", buffer:payload });
    await expect(dialog(page)).toContainText(name);
    await expect(dialog(other)).toContainText(name);
    const manifest = await dialog(page).locator("code").innerText();
    expect(manifest).toMatch(/^[0-9a-f]{64}$/);
    await expect(dialog(other).locator("code")).toHaveText(manifest);
    await screenshot(page, "developer-blobs");
    const result = await bytes(other, () => button(other, "Download " + name).click());
    expect(result.name).toBe(name);
    expect(result.data.equals(payload)).toBe(true);
    expect(transmitted.some(b => b.includes(name) || b.includes(payload.subarray(0, 64)))).toBe(false);

    await button(page, "Event log").click();
    await expect(dialog(page)).toContainText("snapshot");
    await screenshot(page, "developer-log");
    await button(page, "Close").click();
    await expect(open(page, name)).toHaveCount(0);
    await expect(open(page, "Reading list.txt")).toBeVisible();
  } finally { await other.close(); }
});

test("the verified log pages forward without repeating earlier batches", async ({ page, drive }) => {
  await register(page, drive.setup, "rory");
  // One selection of small files is a single signed batch. Create
  // enough independent changes to exercise the next page as well.
  for (let i = 0; i < 17; i++) await newFolder(page, "Folder " + i);
  const files = Array.from({ length:18 }, (_, i) => ({
    name:"Batch " + i + ".txt", mimeType:"text/plain", buffer:Buffer.from("event " + i),
  }));
  await field(page, "Select files to upload").setInputFiles(files);
  await expect(open(page, "Batch 17.txt")).toBeVisible();
  await expect(page.locator(".sync-state")).toContainText("Synced");
  await tools(page);
  await expect(dialog(page).locator("summary")).toHaveCount(16);
  await button(page, "Load more batches").click();
  await expect(button(page, "Load more batches")).toHaveCount(0);
  const seq = await dialog(page).locator("summary .seq").allTextContents();
  expect(seq.length).toBeGreaterThanOrEqual(18);
  expect(new Set(seq).size).toBe(seq.length);
  await expect(dialog(page).locator("summary .kinds").filter({hasText:/version × 18/i})).toHaveCount(1);
});

test("a reader can inspect a shared space but cannot publish, paint or upload a blob", async ({ page, drive, browser }) => {
  await register(page, drive.setup, "river");
  const guest = await browser.newPage();
  try {
    await register(guest, drive.invite(), "reese");
    await newFolder(page,"Sketchbook");
    await open(page,"Sketchbook").click();
    await add(page,"Palette.txt","Deep blue");
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await action(page,"Sketchbook","Share");
    await field(page,"Username or email").fill("reese");
    await field(page,"Permission").selectOption("reader");
    await button(page,"Create invitation").click();
    const url = await field(page,"Private invitation").inputValue();
    await button(page,"Manage access").click();
    await button(guest,"Shared").click();
    await button(guest,"Open invitation").click();
    await field(guest,"Invitation link").fill(url);
    await button(guest,"Check invitation").click();
    await button(guest,"Accept invitation").click();
    const account = await dialog(guest).locator("code").innerText();
    await button(guest,"Done").click();
    await button(page,"Refresh access").click();
    await button(page,"Review request").click();
    await expect(dialog(page).locator("code").first()).toHaveText(account);
    await button(page,"Grant access").click();
    await expect(field(page,"Member permission")).toHaveValue("reader");
    await sync(guest);
    await open(guest, "Sketchbook").click();
    await expect(open(guest, "Palette.txt")).toBeVisible();
    await button(guest, "File views").click();
    await expect(dialog(guest)).toContainText("Palette.txt");
    await expect(button(guest, "Publish index")).toHaveCount(0);
    await button(guest, "Close").click();
    await tools(guest);
    await expect(dialog(guest)).toContainText("View only");
    await button(guest, "Mosaic").click();
    await expect(button(guest, "Column 1, row 1")).toBeDisabled();
    await expect(button(guest, "Save mosaic")).toHaveCount(0);
    await button(guest, "Blobs").click();
    await expect(dialog(guest)).toContainText("No blobs stored");
    await expect(button(guest, "Upload blob")).toHaveCount(0);
  } finally { await guest.close(); }
});
