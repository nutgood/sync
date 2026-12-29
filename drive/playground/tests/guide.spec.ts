import type { Page } from "@playwright/test";
import { test, expect, offline, button } from "./browser";
import { sourcesByStep } from "../src/guide/sources";

type Choice = "first" | "last" | "middle";
const lessonId = (page: Page) => new URL(page.url()).hash.split("/")[1] ?? "start";
async function readLesson(page: Page, pick: Choice, phone = false) {
  const code = page.locator(".proof").getByRole("button", { name: "Read the Rust code" });
  const links = sourcesByStep[lessonId(page)] ? 1 : 0;
  const task = page.locator(".task");
  await expect(task).toBeVisible();
  async function checkWidth() {
    if (!phone) return;
    const overflow = await page.evaluate(() => {
      const problems: string[] = [];
      const root = document.documentElement;
      if (root.scrollWidth > root.clientWidth + 1) problems.push("Page extends beyond screen");
      for (const el of document.querySelectorAll<HTMLElement>(".task p,.proof p,.intro p,.task button,.intro h1,h2")) {
        if (el.offsetWidth && el.scrollWidth > el.clientWidth + 2) problems.push(el.innerText);
      }
      return problems;
    });
    expect(overflow).toEqual([]);
  }
  await checkWidth();
  const steps = page.getByRole("group", { name: "Lesson steps" }).getByRole("button");
  const count = await steps.count();
  expect(count).toBeGreaterThan(0);
  for (let i = 0; i < count; i++) {
    await expect(steps.nth(i)).toHaveAttribute("aria-current", "step");
    const choices = task.locator(".options button");
    if (await choices.count()) {
      const button = pick === "middle" ? choices.nth(1) : pick === "last" ? choices.last() : choices.first();
      await button.click();
      await expect(button).toHaveAttribute("aria-pressed", "true");
    }
    await task.locator("form .primary").click();
    const after = i + 1 < count ? page.locator(".path [aria-current=step]").filter({
      hasText: (await steps.nth(i + 1).locator("span").last().innerText()).trim(),
    }) : task.locator(".complete");
    await expect(after.or(task.getByRole("alert"))).toBeVisible();
    expect(await task.getByRole("alert").allTextContents()).toEqual([]);
    await expect(page.locator(".proof h2")).not.toBeEmpty();
    await expect(code).toHaveCount(links);
    await checkWidth();
  }
  await expect(task.locator(".complete")).toBeVisible();
}

test("complete every chapter and replay every SQLite transaction offline", async ({ page }) => {
  test.setTimeout(240_000);
  await page.goto(offline);
  const lessons = page.getByRole("navigation", { name: "Lessons" }).getByRole("button");
  await expect(button(page, "Open both copies")).toBeVisible();
  const count = await lessons.count();
  expect(count).toBeGreaterThanOrEqual(37);
  const visited: string[] = [];
  for (let i = 0; i < count; i++) {
    await test.step(await lessons.nth(i).innerText(), async () => {
      visited.push(lessonId(page));
      await expect(lessons.nth(i)).toHaveAttribute("aria-current", "page");
      await readLesson(page, "first");
      await expect(lessons.nth(i)).toHaveClass(/\bdone\b/);
      if (i + 1 < count) await page.locator(".task .primary").click();
    });
  }
  await expect(page.locator(".progress")).toContainText(count + " of " + count + " done");
  // A misspelled lesson ID would leave out its links to the code.
  expect(Object.keys(sourcesByStep).filter(id => !visited.includes(id))).toEqual([]);
  const { problems, requests, rollbacks } = await page.evaluate(() => window.audit);
  expect(problems).toEqual([]);
  expect(requests).toBeGreaterThan(100);
  expect(rollbacks).toBeGreaterThan(0);
});

test("review a previous step without sending the change again", async ({ page }) => {
  await page.goto(offline);
  await readLesson(page, "last");
  await expect(page.locator(".proof .sample").last()).toContainText("12.");
  const requests = await page.evaluate(() => window.audit.requests);
  await page.getByRole("group", { name: "Lesson steps" }).getByRole("button").nth(1).click();
  await expect(page.locator(".task")).toContainText("Your choice");
  await expect(page.locator(".proof .sample").last()).toContainText("10.");
  await button(page, "See what happened").click();
  await expect(page.locator(".proof .sample").first()).toContainText("12.");
  expect(await page.evaluate(() => window.audit.requests)).toBe(requests);
});

test("try the other choices on a narrow phone without clipping the instructions", async ({ page }) => {
  test.setTimeout(240_000);
  await page.setViewportSize({ width: 320, height: 700 });
  await page.goto(offline);
  await expect(button(page, "Open both copies")).toBeVisible();
  await button(page, "Open lessons").click();
  const lessons = page.getByRole("navigation", { name: "Lessons" }).getByRole("button");
  const count = await lessons.count();
  expect(count).toBeGreaterThanOrEqual(37);
  await button(page, "Close lesson list").click();
  for (let i = 0; i < count; i++) {
    const heading = page.locator(".intro h1");
    const title = await heading.innerText();
    await test.step(title, async () => {
      await readLesson(page, "last", true);
      if (i + 1 < count) {
        await page.locator(".task .primary").click();
        await expect(heading).not.toHaveText(title);
      }
    });
  }
  await button(page, "Open lessons").click();
  await expect(page.locator(".progress")).toContainText(count + " of " + count + " done");
});

test("try the middle option in every three-way choice", async ({ page }) => {
  for (const id of ["folders", "large-files", "encryption", "homes", "sqlite"]) {
    await test.step(id, async () => {
      await page.goto(offline + "#guide/" + id);
      await expect(page.locator(".task form")).toBeVisible();
      await readLesson(page, "middle");
    });
  }
});

test("use the keyboard to reach a lesson and return to the page on a phone", async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 740 });
  await page.goto(offline + "#guide/file-keys");
  const toggle = button(page, "Open lessons");
  await toggle.focus();
  await page.keyboard.press("Enter");
  const current = page.getByRole("navigation", { name: "Lessons" }).locator("[aria-current=page]");
  await expect(current).toBeFocused();
  await expect(current).toBeInViewport();
  await expect(page.locator(".learning main")).toHaveJSProperty("inert", true);
  await page.keyboard.press("Escape");
  await expect(toggle).toBeFocused();
  await expect(page.locator(".learning main")).toHaveJSProperty("inert", false);
  await expect(page.getByRole("main")).toBeVisible();
  await toggle.click();
  await page.setViewportSize({ width: 1150, height: 820 });
  await expect(page.getByRole("main")).toBeVisible();
  await expect(page.locator(".task form")).toBeVisible();
});

test("follow one small upload through both database transactions", async ({page}) => {
  await page.goto(offline + "#guide/first-file");
  await button(page, "Save on laptop").click();
  await button(page, "Send to server").click();
  const result = page.locator(".proof");
  await expect(result).toContainText("Set aside space");
  await expect(result).toContainText("Save the bytes");
  await expect(result).toContainText("Add the change");
  await result.getByText("Why does one request take two transactions?").click();
  await expect(result.getByText(/your phone never sees an unfinished note/)).toBeVisible();
  await button(page, "See the upload request").click();
  await expect(page.getByText(/\/commit$/).first()).toBeVisible();
});
