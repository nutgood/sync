import { button, expect, offline, test } from "./browser";
import { destinations, keyPath, origins, steps } from "../src/guide/key-paths";

test("trace every route on the key map without sending a request or losing the draft", async ({ page }) => {
  test.setTimeout(120_000);
  await page.goto(offline + "#guide/server-view");
  const draft = page.getByLabel("Place to meet");
  await draft.fill("Outside the library");
  const before = await page.evaluate(() => window.audit.requests);
  await button(page, "Key map").click();
  const map = page.getByRole("dialog", { name: "Key map" });
  const route = map.getByRole("group", { name: "Steps on the key map" });
  const info = map.getByRole("region", { name: "How this key works" });
  const visited = new Set<string>();
  for (const start of origins) {
    await map.getByLabel("Start with").selectOption({ label: start.name });
    for (const goal of destinations) {
      await map.getByLabel("Try to").selectOption({ label: goal.name });
      const { path, blocked } = keyPath(start, goal);
      const names = path.map(k => steps[k].title);
      const buttons = route.getByRole("button");
      expect(await buttons.evaluateAll(list => list.map(el => el.getAttribute("aria-label")))).toEqual(names);
      expect(blocked).toBe(["server", "identity"].includes(start.id));
      if (blocked) {
        await expect(info).toContainText("Access stops here");
        await expect(info).toContainText("To " + goal.name.toLowerCase());
      }
      for (const [i, k] of path.entries()) {
        if (visited.has(k)) continue;
        await buttons.nth(i).click();
        await expect(info.getByRole("heading", { name: names[i], exact: true })).toBeVisible();
        await expect(info.getByRole("button", { name: /Open lesson|Back to/ })).toBeVisible();
        await expect(info.getByRole("button", { name: "Read the Rust code" })).toBeVisible();
        const details = info.locator("details");
        await details.locator("summary").click();
        await expect(details.locator("p").first()).toBeVisible();
        visited.add(k);
      }
    }
  }
  expect([...visited].sort()).toEqual(Object.keys(steps).sort());
  await page.keyboard.press("Escape");
  await expect(draft).toHaveValue("Outside the library");
  expect(await page.evaluate(() => window.audit.requests)).toBe(before);
});

test("switch from server records to a paired phone and try the corresponding lesson on a phone", async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 650 });
  await page.goto(offline);
  await button(page, "Open lessons").click();
  await button(page, "Key map").click();
  const map = page.getByRole("dialog", { name: "Key map" });
  await map.getByLabel("Start with").selectOption({ label: "The server’s records" });
  await button(page, "Try a paired phone").click();
  const steps = map.getByRole("group", { name: "Steps on the key map" });
  await expect(steps.getByRole("button")).toHaveCount(8);
  const first = map.getByRole("button", { name: "Use the phone’s private key" });
  const last = map.getByRole("button", { name: "Read a part of a large file" });
  await expect(first).toBeInViewport({ ratio: 1 });
  await expect(last).toBeInViewport({ ratio: 1 });
  await last.click();
  await button(page, "Read the Rust code").click();
  const source = page.getByRole("dialog", { name: "Sync source code" });
  await expect(source).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(source).toHaveCount(0);
  await expect(last).toHaveAttribute("aria-current", "step");
  await button(page, "Try the lesson").click();
  await expect(page).toHaveURL(offline + "#guide/padding");
  await expect(button(page, "Compare two sizes")).toBeVisible();
});

test("keep the key map and the current lesson in reach at the end of the guide", async ({ page }) => {
  await page.setViewportSize({ width: 1180, height: 665 });
  await page.goto(offline + "#guide/checkpoints");
  const map = button(page, "Key map");
  const current = page.getByRole("navigation", { name: "Lessons" }).locator("[aria-current=page]");
  await expect(current).toBeInViewport({ ratio: 1 });
  await expect(map).toBeInViewport({ ratio: 1 });
  await page.setViewportSize({ width: 690, height: 320 });
  await button(page, "Open lessons").click();
  await expect(current).toBeInViewport({ ratio: 1 });
  await expect(map).toBeInViewport({ ratio: 1 });
  await map.click();
  const dialog = page.getByRole("dialog", { name: "Key map" });
  const step = dialog.locator(".step");
  await expect(step.getByRole("heading")).toHaveText("Use the phone’s private key");
  await expect(step.locator("p")).toBeInViewport({ ratio: 1 });
  await dialog.getByRole("button", { name: "Next step" }).click();
  await expect(step.getByRole("heading")).toHaveText("Open the account key");
  await expect(step.locator("p")).toBeInViewport({ ratio: 1 });
  await expect(dialog.getByLabel("Try to")).toBeInViewport({ ratio: 1 });
  await page.keyboard.press("Escape");
  await expect(page.getByRole("main")).toHaveJSProperty("inert", false);
  await expect(button(page, "Open lessons")).toBeFocused();
  // The map can open while Rust is still loading. The selected lesson
  // must become usable even if we closed the map before its first snapshot.
  await expect(button(page, "Send three edits")).toBeEnabled();
});
