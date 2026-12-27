import type { Page } from "@playwright/test";
import { test, expect, offline, button } from "./browser";

async function readLesson(page: Page, chooseLast: boolean) {
  const task = page.locator(".task");
  await expect(task).toBeVisible();
  const steps = page.getByRole("group", { name: "Lesson steps" }).getByRole("button");
  const count = await steps.count();
  expect(count).toBeGreaterThan(0);
  for (let i = 0; i < count; i++) {
    await expect(steps.nth(i)).toHaveAttribute("aria-current", "step");
    const choices = task.locator(".options button");
    if (await choices.count()) await (chooseLast ? choices.last() : choices.first()).click();
    await task.locator("form .primary").click();
    const after = i + 1 < count ? page.locator(".path [aria-current=step]").filter({
      hasText: (await steps.nth(i + 1).locator("span").last().innerText()).trim(),
    }) : task.locator(".complete");
    await expect(after.or(task.getByRole("alert"))).toBeVisible();
    expect(await task.getByRole("alert").allTextContents()).toEqual([]);
    await expect(page.locator(".proof h2")).not.toBeEmpty();
  }
  await expect(task.locator(".complete")).toBeVisible();
}

test("complete every chapter and replay every SQLite transaction offline", async ({ page }) => {
  test.setTimeout(240_000);
  await page.goto(offline);
  const lessons = page.getByRole("navigation", { name: "Lessons" }).getByRole("button");
  await expect(button(page, "Open both copies")).toBeVisible();
  const count = await lessons.count();
  expect(count).toBeGreaterThanOrEqual(29);
  for (let i = 0; i < count; i++) {
    await test.step(await lessons.nth(i).innerText(), async () => {
      await expect(lessons.nth(i)).toHaveAttribute("aria-current", "page");
      await readLesson(page, false);
      await expect(lessons.nth(i)).toHaveClass(/\bdone\b/);
      if (i + 1 < count) await page.locator(".task .primary").click();
    });
  }
  await expect(page.locator(".progress")).toContainText(count + " of " + count + " done");
  const { problems, requests, rollbacks } = await page.evaluate(() => window.audit);
  expect(problems).toEqual([]);
  expect(requests).toBeGreaterThan(100);
  expect(rollbacks).toBeGreaterThan(0);
});

test("review a previous step without sending the change again", async ({ page }) => {
  await page.goto(offline);
  await readLesson(page, true);
  await expect(page.locator(".proof .sample").last()).toContainText("12.");
  const requests = await page.evaluate(() => window.audit.requests);
  await page.getByRole("group", { name: "Lesson steps" }).getByRole("button").nth(1).click();
  await expect(page.locator(".task")).toContainText("Your choice");
  await expect(page.locator(".proof .sample").last()).toContainText("10.");
  await button(page, "See what happened").click();
  await expect(page.locator(".proof .sample").first()).toContainText("12.");
  expect(await page.evaluate(() => window.audit.requests)).toBe(requests);
});
