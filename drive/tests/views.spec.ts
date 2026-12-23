import { add, button, dialog, field, open, pair, screenshot } from "./actions";
import { inspectWorker, diagnose, expect, register, test } from "./fixtures";

test("file views publish encrypted indexes, verify on a paired device and refresh on edits", async ({ drive, page, browser }) => {
  diagnose(page);
  await register(page, drive.setup, "riley");
  await button(page, "Add sample files").click();
  await expect(open(page, "Trip budget.csv")).toBeVisible();
  await expect(page.locator(".transfer")).toHaveCount(0);
  await button(page, "File views").click();
  const index = dialog(page);
  await expect(index).toContainText("Local view");
  await expect(index).toContainText("8 files");
  await expect(index).toContainText("Packing list.txt"); // Nested in Travel plans
  await screenshot(page, "file-views");
  await button(page, "Size").click();
  await button(page, "10 MB+").click();
  await expect(index).toContainText("No files match this filter.");
  await button(page, "File type").click();
  await button(page, "Documents").click();
  await expect(index).toContainText("6 of 8 files");
  await expect(index).not.toContainText("First light.jpg");
  await button(page, "Publish index").click();
  await expect(index).toContainText("Published index");
  await button(page, "Close").click();

  const next = await browser.newPage();
  try {
    diagnose(next);
    await pair(page, next, drive.origin, "riley");
    await expect(open(next, "First light.jpg")).toBeVisible();
    await button(next, "File views").click();
    const remote = dialog(next);
    await expect(remote).toContainText("Published index");
    await button(next, "Images").click();
    await expect(remote).toContainText("2 of 8 files");
    await expect(remote).not.toContainText("Packing list.txt");
    await expect(remote).toContainText("Alpine flight.webp");
    await screenshot(next, "file-views-published");
    await button(next, "Verify index").click();
    await expect(remote).toContainText("Verified index");
    await next.setViewportSize({ width: 390, height: 844 });
    await expect.poll(() => remote.evaluate(el => el.scrollWidth - el.clientWidth)).toBe(0);
    await screenshot(next, "file-views-verified");

    await add(page, "Itinerary.txt", "Morning train to Milan");
    await expect(remote).toContainText("2 of 9 files");
    await expect(remote).toContainText("Local view");
    await button(next, "Update index").click();
    await expect(remote).toContainText("Published index");
    await button(next, "Documents").click();
    await remote.getByRole("button", { name:"Open Itinerary.txt" }).click();
    await expect(dialog(next)).toContainText("Morning train to Milan");
  } finally { await next.close(); }
});

test("a view cursor pages through more than 32 documents in local and published results", async ({ drive, page }) => {
  await register(page, drive.setup, "rowan");
  const files = Array.from({length: 35}, (_, i) => ({
    name: "Notes " + String(i + 1).padStart(2, "0") + ".txt",
    mimeType: "text/plain",
    buffer: Buffer.from("page " + i),
  }));
  await field(page, "Select files to upload").setInputFiles(files);
  await expect(open(page, "Notes 35.txt")).toBeVisible();
  await expect(page.locator(".transfer")).toHaveCount(0);
  await button(page, "File views").click();
  for (const source of ["Local view", "Published index"]) {
    if (source === "Published index") await button(page, "Publish index").click();
    await expect(dialog(page)).toContainText(source);
    await expect(dialog(page)).toContainText("35 files");
    await expect(dialog(page)).not.toContainText("Notes 35.txt");
    await button(page, "Load more files").click();
    await expect(dialog(page)).toContainText("Notes 35.txt");
    await expect(dialog(page).getByRole("button", { name:/^Open Notes/ })).toHaveCount(35);
    await expect(button(page, "Load more files")).toHaveCount(0);
  }
});

test("a background index refresh leaves filters active and cannot overwrite a newer selection", async ({drive,page}) => {
  // Hold only the reply to a real background read. The next filter query
  // must complete even if the old snapshot arrives after it.
  await inspectWorker(page);
  await page.addInitScript(() => {
    const Base = window.Worker;
    window.Worker = class extends Base {
      constructor(...args: ConstructorParameters<typeof Worker>) {
        super(...args);
        let pause = false;
        this.addEventListener("message",(event:MessageEvent) => {
          const value = event.data?.value;
          if (!pause || value?.matching === undefined || !Array.isArray(value?.rows)) return;
          pause = false;
          event.stopImmediatePropagation();
          window.addEventListener("deliver-index", () => {
            this.dispatchEvent(new MessageEvent("message",{data:event.data}));
          },{once:true});
          document.documentElement.dataset.refresh = "held";
        });
        window.addEventListener("delay-index", () => {
          pause = true;
          this.dispatchEvent(new MessageEvent("message",{data:{event:{type:"changed"}}}));
        },{once:true});
      }
    };
  });
  await register(page,drive.setup,"morgan");
  await add(page,"Trip.txt","pack a raincoat");
  await button(page,"File views").click();
  await expect(dialog(page)).toContainText("Trip.txt");
  await page.evaluate(() => window.dispatchEvent(new Event("delay-index")));
  await expect(page.locator("html")).toHaveAttribute("data-refresh","held");
  await expect(button(page,"Size")).toBeEnabled();
  await button(page,"Size").click();
  const filter = button(page,"10 MB+");
  await filter.click();
  await expect(dialog(page)).toContainText("No files match this filter.");
  await page.evaluate(async () => {
    window.dispatchEvent(new Event("deliver-index"));
    await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  });
  await expect(filter).toHaveAttribute("aria-pressed","true");
  await expect(dialog(page)).toContainText("No files match this filter.");
  await expect(dialog(page)).not.toContainText("Trip.txt");
});
