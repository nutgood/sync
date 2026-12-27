import { button, expect, offline, test } from "./browser";

test("compare two selected records without assuming they belong to one file", async ({ page }) => {
  await page.goto(offline + "#playground");
  await button(page, "Send & sync").click();
  await button(page, "Keys & signatures").click();
  await button(page, "Compare views").click();
  await page.getByText("Compare stored versions", { exact: true }).click();
  const panel = page.locator(".saves");
  const values = panel.locator(".origins button code");
  const label = panel.getByRole("button", { name: /^File label/ });
  await expect(label).toContainText("Different");
  await expect(panel.getByRole("button", { name: /^Space key number/ })).toContainText("Same");
  await expect(page.getByLabel("Compare with").locator("option:checked")).toContainText("Other file");
  await expect(panel).not.toContainText("hello.txt");
  const ids = await values.allTextContents();
  expect(ids[0]).toMatch(/^[0-9a-f]{64}$/);
  expect(ids[0]).not.toEqual(ids[1]);
  await page.getByLabel("Stored version").selectOption({ index: 1 });
  await expect(values).toHaveText(ids.reverse());
  await panel.getByRole("button", { name: /^Part IDs/ }).click();
  await expect(panel).toContainText("A small file can fit inside its list.");
  await label.click();
  await values.first().click();
  await expect(page.locator(".title h3").filter({ hasText: "version" })).toBeVisible();
});
