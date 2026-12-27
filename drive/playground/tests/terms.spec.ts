import { button, expect, offline, test } from "./browser";
import { terms, findTerms, named } from "../src/guide/terms/index";

test("look up a term by its SDK name without losing an edit", async ({ page }) => {
  await page.goto(offline + "#guide/one-save");
  const input = page.getByRole("textbox", { name: "Shopping list" });
  await input.fill("My shopping list");
  await button(page, "Sync terms").click();
  const dialog = page.getByRole("dialog", { name: "Sync terms" });
  const article = dialog.getByRole("region", { name: "Definition" });
  const field = dialog.getByLabel("Find a term");
  for (const [query, term] of [
    ["album", "Collection"], ["Library::collection", "Collection"],
    ["Merge::Counter", "Counter"], ["FDC1", "Text selection"], ["K_op", "Change key"],
  ]) {
    await field.fill(query);
    await expect(article.getByRole("heading", { name: term, exact: true })).toBeVisible();
  }
  await article.getByRole("button", { name: "Space key", exact: true }).click();
  await expect(article.getByRole("heading", { name: "Space key" })).toBeVisible();
  await button(page, "Previous term").click();
  await expect(field).toHaveValue("K_op");
  await button(page, "Close terms").click();
  await expect(input).toHaveValue("My shopping list");
});

test("resolve each term, related entry and link to SQLite", async ({ page }) => {
  await page.goto(offline);
  await expect(button(page, "Open both copies")).toBeVisible();
  const tables = await page.evaluate(() => window.audit.tables);
  expect(named.size).toBe(terms.length);
  for (const term of terms) {
    expect(findTerms(term.name)[0]?.name).toBe(term.name);
    for (const name of term.see ?? []) expect(named.has(name), term.name + " → " + name).toBe(true);
    if (term.table) expect(tables, term.name).toContain(term.table);
  }
});
