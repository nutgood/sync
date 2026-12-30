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

test("let only the owner of a shared space empty its trash", async ({ page }) => {
  await page.goto(offline + "#playground/sharing");
  for (const name of ["Invite Sam", "Inspect invitation", "Accept as Sam", "Approve access", "Open as Sam"]) {
    await button(page, name).click();
  }
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: /plan\.txt/ }).click();
  await dialog.getByRole("button", { name: "Move to trash" }).click();
  await dialog.getByRole("button", { name: "Trash", exact: true }).click();
  await dialog.getByRole("button", { name: /plan\.txt/ }).click();
  await expect(dialog.getByRole("button", { name: "Restore from trash" })).toBeEnabled();
  const empty = dialog.getByRole("button", { name: "Empty trash" });
  await expect(empty).toBeDisabled();
  await expect(empty).toHaveAccessibleDescription("Only the owner of this space can empty the trash.");
  await dialog.getByRole("button", { name: "Laptop", exact: true }).click();
  await expect(empty).toBeEnabled();
  await expect(empty).toHaveAccessibleDescription("");
  await empty.click();
  await dialog.getByRole("button", { name: "Discard permanently" }).click();
  await expect(dialog.getByText("Trash is empty.")).toBeVisible();
});

async function delayFileRead(page: Page) {
  await page.addInitScript(() => {
    const read = Blob.prototype.arrayBuffer;
    Blob.prototype.arrayBuffer = async function () {
      if (this instanceof File) {
        await new Promise<void>(resolve => window.addEventListener("read-file", () => resolve(), { once: true }));
        if (this.name.startsWith("broken.")) throw new Error("The disk is gone.");
      }
      return read.call(this);
    };
  });
  return () => page.evaluate(() => window.dispatchEvent(new Event("read-file")));
}

for (const scene of ["SQLite sync", "Object references"]) {
  test(scene + " keeps a slow local read busy and explains a failed read", async ({ page }) => {
    const read = await delayFileRead(page);
    await page.goto(offline + "#playground");
    await button(page, scene).click();
    const sql = scene === "SQLite sync";
    if (sql) await button(page, "Schema & merge rules").click();
    const action = button(page, sql ? "Open on both devices" : "Create albums");
    await expect(action).toBeEnabled();
    await page.getByLabel(sql ? /Optional SQLite image/ : "Local photo").setInputFiles({
      name: sql ? "broken.sqlite" : "broken.png",
      mimeType: sql ? "application/vnd.sqlite3" : "image/png",
      buffer: Buffer.from("sample"),
    });
    if (sql) await action.click();
    await expect(action).toBeDisabled();
    await expect(button(page, "Sync now")).toBeDisabled();
    await read();
    await expect(page.getByRole("alert")).toContainText("Could not read the file. The disk is gone.");
    await expect(action).toBeEnabled();
    await expect(button(page, "Sync now")).toBeEnabled();
  });
}

test("upload to the device that was open when the reader chose the file", async ({ page }) => {
  const read = await delayFileRead(page);
  await page.goto(offline + "#playground");
  await network(page, dialog => dialog.getByRole("checkbox").uncheck());
  const dialog = page.getByRole("dialog");
  const choose = async (name: string) => {
    await button(page, "Browse files").click();
    await dialog.getByLabel("Select local file").setInputFiles({ name, mimeType: "text/plain", buffer: Buffer.from("Pack a coat.") });
    await expect(dialog.getByRole("button", { name: "Phone", exact: true })).toBeDisabled();
  };
  await choose("broken.txt");
  await read();
  await expect(dialog.getByRole("alert")).toHaveText("Could not read the file. The disk is gone.");
  await expect(dialog.getByRole("button", { name: "Phone", exact: true })).toBeEnabled();
  await button(page, "Close").click();

  await choose("trip.txt");
  await button(page, "Close").click();
  await page.getByLabel("Write from").selectOption({ label: "Phone" });
  await read();
  const device = (name: string) => page.locator(".topology .node").filter({ has: button(page, "Inspect " + name) });
  await expect(device("Laptop")).toContainText("1 pending");
  await expect(device("Phone")).toContainText("1 item");
});

test("keep the API tour until the reader confirms a reset", async ({ page }) => {
  await page.goto(offline + "#playground");
  await button(page, "API explorer").click();
  await button(page, "Apps · 7").click();
  await button(page, "Run all 7").click();
  const result = page.getByText("7 of 7 calls verified", { exact: true });
  await expect(result).toBeVisible({ timeout: 50_000 });
  await button(page, "Reset playground").click();
  const dialog = page.getByRole("dialog", { name: "Reset playground?" });
  await expect(dialog).toContainText("The API tour and its results will close.");
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  await expect(result).toBeVisible();
  await button(page, "Reset playground").click();
  await dialog.getByRole("button", { name: "Reset playground" }).click();
  await expect(dialog).toBeHidden();
  await expect(button(page, "Send & sync")).toBeVisible();
  await expect(button(page, "Back to workspace")).toHaveCount(0);
  expect(await page.evaluate(() => window.audit.workers)).toBe(1);
});

test("a dialog opened while a tour starts stays closed on return", async ({ page }) => {
  await page.goto(offline + "#playground");
  await button(page, "API explorer").click();
  await button(page, "Apps · 7").click();
  // Trigger both in the same task, before the new worker can reply.
  await button(page, "Run all 7").evaluate(start => {
    (start as HTMLButtonElement).click();
    document.querySelector<HTMLButtonElement>('button[aria-label="How it works"]')!.click();
  });
  await expect(button(page, "Back to workspace")).toBeVisible();
  await button(page, "Back to workspace").click();
  await expect(button(page, "Run all 7")).toBeVisible();
  await expect(page.getByRole("dialog")).toHaveCount(0);
});

test("cancel a tour that is still starting when the reader opens the guide", async ({ page }) => {
  await page.goto(offline + "#playground");
  await button(page, "API explorer").click();
  await button(page, "Apps · 7").click();
  // Keep just this tour waiting for its first reply. On a fast worker the
  // tour can otherwise finish starting between the two clicks.
  await page.evaluate(() => {
    Worker.prototype.postMessage = new Proxy(Worker.prototype.postMessage, {
      apply(post, worker, args) {
        if (args[0].commands?.[0]?.op !== "seed") return Reflect.apply(post, worker, args);
        Worker.prototype.postMessage = post;
      },
    });
  });
  await button(page, "Run all 7").click();
  await expect(page.getByText("Starting isolated tour…")).toBeVisible();
  expect(await page.evaluate(() => window.audit.workers)).toBe(2);
  await button(page, "Guide").click();
  await expect(button(page, "Open both copies")).toBeEnabled();
  // One worker for the lesson and one for the workspace.
  expect(await page.evaluate(() => window.audit.workers)).toBe(2);
  await button(page, "Playground").click();
  await expect(button(page, "Send & sync")).toBeVisible();
  await expect(button(page, "Back to workspace")).toHaveCount(0);
  await button(page, "Run all 7").click();
  const result = page.getByText("7 of 7 calls verified", { exact: true });
  await expect(result).toBeVisible({ timeout: 50_000 });
  // Leaving a finished tour should preserve its results.
  await button(page, "Guide").click();
  await expect(button(page, "Open both copies")).toBeEnabled();
  await button(page, "Playground").click();
  await expect(result).toBeVisible();
  await button(page, "Back to workspace").click();
  expect(await page.evaluate(() => window.audit.workers)).toBe(2);
});

test("show the laptop write if the phone statement fails", async ({ page }) => {
  await page.goto(offline + "#playground/sql");
  await button(page, "Open on both devices").click();
  const phone = page.getByLabel("Phone SQL");
  const script = await phone.inputValue();
  await phone.fill("UPDATE missing_table SET plays = 0");
  await button(page, "Run both offline").click();
  await expect(page.locator(".feedback.error")).toContainText("missing_table");
  await expect(page.getByText("1 local transaction pending")).toBeVisible();
  const laptop = page.locator("section.boxed").filter({ has: page.getByLabel("Laptop SQL") });
  await expect(laptop.getByRole("cell", { name: "10", exact: true })).toBeVisible();
  await expect(page.locator(".feedback.error")).toContainText("Run on Phone");
  await phone.fill(script);
  await button(page, "Run on Phone").click();
  await button(page, "Reconnect & merge").click();
  await expect(laptop.getByRole("cell", { name: "13", exact: true })).toBeVisible();
});

for (const [delay, destination] of [
  ["sql-run", "Offline changes"],
  ["sql-refresh", "Offline changes"],
  ["sql-run", "Guide"],
] as const) {
  test("keep a saved laptop edit when leaving SQLite for " + destination + " during " + delay, async ({ page }) => {
    await page.goto(offline + "#playground/sql");
    await button(page, "Open on both devices").click();
    await page.getByLabel("Phone SQL").fill("UPDATE missing_table SET plays = 0");
    // Deliver the real command only once the other page is visible.
    await page.evaluate(op => {
      Worker.prototype.postMessage = new Proxy(Worker.prototype.postMessage, {
        apply(post, worker, args) {
          if (!args[0].commands?.some((c: {op: string}) => c.op === op))
            return Reflect.apply(post, worker, args);
          Worker.prototype.postMessage = post;
          window.addEventListener("resume-sql", () => Reflect.apply(post, worker, args), { once: true });
          document.body.dataset.held = op;
        },
      });
    }, delay);
    await button(page, "Run both offline").click();
    await expect(page.locator("body")).toHaveAttribute("data-held", delay);
    await button(page, destination).click();
    if (destination === "Guide")
      await expect(button(page, "Guide")).toHaveAttribute("aria-pressed", "true");
    else
      await expect(page.getByRole("heading", { name: destination, exact: true })).toBeVisible();
    await page.evaluate(() => window.dispatchEvent(new Event("resume-sql")));
    await expect(page.locator(".feedback .spinner")).toHaveCount(0);
    await expect(page.locator(".feedback.error:visible")).toHaveCount(0);
    if (destination === "Guide") await page.goBack();
    else await button(page, "SQLite sync").click();
    await expect(page.getByText("1 local transaction pending")).toBeVisible();
    const laptop = page.locator("section.boxed").filter({ has: page.getByLabel("Laptop SQL") });
    await expect(laptop.getByRole("cell", { name: "10", exact: true })).toBeVisible();
    await expect(page.locator(".feedback.error")).toContainText("Run on Phone");
  });
}

test("an old choice cannot resolve a different SQL conflict", async ({ page }) => {
  await page.goto(offline + "#playground/sql");
  await button(page, "Schema & merge rules").click();
  await page.getByLabel("Initial data for a new database").fill(
    "INSERT INTO tracks VALUES ('a','First',8,'[]','One'), ('b','Second',8,'[]','Two');");
  await button(page, "Open on both devices").click();
  await page.getByLabel("Laptop SQL").fill("UPDATE tracks SET title = 'Laptop ' || id");
  await page.getByLabel("Phone SQL").fill("UPDATE tracks SET title = 'Phone ' || id");
  await button(page, "Run both offline").click();
  await button(page, "Reconnect & merge").click();
  const choices = button(page, /Keep Laptop/);
  await expect(choices).toHaveCount(2);
  // Deliver the first choice again after the other conflict has moved up.
  await page.evaluate(() => {
    let saved: unknown;
    Worker.prototype.postMessage = new Proxy(Worker.prototype.postMessage, {
      apply(post, worker, args) {
        const commands = args[0].commands ?? [];
        const i = commands.findIndex((c: {op: string}) => c.op === "sql-resolve");
        if (i >= 0) {
          saved ??= structuredClone(commands[i]);
          commands[i] = saved;
        }
        return Reflect.apply(post, worker, args);
      },
    });
  });
  await choices.first().click();
  await expect(choices).toHaveCount(1);
  const remaining = await choices.innerText();
  await choices.click();
  await expect(page.locator(".feedback.error")).toContainText("conflict");
  await expect(choices).toHaveText(remaining);
  await page.getByRole("switch", {name: "Sync server online"}).click();
  await expect(choices).toBeDisabled();
});

// Stop the server immediately after the local choice, before the upload.
test("keep a saved SQL choice visible if publishing it fails", async ({ page }) => {
  await page.goto(offline + "#playground/sql");
  await button(page, "Open on both devices").click();
  await button(page, "Run both offline").click();
  await button(page, "Reconnect & merge").click();
  const keep = button(page, /Keep Laptop/);
  await expect(keep).toBeVisible();
  await page.evaluate(() => {
    Worker.prototype.postMessage = new Proxy(Worker.prototype.postMessage, {
      apply(post, worker, args) {
        const commands = args[0].commands ?? [];
        const i = commands.findIndex((c: {op: string}) => c.op === "sql-resolve");
        if (i >= 0) commands.splice(i + 1, 0, {op: "server", on: false});
        return Reflect.apply(post, worker, args);
      },
    });
  });
  await keep.click();
  await expect(page.locator(".feedback.error")).toContainText("The laptop saved your choice");
  await expect(keep).toHaveCount(0);
  await expect(page.getByText("1 local transaction pending")).toBeVisible();
  await page.getByRole("switch", {name: "Sync server online"}).click();
  await button(page, "Reconnect & merge").click();
  await expect(page.getByText("Same query result")).toBeVisible();
  await expect(keep).toHaveCount(0);
});

test("an empty quota is different from a zero-byte limit", async ({ page }) => {
  await page.goto(offline + "#playground/spaces");
  await button(page, "Quotas").click();
  const limit = page.getByLabel("Limit in MiB");
  await limit.clear();
  await expect(button(page, "Commit")).toBeDisabled();
  await expect(button(page, "Try rollback")).toBeDisabled();
  await limit.fill("0");
  await expect(button(page, "Commit")).toBeEnabled();
  await expect(button(page, "Try rollback")).toBeEnabled();
});

test("retry a blocked write from the quota controls", async ({ page }) => {
  await page.goto(offline + "#playground/spaces");
  await button(page, "Quotas").click();
  await page.getByLabel("Limit in MiB").fill("0");
  await button(page, "Commit").click();
  await button(page, "Offline changes").click();
  await button(page, "Disconnect & save").click();
  await button(page, "Reconnect & sync").click();
  const retry = button(page, "Retry blocked changes on Laptop");
  await expect(retry).toBeVisible();
  await button(page, "Spaces & quotas").click();
  await button(page, "Quotas").click();
  await button(page, "Use plan default").click();
  await button(page, "Sync now").click();
  await expect(retry).toBeVisible();
  await retry.click();
  await expect(retry).toHaveCount(0);
  await button(page, "Offline changes").click();
  await expect(page.getByText(/0 queued · /)).toBeVisible();
});

test("explain why Sam’s list disappears during an access check", async ({ page }) => {
  await page.goto(offline + "#playground/references");
  await button(page, "Create albums").click();
  await page.getByText("Sam’s copy of the library").click();
  await button(page, "Start subscription").click();
  await expect(page.getByText(/Sam has no list yet/)).toBeVisible();
  await button(page, "Catch up").click();
  const list = page.getByRole("list", { name: "Sam’s saved items" });
  await expect(list.getByRole("listitem")).toHaveCount(1);
  await page.getByText("Import, cancel and recover").click();
  await button(page, "Import into Family").click();
  await button(page, "Read one page").click();
  await expect(list).toHaveCount(0);
  await expect(page.getByText(/Sam can see the list once the app checks/)).toBeVisible();
  await button(page, "Catch up").click();
  await expect(list.getByRole("listitem")).toHaveCount(4);
});
