import { credentials, expect, finishSetup, openSetup, test } from "./fixtures";

test("saved recovery groups start at FSMK1 and stay readable on a small screen", {tag:"@home-profile"}, async ({ drive, page }) => {
  await page.setViewportSize({ width: 340, height: 780 });
  await openSetup(page, drive.setup);
  await credentials(page, "field", true, "Home");
  const grid = page.locator(".key-grid");
  await expect(grid.locator("span")).toHaveCount(16);
  await expect(grid.locator("small").first()).toHaveText("Group 1");
  await expect(grid.locator("code").first()).toHaveText("FSMK1");
  await expect(grid.locator("small").last()).toHaveText("Group 16");
  expect(await grid.evaluate(grid => [...grid.querySelectorAll("span")].every(
    box => box.scrollWidth <= box.clientWidth && box.getBoundingClientRect().right <= innerWidth,
  ))).toBe(true);
  if (process.env.DRIVE_SCREENSHOTS) {
    // A synthetic display for screenshots. Discard all private text before capturing.
    const example = await grid.evaluateHandle(grid => {
      const example = grid.cloneNode(true) as HTMLElement;
      example.querySelectorAll("code").forEach((code, i) => {
        if (i) code.textContent = "XXXX";
      });
      grid.parentElement!.appendChild(example);
      return example;
    });
    try {
      await example.asElement()!.screenshot({ path: process.env.DRIVE_SCREENSHOTS + "/group-labels.png" });
    } finally {
      await example.evaluate(e => e.remove());
    }
  }
  // This verifies each displayed group against the download and completes
  // the challenge using the group numbers printed next to the fields.
  await finishSetup(page);
});
