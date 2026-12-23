// Exercise the generated HTML offline. No API, account or server binary required.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { chromium, firefox, webkit } from "playwright";

const input = resolve(
  process.argv[2] ?? fileURLToPath(new URL("../../../dist/sync-performance.html", import.meta.url)),
);
const engine = { chromium, firefox, webkit }[process.env.DRIVE_BROWSER ?? "chromium"];
const browser = await engine.launch({ executablePath: process.env.DRIVE_BROWSER_PATH });
try {
  const page = await browser.newPage({
    // WebKit also blocks file: navigation in offline mode. Block the network below.
    offline: engine !== webkit,
    colorScheme: "light",
    viewport: { width: 1440, height: 720 },
  });
  await page.route(/^https?:/, (route) => route.abort("internetdisconnected"));
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("request", (r) => {
    if (!/^(file|data|blob):/.test(r.url())) errors.push("External request " + r.url());
  });
  const click = (name) => page.getByRole("button", { name, exact: true }).click();
  const enter = async (key) => {
    await page.locator('nav a[href="#' + key + '"]').click();
    await page.locator('nav a[aria-current][href="#' + key + '"]').waitFor();
  };
  const samples = async (file, selector = ".export") => {
    const data = await readFile(
      new URL("../../../docs/impl/benchmarks/" + file + ".csv", import.meta.url),
      "utf8",
    );
    const link = page.locator(selector);
    assert.equal(await link.getAttribute("download"), "sync-" + file + ".csv");
    const url = await link.getAttribute("href");
    assert.equal(decodeURIComponent(url.slice(url.indexOf(",") + 1)), data);
    return data;
  };
  const rawRuns = (csv) => {
    const [names, ...lines] = csv.trim().split(/\r?\n/);
    const keys = names.split(",");
    return lines.map((line) => {
      const fields = line.split(",");
      return Object.fromEntries(keys.map((k, i) => [k, fields[i]]));
    });
  };
  const figures = async (...values) => {
    assert.deepEqual(await page.locator(".headline strong").allInnerTexts(), values);
  };
  await page.goto(pathToFileURL(input).href);
  const network = page.getByLabel("Network profile");
  const sizes = ["1 MB", "10 MB", "100 MB", "1 GB"];
  await page.getByRole("heading", { name: "Drive transfers" }).waitFor();
  assert.equal(await network.inputValue(), "split-fiber");
  await figures("10.41 s", "8.51 s");
  const single = rawRuns(await samples("streaming"));
  const checkRows = async (count) => {
    const cells = await page.locator("tr.selected td:not(.link-setting)").allInnerTexts();
    await figures(cells[0], cells[2]);
    assert.equal(await page.locator(".comparison tbody tr").count(), count);
  };
  for (const group of [false, true]) {
    let rows = single;
    if (group) {
      await click("24 files");
      rows = rawRuns(await samples("selections"));
      await network.selectOption("split-remote");
      await figures("3.93 s", "3.24 s");
    }
    const links = await network.locator("option").evaluateAll((options) => options.map((e) => e.value));
    assert.deepEqual(links, ["split-fiber", "split-remote", "local", "fiber", "home", "remote", "mobile"]);
    for (const link of links) {
      await network.selectOption(link);
      for (const size of group ? ["24 files"] : sizes) {
        await click(size);
        await checkRows(links.length);
        const mb = size === "1 GB" ? 1000 : parseInt(size);
        const expected = [];
        for (const build of ["before", "after"]) {
          const trials = rows.filter((r) => r.profile === link && r.build === build &&
            (group || Number(r.size_mb) === mb));
          assert.deepEqual(trials.map((r) => r.trial), ["1", "2", "3"]);
          assert.ok(trials.every((r) => r.deployment === (link.startsWith("split-") ? "split" : "combined")));
          assert.ok(trials.every((r) => r.revision === (build === "before" ? "3a3f641" : "9f555ee")));
          const fields = ["local_ms", "upload_ms", "download_ms"];
          if (!group) fields.unshift("feedback_ms");
          for (const field of fields) {
            expected.push(trials.map((r) => Number(r[field]) / 1000));
          }
        }
        const displayed = await page.locator(".method tbody tr").evaluateAll((all) =>
          all.map((tr) => Array.from(tr.querySelectorAll("td"), (td) => parseFloat(td.textContent))),
        );
        assert.deepEqual(displayed, expected, link + " " + size);
        if (!group) {
          const notes = await page.locator(".pair .note").allTextContents();
          const rates = expected.slice(-2).map((times) => {
            const seconds = times.sort((a, b) => a - b)[1];
            return ((8 * mb) / seconds).toLocaleString("en-US", { maximumFractionDigits: 1 });
          });
          assert.deepEqual(notes.map((note) => note.split(" Mbps")[0]), rates);
          await click("File sizes");
          await checkRows(sizes.length);
          const speeds = await page.locator("tr.selected .speed data").allTextContents();
          const expectedSpeeds = [2, 3].flatMap((field) =>
            [0, 4].map((start) => {
              const seconds = [...expected[start + field]].sort((a, b) => a - b)[1];
              return (mb / seconds).toLocaleString("en-US", { maximumFractionDigits: 2 });
            }),
          );
          assert.deepEqual(speeds, expectedSpeeds, link + " " + size + " speeds");
          await click("Profiles");
        }
      }
    }
  }
  await click("Compare Home");
  assert.equal(await network.inputValue(), "home");
  await click("1 GB");
  await click("File sizes");
  await click("Compare 10 MB");
  assert.equal(await page.getByRole("button", { name: "10 MB", exact: true }).getAttribute("aria-pressed"), "true");
  await checkRows(sizes.length);
  await samples("streaming");
  await enter("transfers");
  await page.getByRole("heading", { name: "File transfers" }).waitFor();
  await figures("12.84 s", "5.78 s");
  await samples("transfers");
  await click("Profiles");
  for (const objects of [false, true]) {
    if (objects) {
      await network.selectOption("mobile");
      await click("Object storage");
      assert.equal(await network.inputValue(), "local");
      await samples("object-transfers");
    }
    const profiles = await network
      .locator("option")
      .evaluateAll((options) => options.map((el) => el.value));
    assert.equal(profiles.length, objects ? 3 : 6);
    for (const profile of profiles) {
      await network.selectOption(profile);
      for (const size of sizes) {
        await click(size);
        await checkRows(profiles.length);
      }
    }
  }
  await network.selectOption("remote");
  await click("100 MB");
  await figures("6.96 s", "5.14 s");
  assert.equal(await page.locator(".change.loss").count(), 1);
  await enter("office");
  await samples("office-saves");
  await figures("45.8 MB", "823 ms");
  await enter("realtime");
  await samples("realtime");
  await figures("706.5 MiB", "119 ms");
  await page.getByRole("checkbox").check();
  await figures("278.5 MiB", "124 ms");
  await page.getByRole("checkbox").uncheck();
  await click("Throughput");
  await samples("pushes");
  await figures("7,500/s", "6.44 GiB/s");
  await click("200 B");
  await figures("291,000/s", "55.5 MiB/s");
  await enter("api");
  await samples("api");
  assert.deepEqual(await page.locator(".bar-set").first().locator(".bar-row b").allInnerTexts(), [
    "320.4",
    "638.8",
    "856.7",
  ]);
  for (const view of ["API count", "Storage"]) {
    await click(view);
    for (const clients of ["1", "8", "32"]) {
      await click(clients);
      for (const metric of ["Ops/s", "Median", "p95", "p99"]) {
        await click(metric);
        assert.equal(await page.locator("main .bar-row").count(), 12);
        assert.equal(
          await page.locator(".section-head .hint").first().innerText(),
          metric === "Ops/s" ? "ops/s" : "ms",
        );
      }
    }
  }
  await enter("capacity");
  await samples("capacity");
  await samples("capacity-chunks", ".secondary");
  await figures("55 TB");
  await click("100 kB");
  await figures("3.38 PB");
  await page.getByRole("slider").press("Home");
  await figures("113 TB");
  await page.getByLabel("Retained log entries").selectOption("0");
  await page.getByLabel("Storage per account").selectOption("10");
  await click("Dark theme");
  for (const width of [320, 390, 740, 1024, 1440]) {
    await page.setViewportSize({ width, height: 740 });
    for (const tab of ["drive", "transfers", "office", "realtime", "api", "capacity"]) {
      await enter(tab);
      if (tab === "drive" && width < 740) await click("File sizes");
      await page.locator("details").evaluate((details) => (details.open = true));
      const overflow = await page.evaluate(() => {
        const sizes = document.querySelectorAll(
          "body,nav,main,.panel,.choices,.choices button,.bar-row,table,.method",
        );
        return Array.from(sizes)
          .filter((el) => el.scrollWidth > el.clientWidth + 2)
          .map((el) => el.className || el.tagName);
      });
      assert.deepEqual(overflow, [], tab + " at " + width + " px, overflow in " + overflow);
      assert.doesNotMatch(
        await page.locator("main").innerText(),
        /NaN|undefined|Infinity|[a-z]\.[A-Z]/,
      );
    }
  }
  await page.reload();
  await page.getByRole("heading", { name: "Metadata capacity" }).waitFor();
  await page.context().close();
  assert.deepEqual(errors, []);
  console.log(
    engine.name(),
    "verified Drive, link, storage and API choices, charts, CSV data and widths",
  );
} finally {
  await browser.close();
}
