import { button, expect, offline, test } from "./browser";

test("follow one save from the cryptographic calls back to the matching HTTP request", async ({ page }) => {
  await page.goto(offline + "#guide/one-save");
  await button(page, "Save on laptop").click();
  await button(page, /No, it can use/).click();
  await button(page, "Send the list").click();
  const bars = page.locator(".proof .call-bars");
  await expect(bars.getByRole("button", { name: /^Check signature/ }).locator("b")).toHaveText(["1", "1"]);
  await expect(bars.getByRole("button", { name: /^Open/ }).locator("b").last()).toHaveText("0");
  await button(page, "Get the file names").click();
  await expect(page.locator(".proof .facts")).toContainText("list.txt");
  await button(page, "Read the shopping list").click();
  await bars.getByRole("button", { name: /^Make a key/ }).click();
  const panel = page.locator(".measurements");
  await expect(panel.getByText("fsync manifest key v1")).toBeVisible();
  await panel.getByRole("button", { name: "Key derivation" }).click();
  await expect(page.getByRole("dialog").getByRole("heading", { name: "Key derivation" })).toBeVisible();
  await page.keyboard.press("Escape");
  await panel.getByRole("button", { name: /^Use a keyed hash/ }).click();
  await panel.getByRole("button", { name: /HTTP server/ }).first().click();
  await button(page, "See encryption calls").click();
  await expect(panel.locator("select option:checked")).toContainText("HTTP server");
  await expect(panel.locator(".call-bars button span:nth-child(2) b")).toHaveText(Array(9).fill("0"));
  await expect(panel.getByRole("button", { name: /^Open/ }).locator("b").last()).toHaveText("0");
});
