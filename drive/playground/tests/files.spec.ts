import { button, expect, offline, test } from "./browser";

test("make a folder, edit its file on the phone, move it and empty the trash", async ({ page }) => {
  await page.goto(offline + "#playground");
  await button(page, "Browse files").click();
  const dialog = page.getByRole("dialog");
  const click = async (...names: (string | RegExp)[]) => {
    for (const name of names) {
      await dialog.getByRole("button", { name, exact: typeof name === "string" }).click();
      await expect(page.locator(".feedback .spinner")).toHaveCount(0);
      await expect(dialog.getByRole("alert")).toHaveCount(0);
    }
  };
  await click("New folder", "Create", "Open Projects", "New file");
  await dialog.getByLabel("File contents").fill("In a folder.");
  await click("Create", "Pin offline", "Phone", "Open Projects", /note\.txt/, "Read file");
  const body = dialog.getByLabel("Text on Phone");
  await expect(body).toHaveValue("In a folder.");
  await body.fill("Updated content.");
  await click("Save edits", "Versions");
  await dialog.getByText("Read a byte range").click();
  await dialog.getByLabel("End (exclusive)").fill("7");
  await click("Read range");
  await expect(dialog.getByText("Updated", { exact: true })).toBeVisible();
  await dialog.getByText("Rename or move").click();
  await dialog.getByLabel("New name").fill("After.txt");
  await click("Rename");
  await dialog.getByLabel("Destination").selectOption("/");
  await click("Move", "Parent folder", /After\.txt/, "Move to trash", "Trash", /After\.txt/);
  await click("Restore from trash", "Back to files", /After\.txt/, "Move to trash", "Trash");
  await click("Empty trash", "Discard permanently");
  await expect(dialog.getByText("Trash is empty.")).toBeVisible();
  await click("Laptop");
  await expect(dialog.getByRole("button", { name: /After\.txt/ })).toHaveCount(0);
});

test("select part of a file, then check the shared chunk and the grouped reads", async ({ page }) => {
  await page.goto(offline + "#playground");
  await page.getByText("Batch transfer & chunk reuse").click();
  const send = button(page, /Send batch/);
  await send.click();
  await expect(page.locator(".transfer .file-link")).toHaveCount(3);
  await button(page, "Read byte range").click();
  const receipt = page.locator(".transfer .tip");
  await expect(receipt).toContainText("Phone received 256 B");
  await button(page, "Read full file").click();
  await expect(receipt).toContainText(/Phone received 2\.\d+ MiB/);
  await send.click();
  await expect(button(page, "1 log commit")).toBeEnabled();
  await button(page, "Inspect reference count for chunk 1").click();
  await expect(page.locator(".title h3").filter({ hasText: "chunk_ref" })).toBeVisible();
  await button(page, "Try five small files").click();
  await expect(receipt).toContainText("Phone read 5 files");
  await expect(receipt).toContainText(/[1-9] grouped read/);
  await button(page, "Inspect grouped reads").click();
  await expect(page.locator(".traffic .selected")).toContainText("read-batch");
});

test("reconcile offline files and SQLite rows on separate clients", async ({ page }) => {
  await page.goto(offline + "#playground");
  await button(page, "Offline changes").click();
  await button(page, "Disconnect & save").click();
  await expect(button(page, "Cancel write")).toBeEnabled();
  await button(page, "Reconnect & lose one reply").click();
  await expect(button(page, "Find lost reply")).toBeVisible();
  await button(page, "Conflicts & history").click();
  await button(page, "Create conflicting edits").click();
  await button(page, "Keep Laptop").click();
  await expect(page.getByText("1 head", { exact: true })).toBeVisible();
  await button(page, "SQLite sync").click();
  await button(page, "Open on both devices").click();
  await button(page, "Run both offline").click();
  await expect(page.getByText("2 local transactions pending")).toBeVisible();
  await button(page, "Reconnect & merge").click();
  await button(page, /Keep Laptop/).click();
  await expect(button(page, /Keep Laptop/)).toHaveCount(0);
  await button(page, "History").click();
  await button(page, "As written").first().click();
  await expect(page.getByText(/Author’s snapshot/)).toBeVisible();
});
