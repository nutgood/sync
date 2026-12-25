import type { Page } from "@playwright/test";
import { action, add, button, bytes, dialog, field, heading, open, sync } from "./actions";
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
