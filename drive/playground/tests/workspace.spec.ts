import type { Page } from "@playwright/test";
import { button, expect, offline, test } from "./browser";

async function network(page: Page, change: (dialog: ReturnType<Page["getByRole"]>) => Promise<unknown>) {
  await button(page, "Network").click();
  const dialog = page.getByRole("dialog");
  await change(dialog);
  await dialog.getByRole("button", { name: "Close" }).click();
}

test("keep each live request with its reply on a slow connection", async ({ page }) => {
  await page.goto(offline + "#playground/documents");
  await button(page, "Open document").click();
  await button(page, "Start realtime").click();
  await expect(button(page, "Stop realtime")).toBeEnabled();
  await network(page, async dialog => {
    for (const name of ["Laptop", "Phone"]) {
      await dialog.getByLabel(name + " latency").selectOption("500");
      await expect(page.locator(".feedback .spinner")).toHaveCount(0);
    }
    // Leave the upload to the live connection.
    await dialog.getByRole("checkbox").uncheck();
  });
  await button(page, "API explorer").click();
  const call = page.locator(".endpoint").filter({ has: page.getByText("/v1/spaces/{space_id}/chunks/read", { exact: true }) });
  const reads = async () => parseInt(await call.locator(".hits").innerText()) || 0;
  const before = await reads();
  const requests = await page.evaluate(() => window.audit.requests);
  await page.getByText("Named versions & copies").click();
  await page.getByLabel("Name this revision on laptop").fill("Slow save");
  await button(page, "Save version").click();
  // The phone hears about the change and asks for its contents.
  await expect.poll(reads).toBe(before + 1);
  expect(await page.evaluate(() => window.audit.requests)).toBeGreaterThan(requests);
  // Stop while the laptop waits to send another change. The request has to
  // end in the trace too.
  await page.getByLabel("Name this revision on laptop").fill("Stopped save");
  await button(page, "Save version").click();
  await button(page, "Stop realtime").click();
  await expect(button(page, "Start realtime")).toBeEnabled();
});

test("change a quota while the laptop cannot reach the server", async ({ page }) => {
  await page.goto(offline + "#playground/spaces");
  await button(page, "Quotas").click();
  const limit = page.getByLabel("Limit in MiB");
  const status = page.locator(".experiment").getByRole("status");
  const saved = () => page.evaluate(() => window.audit.quotas);
  for (const name of ["Laptop online", "Sync server online"]) {
    const connection = page.getByRole("switch", { name });
    await connection.click();
    await expect(connection).toHaveAttribute("aria-checked", "false");
    await limit.fill("1");
    await button(page, "Commit").click();
    await expect(status).toContainText("Saved the new limit of 1.0 MiB. Could not read the usage");
    expect(await saved()).toContain(1048576);
    await limit.fill("2");
    await button(page, "Try rollback").click();
    await expect(status).toContainText("Rolled back the attempted 2.0 MiB limit. The saved limit did not change.");
    await expect(button(page, /Inspect rollback/)).toBeVisible();
    expect(await saved()).toContain(1048576);
    await button(page, "Use plan default").click();
    await expect(status).toContainText("Restored the limit from the plan. Could not read the usage");
    expect(await saved()).not.toContain(1048576);
    await expect(page.locator(".feedback.error")).toHaveCount(0);
    await connection.click();
    await expect(connection).toHaveAttribute("aria-checked", "true");
  }
  await limit.fill("1");
  await button(page, "Commit").click();
  await expect(page.getByText(/of 1\.0 MiB/)).toBeVisible();
  await expect(status).toHaveCount(0);
});
