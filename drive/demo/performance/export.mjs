// Print a self-contained report with selectable text using the same Svelte
// views as the interactive version. Each page represents a recorded setting.
import { chromium } from "playwright";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const args = process.argv.slice(2);
const driveOnly = args.includes("--drive");
const input = resolve(
  args.find((arg) => arg !== "--drive") ?? fileURLToPath(new URL("../../../dist/sync-performance.html", import.meta.url)),
);
const output = input.replace(/\.html$/, ".pdf");
if (input === output) throw new Error("Expected a report ending in .html");

const browser = await chromium.launch({
  executablePath: process.env.DRIVE_BROWSER_PATH || process.env.CHROMIUM_PATH,
});
try {
  const page = await browser.newPage({ offline: true, colorScheme: "light" });
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  const click = (name) => page.getByRole("button", { name, exact: true }).click();
  const go = async (key) => {
    await page.locator('nav a[href="#' + key + '"]').click();
    await page.locator('nav a[aria-current][href="#' + key + '"]').waitFor();
  };
  await page.goto(pathToFileURL(input).href);
  await page.evaluate(() => {
    window.sheets = document.createDocumentFragment();
  });
  const capture = async (title) => {
    await page.evaluate(async (label) => {
      await document.fonts.ready;
      const app = document.querySelector(".app");
      const copy = app.cloneNode(true);
      const selects = app.querySelectorAll("select");
      copy
        .querySelectorAll("select")
        .forEach((el, i) => (el.selectedIndex = selects[i].selectedIndex));
      copy.querySelectorAll("nav, .utilities, .secondary").forEach((el) => el.remove());
      copy.querySelector("details").open = true;
      const allocator = copy.querySelector(".check");
      if (allocator) allocator.textContent = "Default memory allocator settings";
      const method = copy.querySelector("summary");
      if (method.textContent.includes("individual runs"))
        method.textContent = "How to read these times";
      const title = document.createElement("strong");
      title.textContent = label;
      copy.querySelector(".top").append(title);
      window.sheets.append(copy);
    }, title);
  };
  // Compare both links on the first page using the interactive File sizes charts.
  await click("File sizes");
  const link = page.getByLabel("Network profile");
  await link.selectOption("split-fiber");
  await capture("Drive · Throughput");
  await link.selectOption("split-remote");
  await page.evaluate(() => {
    const sheet = window.sheets.lastElementChild;
    const first = sheet.querySelector(".series");
    const second = document.querySelector(".series").cloneNode(true);
    const label = (root) => root.querySelector(".network > span").textContent;
    first.querySelector("h2").textContent = label(sheet);
    second.querySelector("h2").textContent = label(document);
    first.after(second);
    sheet.querySelector("h1").textContent = "Upload and download speeds";
    sheet.querySelectorAll(".controls, .two, .choices").forEach((el) => el.remove());
    sheet.querySelectorAll(".selected").forEach((row) => {
      row.classList.remove("selected");
      row.removeAttribute("aria-current");
      row.querySelector("button").removeAttribute("aria-pressed");
    });
    const notes = sheet.querySelector(".method");
    notes.firstElementChild.textContent =
      "Times are medians for the new build. Rates divide file size in decimal megabytes by total elapsed seconds. Each link has its own scale.";
    notes.querySelector(".feedback").remove();
    notes.querySelector(".topologies").remove();
  });
  await click("Profiles");

  // A page per file size, plus the multi-file upload and ZIP download.
  for (const [name, profile] of [
    ["1 GB", "split-fiber"],
    ["100 MB", "local"],
    ["10 MB", "home"],
    ["1 MB", "mobile"],
    ["24 files", "split-remote"],
  ]) {
    await click(name);
    await page.getByLabel("Network profile").selectOption(profile);
    await capture("Drive · " + name);
  }
  if (!driveOnly) {
    await go("transfers");
    // Show all 36 file size and link combinations. The highlighted rows
    // provide one before/after example per size and storage experiment.
    await click("Profiles");
    for (const [store, profiles] of [
      ["File storage", ["local", "remote", "home", "nfs"]],
      ["Object storage", ["local", "fiber", "remote", "local"]],
    ]) {
      await click(store);
      for (const [i, mb] of ["1 GB", "100 MB", "10 MB", "1 MB"].entries()) {
        await page.getByLabel("Network profile").selectOption(profiles[i]);
        await click(mb);
        await capture(store + " · " + mb);
      }
    }
    await go("office");
    await capture("Office · Quick edit");
    await go("realtime");
    await capture("Realtime · Slow readers");
    await click("Throughput");
    await capture("Realtime · Single reader");
    await go("api");
    await capture("API · Operations per second");
    await click("p99");
    await capture("API · Tail latency");
    await click("Storage");
    await click("Ops/s");
    await capture("API · Storage");
    await go("capacity");
    await capture("Capacity · Planning scenario");
  }
  if (errors.length) throw new Error(errors.join("\n"));
  await page.evaluate(() => {
    const sheets = window.sheets;
    const count = sheets.childElementCount;
    Array.from(sheets.children).forEach((copy, i) => {
      copy.querySelector("footer span").textContent = i + 1 + " / " + count;
    });
    document.body.replaceChildren(sheets);
  });
  await page.pdf({
    path: output,
    preferCSSPageSize: true,
    printBackground: true,
    tagged: true,
    outline: true,
  });
  console.log(output);
} finally {
  await browser.close();
}
