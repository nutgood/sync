import { button, expect, offline, sendAndSync, test } from "./browser";

test("run every API tour on a fresh server without resetting the workspace", async ({ page }) => {
  await page.goto(offline + "#playground");
  await sendAndSync(page);
  await expect(button(page, /Inspect transaction/)).toBeVisible();
  for (const [set, count] of [["Core API", 40], ["Extensions", 19], ["Apps", 7]] as const) {
    await button(page, "API explorer").click();
    await button(page, set + " · " + count).click();
    await button(page, "Run all " + count).click();
    await expect(page.getByText(count + " of " + count + " calls verified", { exact: true }))
      .toBeVisible({ timeout: 50_000 });
    await button(page, "Back to workspace").click();
  }
  await button(page, "Browse files").click();
  await expect(button(page, /hello\.txt/)).toBeVisible();
});
