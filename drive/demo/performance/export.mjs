// Print a self-contained report with selectable text using the same Svelte
// views as the interactive version. Each page represents a recorded setting.
import { chromium } from "playwright";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const input = resolve(
  process.argv[2] ?? fileURLToPath(new URL("../../../dist/sync-performance.html", import.meta.url)),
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
