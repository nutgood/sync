// Print a self-contained report with selectable text using the same Svelte
// views as the interactive version. Each page represents a recorded setting.
import { chromium } from "playwright";
import { readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { getDocument } from "pdfjs-dist/legacy/build/pdf.mjs";

const args = process.argv.slice(2);
const sections = args.filter((arg) => arg.startsWith("--"));
if (sections.length > 1 || sections.some((arg) => !["--drive", "--sdk", "--hosting", "--spaces", "--albums", "--writes"].includes(arg)))
  throw new Error("Choose one of --drive, --sdk, --spaces, --albums, --writes or --hosting, or omit for all sections");
const show = (section) => !sections.length || sections.includes("--" + section);
const input = resolve(
  args.find((arg) => !arg.startsWith("--")) ?? fileURLToPath(new URL("../../../dist/sync-performance.html", import.meta.url)),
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
        method.textContent = "How to read these results";
      const title = document.createElement("strong");
      title.textContent = label;
      copy.querySelector(".top").append(title);
      window.sheets.append(copy);
    }, title);
  };
  if (show("drive")) {
    await go("drive");
    // Cover all five network settings on the two published pairs.
    for (const [name, profile] of [
      ["1 GB", "fiber"],
      ["100 MB", "remote"],
      ["10 MB", "home"],
      ["1 MB", "mobile"],
      ["24 files", "local"],
    ]) {
      await click(name);
      await page.getByLabel("Network profile").selectOption(profile);
      await capture("Release upgrade · " + name);
    }
    await click("Earlier clients");
    await click("1 GB");
    // Compare both links on one page using the interactive File sizes charts.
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
  }
  if (show("albums")) {
    await go("albums");
    for (const study of ["Reader", "Publisher", "SQLite"]) {
      await click(study);
      const operation = page.getByLabel("Album operation");
      for (const value of await operation.locator("option").evaluateAll(options => options.map(o => o.value))) {
        await operation.selectOption(value);
        await capture("Albums · " + study);
      }
    }
    await click("Sharing");
    await capture("Albums · Sharing");
    await click("Large index");
    await capture("Albums · Large index");
  }
  if (show("spaces")) {
    await go("spaces");
    for (const link of ["local", "fiber", "remote", "home", "mobile"]) {
      await page.getByLabel("Space network").selectOption(link);
      for (const size of ["1 MB", "10 MB", "100 MB", "1 GB", "24 files"]) {
        await click(size);
        await capture("Spaces · " + size + " · " + link);
      }
    }
    for (const [study, metrics] of [
      ["Local pairs", ["To peer", "Cold save", "Publication"]],
      ["ZIP saves", ["Save time", "Read requests"]],
    ]) {
      await click(study);
      for (const metric of metrics) {
        await click(metric);
        await capture(study + " · " + metric);
      }
    }
  }
  if (show("sdk")) {
    await go("clients");
    for (const view of ["Installed", "Static", "Current API", "API builds", "Slow links", "Rust", "SQLite", "Cache", "Batches", "Exports"]) {
      const browser = ["Installed", "Static", "Current API"].includes(view);
      await click(view);
      await click(view === "SQLite" ? "Local" : "Upload");
      await capture("Sync SDK · " + view + (browser ? " uploads" : ""));
      await click(view === "SQLite" ? "End to end" : "Download");
      if (browser) {
        const example = view === "Current API" ? "Local · 24 files" : "Fiber · S3 · 1 GB";
        await page.locator('.results [aria-label^="' + example + ',"]').click();
        await capture("Sync SDK · " + view + " downloads");
      } else {
        // Smaller studies fit both comparison tables on a single page.
        await page.evaluate(() => {
          const result = document.querySelector(".series").cloneNode(true);
          const first = window.sheets.lastElementChild.querySelector(".series");
          first.querySelector(".caption").remove();
          first.after(result);
        });
      }
    }
    await click("Destinations");
    await capture("Sync SDK · Save destinations");
  }
  if (show("storage")) {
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
    await click("API count");
    await capture("API · Operations per second");
    await click("p99");
    await capture("API · Tail latency");
    await click("Storage");
    await click("Ops/s");
    await capture("API · Storage");
  }
  if (show("writes")) {
    await go("api");
    await click("Small writes");
    for (const work of ["drive", "drive-8", "counter", "put-1", "put-8"]) {
      await page.getByLabel("Save action").selectOption(work);
      for (const link of ["Local", "Home", "Distant"]) {
        await click(link);
        await capture("Small writes · " + link);
      }
    }
    await click("Write load");
    for (const name of ["Small file", "Log entry"]) {
      await click(name);
      await click("12 (default)");
      await capture("Write load · " + name);
      await click("64");
      for (const condition of name === "Small file" ?
        ["12 seconds", "60 seconds"] : ["Log first", "Commit first"]) {
        await click(condition);
        await capture("Write load · " + name);
      }
    }
  }
  if (show("hosting")) {
    await go("hosting");
    await click("Native files");
    await click("Profiles");
    for (const [label, profile] of [
      ["1 GB", "remote"], ["100 MB", "fiber"], ["10 MB", "home"], ["1 MB", "mobile"],
    ]) {
      await click(label);
      await page.getByLabel("Network profile").selectOption(profile);
      await capture("Native files · " + label);
    }
    await click("1 GB");
    await click("File sizes");
    for (const link of ["local", "fiber", "remote", "home", "mobile"]) {
      await page.getByLabel("Network profile").selectOption(link);
      await capture("Native files · Throughput");
    }
    await click("Encrypted files");
    for (const profile of ["local", "fiber", "remote"]) {
      await page.getByLabel("Network profile").selectOption(profile);
      for (const size of ["1 MB", "10 MB", "100 MB", "1 GB"]) {
        await click(size);
        await capture("Encrypted files · " + size);
      }
    }
    await click("Cluster API");
    for (const clients of ["1", "8", "32", "96"]) {
      await click(clients);
      for (const metric of ["Ops/s", "p95"]) {
        await click(metric);
        await capture("Cluster API · " + (metric === "Ops/s" ? "Throughput" : "Latency"));
      }
      await click("File steps");
      await capture("Cluster API · File steps");
    }
    await click("One account");
    for (const mode of ["Alternating", "Random", "Steady", "Busy"]) {
      await click(mode);
      for (const readers of ["1", "4", "8"]) {
        await click(readers);
        await capture("FoundationDB · " + mode);
      }
    }
    await click("Reconnects");
    for (const load of ["List 1,000", "1 × 20", "1 × 1,000", "8 × 1,000"]) {
      await click(load);
      await capture("Reconnects · " + load);
    }
    await click("Recovery");
    await capture("Recovery · Median of three trials");
    await click("Worst trial");
    await capture("Recovery · Worst of three trials");
    await go("capacity");
    await capture("Capacity · Planning scenario");
  }
  if (errors.length) throw new Error(errors.join("\n"));
  const expected = await page.evaluate(() => {
    const sheets = window.sheets;
    const count = sheets.childElementCount;
    Array.from(sheets.children).forEach((copy, i) => {
      copy.querySelector("footer span").textContent = i + 1 + " / " + count;
    });
    document.body.replaceChildren(sheets);
    return count;
  });
  // Chromium converts variable fonts to Type 3 glyphs, which can produce
  // invalid bounding boxes in PDF readers. Embed static weights for print.
  const faces = await Promise.all([400, 500, 600, 700].map(async weight => {
    const path = import.meta.resolve(`@fontsource/inter/files/inter-latin-${weight}-normal.woff2`);
    const font = await readFile(new URL(path), "base64");
    return `@font-face{font-family:InterPrint;font-weight:${weight};src:url(data:font/woff2;base64,${font}) format("woff2")}`;
  }));
  await page.emulateMedia({ media: "print" });
  await page.addStyleTag({ content: faces.join("\n") + "\nbody { font-family: InterPrint, sans-serif }" });
  await page.evaluate(async () => { await document.fonts.ready; });
  const pdf = await page.pdf({
    preferCSSPageSize: true,
    printBackground: true,
    tagged: true,
    outline: true,
  });
  // A wrapped label can silently push a single footer onto a new page.
  // Check the printed result before replacing a previously valid report.
  const check = getDocument({ data: Uint8Array.from(pdf) });
  try {
    const { numPages } = await check.promise;
    if (numPages !== expected) throw new Error(`Printed ${numPages} pages for ${expected} views`);
  } finally {
    await check.destroy();
  }
  await writeFile(output, pdf);
  console.log(output);
} finally {
  await browser.close();
}
