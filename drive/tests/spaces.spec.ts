import type { Page } from "@playwright/test";
import { action, add, button, bytes, choose, dialog, field, heading, open, screenshot, sync } from "./actions";
import { expect, finishSetup, Instance, test } from "./fixtures";
import { Provider } from "./oidc-provider";

async function host(allowVault = true) {
  const drive = new Instance([], {
    FSYNC_OIDC_REGISTRATION: "open",
    FSYNC_LOCAL_LOGIN: "false",
    FSYNC_PLAINTEXT_LOGIN: "true",
    FSYNC_ALLOW_PLAINTEXT: "true",
    FSYNC_ALLOW_E2EE: String(allowVault),
    FSYNC_HOME_CONFIDENTIALITY: "plaintext",
  });
  const provider = new Provider();
  const close = async () => { await drive.cleanup(); await provider.close(); };
  try {
    await provider.start();
    provider.configure(drive);
    await drive.start();
    return { drive, provider, close };
  } catch (error) {
    await close();
    throw error;
  }
}

async function readable(page: Page, origin: string) {
  await page.goto(origin);
  await button(page, "Continue with Northwind").click();
  await button(page, "Open server-readable drive").click();
  await expect(heading(page, "My drive")).toBeVisible();
  await expect(button(page, "Upload")).toBeEnabled();
  await expect(page.locator(".privacy.readable").first()).toBeVisible();
  await expect(page.locator(".key-grid, .pair-values")).toHaveCount(0);
}

async function create(page: Page, name: string, encrypted: boolean) {
  await button(page, "New space").click();
  await field(page, "Space name").fill(name);
  await dialog(page).locator("input[value=" + (encrypted ? "e2ee" : "plaintext") + "]").check();
  await button(page, encrypted ? "Create encrypted space" : "Create server-readable space").click();
  await expect(heading(page, name)).toBeVisible();
  await expect(page.locator(".privacy").first()).toHaveText(encrypted ? "End-to-end encrypted" : "Server-readable");
}

test("OIDC readable home and a second space work on a fresh browser without vault enrollment", async ({page, browser}) => {
  const { drive, close } = await host(false);
  const other = await browser.newContext();
  try {
    await readable(page, drive.origin);
    await expect(button(page, "Unlock encrypted spaces")).toHaveCount(0);
    await add(page, "Welcome.txt", "From the readable home");
    await sync(page);
    await page.reload();
    await expect(open(page, "Welcome.txt")).toBeVisible();
    await create(page, "Family library", false);
    await expect(open(page, "Welcome.txt")).toHaveCount(0);
    await add(page, "Archive.txt", "Across devices");
    await sync(page);
    await drive.stop();
    await drive.start(false);
    const fresh = await other.newPage();
    await readable(fresh, drive.origin);
    await expect(open(fresh, "Welcome.txt")).toBeVisible();
    await button(fresh, "Family library").click();
    await expect(open(fresh, "Archive.txt")).toBeVisible();
    const downloaded = await bytes(fresh, () => action(fresh, "Archive.txt", "Download"));
    expect(downloaded.data.toString()).toBe("Across devices");
    await expect(button(fresh, "Unlock encrypted spaces")).toHaveCount(0);
  } finally { await other.close(); await close(); }
});

test("a readable OIDC session stays separate from an encrypted vault until explicit approval", async ({ page, browser }) => {
  const { drive, close } = await host();
  const other = await browser.newContext();
  try {
    await readable(page, drive.origin);
    await add(page, "Shared.txt", "Server-readable");
    await sync(page);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await create(page, "Confidential", true);
    await add(page, "Private.txt", "Private vault body");
    await sync(page);
    await page.reload();
    await button(page, "Confidential").click();
    await expect(open(page, "Private.txt")).toBeVisible();
    const fresh = await other.newPage();
    await readable(fresh, drive.origin);
    await expect(open(fresh, "Shared.txt")).toBeVisible();
    await expect(button(fresh, "Confidential")).toHaveCount(0);
    await expect(open(fresh, "Private.txt")).toHaveCount(0);
    await button(fresh, "Unlock encrypted spaces").click();
    await button(fresh, "Cancel request").click();
    await expect(open(fresh, "Shared.txt")).toBeVisible();
    await expect(button(fresh, "Confidential")).toHaveCount(0);
    await button(fresh, "Unlock encrypted spaces").click();
    const displayed = fresh.locator(".pair-values strong");
    await expect(displayed).toHaveCount(2);
    await button(page, "Devices").click();
    const requested = dialog(page).locator(".pair-values strong");
    await expect(requested).toHaveCount(2);
    for (const n of [0,1]) {
      expect(await displayed.nth(n).innerText() === await requested.nth(n).innerText()).toBe(true);
    }
    await field(page, "Both values match my other device").check();
    await button(page, "Approve device").click();
    await button(page, "Close").click();
    await button(fresh, "Confidential").click();
    await expect(open(fresh, "Private.txt")).toBeVisible();
    const downloaded = await bytes(fresh, () => action(fresh, "Private.txt", "Download"));
    expect(downloaded.data.toString()).toBe("Private vault body");
    await fresh.reload();
    await expect(button(fresh, "Confidential")).toBeVisible();
    await button(fresh, "My drive").first().click();
    await expect(open(fresh, "Shared.txt")).toBeVisible();
  } finally { await other.close(); await close(); }
});

test("copying across spaces requires an explicit destination and keeps independent files and documents", async ({page}) => {
  const { drive, close } = await host();
  try {
    await readable(page, drive.origin);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await create(page, "Vault", true);
    const original = "Trail map and meeting point";
    await add(page, "Itinerary.txt", original);
    await sync(page);
    await screenshot(page, "mixed-vault");
    const copyOutside = async () => {
      await action(page, "Itinerary.txt", "Make a copy");
      await expect(button(page, "Copy here")).toBeEnabled();
      await dialog(page).locator("select").selectOption({label:"My drive · Server-readable"});
      await expect(dialog(page)).toContainText("host can read this copy");
      await field(page, "Copy name").fill("Trip plan.txt");
      await expect(button(page, "Create server-readable copy")).toBeEnabled();
    };
    await copyOutside();
    await button(page, "Cancel").click();
    await button(page, "My drive").first().click();
    await expect(open(page, "Trip plan.txt")).toHaveCount(0);
    await button(page, "Vault").click();
    await copyOutside();
    await screenshot(page, "mixed-copy");
    await button(page, "Create server-readable copy").click();
    await expect(dialog(page)).toHaveCount(0);
    await sync(page);
    await expect(open(page, "Itinerary.txt")).toBeVisible();
    await button(page, "My drive").first().click();
    await expect(open(page, "Trip plan.txt")).toBeVisible();
    const download = await bytes(page, () => action(page, "Trip plan.txt", "Download"));
    expect(download.data.toString()).toBe(original);

    const editor = page.getByRole("textbox", {name:"Document text"});
    await button(page, "More upload options").click();
    await choose(page, "Collaborative document");
    await field(page, "Document name").fill("Journal");
    await button(page, "Create document").click();
    await editor.fill("First day");
    await button(page, "Done").click();
    await sync(page);
    await action(page, "Journal", "Make a copy");
    await dialog(page).locator("select").selectOption({label:"Vault · End-to-end encrypted"});
    await expect(dialog(page)).not.toContainText("host can read this copy");
    await button(page, "Copy here").click();
    await expect(dialog(page)).toHaveCount(0);
    await sync(page);
    await button(page, "Vault").click();
    await open(page, "Copy of Journal").click();
    await expect(editor).toHaveText("First day");
    await editor.fill("Private entry");
    await button(page, "Done").click();
    await sync(page);
    await page.reload();
    await button(page, "My drive").first().click();
    await open(page, "Journal").click();
    await expect(editor).toHaveText("First day");
    await button(page, "Done").click();
    await button(page, "Vault").click();
    await open(page, "Copy of Journal").click();
    await expect(editor).toHaveText("Private entry");
  } finally { await close(); }
});
