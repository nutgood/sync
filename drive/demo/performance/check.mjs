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
  // Each edition starts on its own tab and includes all other views and data.
  const landing = await page.locator("html").getAttribute("data-report");
  if (landing !== "drive") {
    const title = { "api/writes": "Small writes", albums: "One photo, many albums", spaces: "Space transfers", clients: "Sync clients", hosting: "Native library transfers" }[landing];
    assert.ok(title);
    await page.getByRole("heading", { name: title }).waitFor();
    await enter("drive");
  }
  const network = page.getByLabel("Network profile");
  const sizes = ["1 MB", "10 MB", "100 MB", "1 GB"];
  await page.getByRole("heading", { name: "Drive transfers" }).waitFor();
  const median = (set, key) => {
    const sorted = set.map((r) => +r[key]).sort((a, b) => a - b);
    const mid = Math.floor(sorted.length / 2);
    return (sorted[mid] + sorted[sorted.length - 1 - mid]) / 2;
  };
  const signedPercent = n => Math.abs(n) < 0.05 ? "0%" : (n < 0 ? "−" : "+") +
    Math.abs(n).toLocaleString("en-US", {maximumFractionDigits: 1}) + "%";
  const format = (ms) => {
    if (ms < 1000) return (ms / 1000 * 1000).toLocaleString("en-US", {maximumFractionDigits: 0}) + " ms";
    if (ms < 60_000) return (ms / 1000).toLocaleString("en-US", {maximumFractionDigits: 2}) + " s";
    const seconds = Math.round(ms / 1000);
    return Math.floor(seconds / 60) + "m " + seconds % 60 + "s";
  };
  const checkRows = async (count) => {
    const cells = await page.locator("tr.selected td:not(.link-setting)").allInnerTexts();
    await figures(cells[0], cells[2]);
    assert.equal(await page.locator(".comparison tbody tr").count(), count);
  };
  assert.equal(await network.inputValue(), "fiber");
  for (const upgrade of [true, false]) {
    if (!upgrade) {
      await click("Earlier clients");
      assert.equal(await network.inputValue(), "mobile");
      await click("Release upgrade");
      await network.selectOption("fiber");
      await click("Earlier clients");
      await click("1 GB");
      assert.equal(await network.inputValue(), "split-fiber");
      await figures("10.41 s", "8.51 s");
    }
    const single = rawRuns(await samples(upgrade ? "split-transfers" : "streaming"));
    for (const group of [false, true]) {
      let rows = single;
      if (group) {
        await click("24 files");
        rows = rawRuns(await samples(upgrade ? "split-selections" : "selections"));
        if (!upgrade) {
          await network.selectOption("split-remote");
          await figures("3.93 s", "3.24 s");
        }
      }
      const links = await network.locator("option").evaluateAll((options) => options.map((e) => e.value));
      const common = ["local", "fiber", "home", "remote", "mobile"];
      assert.deepEqual(links, upgrade ? common : ["split-fiber", "split-remote", ...common]);
      for (const link of links) {
        await network.selectOption(link);
        for (const size of group ? ["24 files"] : sizes) {
          await click(size);
          await checkRows(links.length);
          const mb = size === "1 GB" ? 1000 : parseInt(size);
          const expected = [];
          const byBuild = [];
          for (const build of ["before", "after"]) {
            const trials = rows.filter((r) => r.profile === link && r.build === build &&
              (group || Number(r.size_mb) === mb));
            assert.deepEqual(trials.map((r) => r.trial), ["1", "2", "3"]);
            if (upgrade) {
              assert.ok(trials.every((r) => r.backend === "postgres-nfs"));
            } else {
              assert.ok(trials.every((r) => r.deployment === (link.startsWith("split-") ? "split" : "combined")));
              assert.ok(trials.every((r) => r.revision === (build === "before" ? "3a3f641" : "9f555ee")));
            }
            byBuild.push(trials);
            const fields = ["local_ms", "upload_ms", "download_ms"];
            if (!group) fields.unshift("feedback_ms");
            for (const field of fields) {
              expected.push(trials.map((r) => Number(r[field]) / 1000));
            }
          }
          const bars = ["upload_ms", "download_ms"].flatMap((field) =>
            byBuild.map((rows) => format(median(rows, field))),
          );
          assert.deepEqual(await page.locator(".pair .bar-row b").allTextContents(), bars, link + " " + size);
          const displayed = await page.locator(".method tbody tr").evaluateAll((all) =>
            all.map((tr) => Array.from(tr.querySelectorAll("td"), (td) => parseFloat(td.textContent.replaceAll(",", "")))),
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
  }
  await click("Compare Home");
  assert.equal(await network.inputValue(), "home");
  await click("1 GB");
  await click("File sizes");
  await click("Compare 10 MB");
  assert.equal(await page.getByRole("button", { name: "10 MB", exact: true }).getAttribute("aria-pressed"), "true");
  await checkRows(sizes.length);
  await samples("streaming");
  await click("Release upgrade");
  await samples("split-transfers");
  assert.equal(await network.inputValue(), "home");
  await network.selectOption("remote");
  await click("Earlier clients");
  assert.equal(await network.inputValue(), "split-remote");
  await click("Release upgrade");
  assert.equal(await network.inputValue(), "remote");
  assert.equal(await page.locator(".rate").count(), 8);
  await enter("albums");
  const albumAction = page.getByLabel("Album operation");
  const requests = n => n.toLocaleString("en-US");
  const msLabel = ms => ms < 1 ? requests(Math.round(ms * 1000)) + " µs"
    : ms < 100 ? ms.toLocaleString("en-US", { maximumFractionDigits: 1 }) + " ms" : format(ms);
  const bytesLabel = n => {
    if (n < 1000) return requests(n) + " B";
    const unit = n >= 1e6 ? 1e6 : 1e3;
    return (n / unit).toLocaleString("en-US", { maximumSignificantDigits: 3 }) + (unit === 1e6 ? " MB" : " kB");
  };
  for (const [group, count] of [["Reader", 6], ["Publisher", 7], ["SQLite", 7]]) {
    await click(group);
    const sqlite = group === "SQLite";
    const baseline = sqlite ? "reference-reader-before" : "reference-baseline";
    const albumTrials = rawRuns(await samples(sqlite ? "reference-reader" : "references"));
    const earlierAlbums = rawRuns(await samples(baseline, 'a[download="sync-' + baseline + '.csv"]'));
    const original = sqlite && rawRuns(await samples("reference-small-before", 'a[download="sync-reference-small-before.csv"]'));
    const latest = sqlite && rawRuns(await samples("reference-small", 'a[download="sync-reference-small.csv"]'));
    const phases = await albumAction.locator("option").evaluateAll(options => options.map(o => o.value));
    assert.equal(phases.length, count);
    for (const phase of phases) {
      await albumAction.selectOption(phase);
      if (sqlite) {
        const rows = await page.locator(".small-study tbody tr").evaluateAll(lines =>
          lines.map(line => [...line.cells].map(td => td.textContent.trim())));
        assert.deepEqual(rows, [1, 10, 100].map(n => {
          const match = r => +r.albums === n && r.phase === phase && r.mode === "shared";
          const before = original.filter(match);
          const after = latest.filter(match);
          assert.equal(before.length, 12);
          assert.equal(after.length, 12);
          const paired = after.map(r => {
            const elapsed = before.find(b => b.trial === r.trial).elapsedMs;
            return {pct: 100 * (+r.elapsedMs / +elapsed - 1)};
          });
          return [String(n), msLabel(median(before, "elapsedMs")), msLabel(median(after, "elapsedMs")),
            signedPercent(median(paired, "pct")), paired.filter(r => r.pct < 0).length + "/12"];
        }), phase);
      }
      const metrics = phase === "cleanup"
        ? [["Transactions", "pages", requests], ["Records", "processed", requests]]
        : [["Requests", "requests", requests], ["Body bytes", "total", bytesLabel]];
      for (const [button, field, formatValue] of [["Time", "elapsedMs", msLabel], ...metrics]) {
        await click(button);
        const pick = (source, n) => source.filter(r =>
          r.phase === phase && +r.albums === n && r.mode === "shared"
        ).map(r => ({...r, total: +r.sent + +r.received}));
        const expected = [1,10,100,1000].map(n => [earlierAlbums, albumTrials].map(data =>
          formatValue(median(pick(data, n), field))).join(" "));
        const actual = await page.locator(".row .values").allTextContents();
        assert.deepEqual(actual.map(s => s.replaceAll(" ", "")), expected.map(s => s.replaceAll(" ", "")), phase + " " + field);
        const small = phase === "import" || phase === "edit";
        await page.locator(".rows .row").nth(small ? 0 : 3).click();
        const latest = pick(albumTrials, small ? 1 : 1000);
        const byTrial = new Map(pick(earlierAlbums, small ? 1 : 1000).map(r => [r.trial, +r.elapsedMs]));
        const changes = latest.map(r => ({ pct: 100 * (+r.elapsedMs / byTrial.get(r.trial) - 1) }));
        assert.equal(await page.locator(".interval strong").innerText(), signedPercent(median(changes, "pct")));
        const value = formatValue(median(latest, field));
        assert.ok((await page.locator(".number").innerText()).startsWith(value + " "));
      }
      assert.equal(await page.locator(".table-panel:not(.small-study) tbody tr").count(),
        ["import", "edit", "trash"].includes(phase) ? 3 : 0);
    }
  }
  await click("Sharing");
  const views = rawRuns(await samples("reference-example"));
  assert.equal(views.length, 24);
  const steps = page.locator(".step-list button");
  assert.equal(await steps.count(), 8);
  for (let i = 0; i < 8; i++) {
    const visible = views.filter(r => +r.step === i + 1);
    const actual = await page.locator(".views tbody tr").evaluateAll(lines =>
      lines.map(line => [...line.cells].map(td => td.textContent.trim())));
    assert.deepEqual(visible.map(r => r.reader), ["Alice", "Bob", "Charlie"]);
    assert.deepEqual(actual, visible.map(r => [
      r.reader, r.title || "No access",
      ...["family", "vacation"].map(a => +r[a] ? r[a + "Caption"] || "Empty album" : "No access"),
    ]));
    assert.equal(await steps.nth(i).getAttribute("aria-pressed"), "true");
    assert.equal(await page.locator(".views .total").innerText(),
      visible.filter(r => r.title).length + " of 3 readers can open the photo");
    await click(i === 7 ? "Replay" : "Next change");
  }
  assert.ok(await page.getByRole("button", {name:"Previous change"}).isDisabled());
  await steps.nth(4).click();
  await click("Previous change");
  assert.equal(await steps.nth(3).getAttribute("aria-pressed"), "true");
  await click("Large index");
  const large = rawRuns(await samples("reference-index"));
  assert.equal(await page.locator(".rates div").count(), large.filter(r => r.phase === "progress" && r.table === "links").length);
  const scans = page.locator(".table-panel tbody tr");
  assert.equal(await scans.count(), 5);
  const count = large.find(row => row.phase === "countAlbum");
  assert.equal(+count.n, 50_000);
  assert.equal(+count.pages, 25);
  assert.deepEqual((await scans.last().locator("td").allTextContents()).slice(1, 3), ["50,000", "25"]);
  assert.match(await page.locator(".number").first().innerText(), /2,100,000/);
  await enter("spaces");
  const spaceTrials = rawRuns(await samples("space-transfers"));
  await samples("space-baseline", 'a[download="sync-space-baseline.csv"]');
  for (const link of ["local", "fiber", "home", "remote", "mobile"]) {
    await page.getByLabel("Space network").selectOption(link);
    for (const name of [...sizes, "24 files"]) {
      await click(name);
      const group = spaceTrials.filter(r => r.network === link && (name === "24 files" ?
        +r.count === 24 : +r.count === 1 && +r.bytes === (name === "1 GB" ? 1000 : parseInt(name)) * 1e6));
      const sets = ["managed", "native"].flatMap(layout => ["e2ee", "plaintext"].map(
        privacy => group.filter(r => r.layout === layout && r.confidentiality === privacy)));
      for (const rate of [false, true]) {
        await click(rate ? "Throughput" : "Time");
        const expected = ["uploadMs", "downloadMs"].flatMap(key => sets.map(rows => {
          if (!rate) return format(median(rows, key));
          const value = median(rows.map(row => ({ speed: +row.bytes / (+row[key] * 1000) })), "speed");
          return value.toLocaleString("en-US", {maximumSignificantDigits: 3}) + " MB/s";
        }));
        assert.deepEqual(await page.locator(".result strong").allInnerTexts(), expected);
      }
      const cells = sets.flatMap(rows => [
        name === "24 files" ? "—" : format(median(rows, "feedbackMs")),
        format(median(rows, "localMs")),
        rows[0].layout === "native" ? format(median(rows, "publishedMs")) : "—",
      ]);
      assert.deepEqual(await page.locator(".details-panel dl > div:nth-child(-n+3) dd").allInnerTexts(), cells);
    }
  }

  for (const [tab, source, measures] of [
    ["Local pairs", "space-paired", [["To peer", "uploadMs"], ["Cold save", "downloadMs"], ["Publication", "publishedMs"]]],
    ["ZIP saves", "space-zip", [["Save time", "downloadMs"], ["Read requests", "reads"]]],
  ]) {
    await click(tab);
    const rows = rawRuns(await samples(source));
    const earlier = rawRuns(await samples(source + "-before", 'a[download="sync-' + source + '-before.csv"]'));
    const key = r => [r.network, r.layout, r.confidentiality, r.trial, r.bytes].join("/");
    const old = new Map(earlier.map(r => [key(r), r]));
    const zip = source === "space-zip";
    const cases = zip ? ["local", "fiber", "home", "remote", "mobile"] : [1e6, 10e6, 100e6, 1000e6, 24 * 64000];
    for (const [name, metric] of measures) {
      await click(name);
      const read = r => metric === "reads" ? +r.singleReads + +r.groupedReads : +r[metric];
      const label = metric === "reads" ? requests : format;
      const storage = page.getByLabel("Storage mode");
      for (const mode of ["all", "managed-e2ee", "managed-plaintext", "native-e2ee", "native-plaintext"]) {
        if (metric === "publishedMs" && mode.startsWith("managed")) continue;
        await storage.selectOption(mode);
        const expected = cases.map(id => {
          const matches = rows.filter(r => (zip ? r.network === id : +r.bytes === id) &&
            (metric !== "publishedMs" || r.layout === "native") &&
            (mode === "all" || r.layout + "-" + r.confidentiality === mode));
          const values = matches.map(r => ({ old: read(old.get(key(r))), next: read(r) }));
          const gains = values.map(r => ({ percent: 100 * (r.next / r.old - 1) }));
          const n = median(gains, "percent");
          const pct = signedPercent(n);
          const wins = values.filter(r => r.next < r.old).length;
          return [label(median(values, "old")), label(median(values, "next")), pct, wins + " / " + values.length];
        });
        const actual = await page.locator(".observation").evaluateAll(list => list.map(el =>
          [...el.querySelectorAll(".prior, .after, .delta, .wins")].map(cell => cell.innerText)));
        assert.deepEqual(actual, expected, name + " · " + mode);
      }
    }
  }

  await enter("clients");
  const clients = rawRuns(await samples("clients"));
  const links = {
    local: "Local", fiber: "Fiber", home: "Home", remote: "Distant", mobile: "Mobile",
    limited: "Slow up", narrow: "Slow down", "fiber-narrow-fiber": "Switch",
  };
  const difference = (baseline, elapsed) => {
    const delta = (elapsed / baseline - 1) * 100;
    const sign = delta < 0 ? "−" : "+";
    const value = Math.abs(delta).toLocaleString("en-US", {maximumFractionDigits: 1});
    return Math.abs(delta) < 0.05 ? "0%" : sign + value + "%";
  };
  const tally = () => ({uploads: 0, downloads: 0, skipped: 0});
  const totals = {...tally(), within: tally(), faster: tally()};
  const exported = {...tally(), within: tally(), faster: tally()};
  for (const [key, label] of Object.entries({
    browser: "Installed", static: "Static", host: "Current API", links: "Slow links", native: "Rust",
    attachments: "SQLite", reads: "Cache", batches: "Batches", exports: "Exports", servers: "API builds",
  })) {
    await click(label);
    const compareDrive = ["browser", "static", "links", "host", "exports"].includes(key);
    assert.match(await page.locator("summary").textContent(), /^Method\s+and individual trials$/u);
    const records = key === "exports" || key === "servers" ? rawRuns(await samples(key)) : clients;
    const groups = new Map();
    for (const r of records.filter((row) => row.suite === key)) {
      const profile = key === "servers" ? {drive: "Drive", sdk: "SDK"}[r.client] :
        key === "exports" ? {firefox: "Firefox", chromium: "Chromium", webkit: "WebKit"}[r.browser] :
        r.storage === "postgres-s3" ? "Fiber · S3" : links[r.profile];
      const workload = +r.files > 1 ? "24 files" : +r.file_bytes === 1e9 ? "1 GB" : +r.file_bytes / 1e6 + " MB";
      const title = profile + " · " + workload;
      if (!groups.has(title)) groups.set(title, [[], []]);
      const i = key === "servers" ? ["3a3f641", "535a83d"].indexOf(r.api) :
        ["drive", "before", "rows"].includes(r.client) ? 0 : 1;
      groups.get(title)[i].push(r);
    }
    assert.equal(groups.size, {
      browser: 30, static: 30, host: 30, links: 9, native: 5, attachments: 9, reads: 3, batches: 2, exports: 12, servers: 10,
    }[key]);
    const grid = page.locator(".results");
    assert.equal(await grid.locator("button").count(), groups.size);
    let within = 0, compared = 0;
    const measures = key === "attachments"
      ? [["Local", "local_ms"], ["End to end", "saved_ms"]]
      : [["Upload", "visible_ms"], ["Download", "download_ms"]];
    for (const [direction, field] of measures) {
      await click(direction);
      for (const [title, [a, b]] of groups) {
        assert.ok(a.length && b.length);
        if (key === "exports") assert.equal(a.length, 12);
        if (key === "servers") {
          assert.equal(a.length, 8);
          for (const set of [a, b]) {
            assert.deepEqual(set.map(r => +r.position).sort(), [1, 1, 2, 2, 3, 3, 4, 4]);
          }
        }
        assert.deepEqual(a.map(r => r.trial), b.map(r => r.trial));
        const baseline = median(a, field), elapsed = median(b, field);
        const limit = elapsed * 10 <= 11 * baseline;
        // Drive saved small files and selections through the download manager.
        // The standalone app only did that in the export study.
        const [{files, file_bytes}] = a;
        const comparable = direction === "Upload" || key === "exports" ||
          (+files === 1 && +file_bytes > 67108864);
        if (comparable) compared++;
        if (comparable && limit) within++;
        if (compareDrive) {
          const total = key === "exports" ? exported : totals;
          const kind = direction === "Upload" ? "uploads" : comparable ? "downloads" : "skipped";
          total[kind]++;
          if (limit) total.within[kind]++;
          if (elapsed < baseline) total.faster[kind]++;
        }
        const cell = grid.locator('button[aria-label^="' + title + ', ' + direction + ' "]');
        const caption = difference(baseline, elapsed);
        assert.equal(await cell.innerText(), caption, title);
        assert.equal(await cell.getAttribute("aria-label"), title + ", " + direction + " " + caption + (compareDrive && !comparable ? ", saved differently" : ""));
        if (compareDrive) {
          assert.equal(await cell.evaluate(el => el.classList.contains("loss")), comparable && !limit);
          assert.equal(await cell.evaluate(el => el.classList.contains("gain")),
            comparable && 100 * (elapsed / baseline - 1) < -0.05);
        }
        await cell.click();
        if (compareDrive && direction === "Download") {
          const note = await page.locator(".pair .note").last().innerText();
          assert.equal(note.includes("Apps saved differently"), !comparable, title);
        }
        assert.equal(await grid.locator('[aria-pressed="true"]').count(), 1);
        assert.equal(await cell.getAttribute("aria-pressed"), "true");
        assert.equal(await page.locator(".network strong").textContent(), title);
        assert.equal(await page.locator(".method tbody tr").count(), 2 * b.length);
        for (const [i, [, value]] of measures.entries()) {
          const shown = await page.locator(".pair").nth(i).locator(".bar-row b").allInnerTexts();
          assert.deepEqual(shown, [format(median(a, value)), format(median(b, value))], title);
        }
      }
    }
    if (compareDrive) {
      const caption = page.locator(".caption");
      assert.equal(await caption.locator("b").innerText(), within + " of " + compared);
      const skipped = 2 * groups.size - compared;
      assert.equal((await caption.innerText()).includes("The other " + skipped + " are downloads"), skipped > 0);
    }
  }
  // The guide quotes these totals. Only comparable medians can show parity.
  const {uploads, downloads, skipped} = totals;
  assert.deepEqual([uploads, downloads, skipped], [99, 41, 58]);
  assert.deepEqual(totals.within, {uploads, downloads, skipped});
  const prose = (await readFile(new URL("../../../docs/impl/benchmarks/README.md", import.meta.url), "utf8"))
    .replace(/\s+/g, " ");
  for (const claim of [
    `all ${uploads + downloads} comparable SDK medians met the 10% slowdown limit`,
    `sooner in ${totals.faster.uploads} of ${uploads} uploads and ${totals.faster.downloads} of ${downloads} comparable downloads`,
    `The other ${skipped} download medians do not show parity.`,
    `sooner in ${totals.faster.skipped} of them`,
    `All ${exported.within.uploads + exported.within.downloads} medians met the 10% limit.`,
  ]) assert.ok(prose.includes(claim), claim);
  await click("Destinations");
  assert.match(await page.locator("summary").textContent(), /^Method\s+and individual trials$/u);
  const saves = rawRuns(await samples("destinations"));
  for (const [files, bytes] of [[24, 64000], [1, 1e6], [1, 10e6], [1, 100e6]]) {
    await click(files === 24 ? "24 files" : bytes / 1e6 + " MB");
    const deltas = [];
    for (const [i, name] of ["firefox", "chromium"].entries()) {
      const results = ["opfs", "indexeddb"].map(dest => {
        const rows = saves.filter(r => r.browser === name && +r.files === files &&
          +r.file_bytes === bytes && r.output === dest);
        assert.deepEqual(rows.map(r => +r.trial), [1, 2, 3, 4, 5, 6]);
        assert.ok(rows.every(r => +r.setup_and_save_ms >= +r.download_ms && +r.download_ms > 0));
        return rows;
      });
      const times = results.map(rows => median(rows, "setup_and_save_ms"));
      const shown = await page.locator(".pair").nth(i).locator(".bar-row b").allInnerTexts();
      assert.deepEqual(shown, times.map(format));
      const trials = await page.locator(".method table").nth(i).locator("td").allTextContents();
      assert.deepEqual(trials, results[0].flatMap((_, j) => results.map(rows => format(+rows[j].setup_and_save_ms))));
      deltas.push(difference(...times));
    }
    assert.deepEqual(await page.locator(".comparison tr.selected td").allInnerTexts(), deltas);
  }
  await click("Installed");
  await samples("clients");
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
  await click("API count");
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
  await click("Small writes");
  const writes = rawRuns(await samples("small-writes"));
  assert.equal(writes.length, 150);
  for (const [link, text] of [["local", "Local"], ["home", "Home"], ["remote", "Distant"]]) {
    await click(text);
    for (const work of ["drive", "drive-8", "counter", "put-1", "put-8"]) {
      await page.getByLabel("Save action").selectOption(work);
      const values = writes.filter(row => row.profile === link && row.work === work && row.build === "after");
      assert.equal(values.length, 5);
      await figures(format(median(values, "elapsed_ms")), String(median(values, "transactions")));
      assert.deepEqual(await page.locator("table[aria-label='Other measurements'] td:last-child").allInnerTexts(),
        ["api","preflights","writers","statements"].map(key => String(median(values, key))));
    }
  }
  await page.locator("details summary").click();
  await page.getByLabel("Individual runs").selectOption("transactions");
  assert.equal(await page.locator("table[aria-label='Values for each run'] tbody tr").count(), 5);
  await click("Write load");
  const loads = rawRuns(await samples("write-load"));
  assert.equal(loads.length, 36);
  for (const [pool, label] of [["12","12 (default)"], ["64","64"]]) {
    await click(label);
    for (const [work, name] of [["inline","Small file"],["append","Log entry"]]) {
      await click(name);
      const runs = pool === "12" ? [["paired"]] : work === "inline"
        ? [["paired", "12 seconds"], ["minute", "60 seconds"]]
        : [["paired", "Log first"], ["reversed", "Commit first"]];
      for (const [scenario, condition] of runs) {
        if (condition) await click(condition);
        const values = loads.filter(row => row.work === "commit-" + work &&
          row.pool_per_replica === pool && row.scenario === scenario);
        assert.equal(values.length, 3);
        await figures(median(values, "ops_per_sec").toLocaleString("en-US", {maximumFractionDigits:0}) + "/s",
          format(median(values, "p95_ms")));
      }
    }
  }
  await click("API count");
  await enter("hosting");
  const native = rawRuns(await samples("libraries"));
  assert.equal(await network.inputValue(), "remote");
  assert.equal(native.length, 120);
  for (const profile of ["local", "fiber", "remote", "home", "mobile"]) {
    await network.selectOption(profile);
    for (const size of sizes) {
      await click(size);
      const mb = size === "1 GB" ? 1000 : parseInt(size);
      const matching = native.filter((row) => row.profile === profile && Number(row.size_mb) === mb);
      const elapsed = [];
      for (const build of ["before", "after"]) {
        const trials = matching.filter((row) => row.build === build);
        assert.deepEqual(trials.map((r) => r.trial), ["1", "2", "3"]);
        for (const field of ["feedback_ms", "upload_ms", "download_ms"])
          elapsed.push(trials.map((row) => Number(row[field]) / 1000));
      }
      const actual = await page.locator(".method tbody tr").evaluateAll((all) =>
        all.map((tr) => Array.from(tr.querySelectorAll("td"), (td) => parseFloat(td.textContent))),
      );
      assert.deepEqual(actual, elapsed, profile + " " + size);
      await checkRows(5);
      const now = matching.filter((row) => row.build === "after");
      await figures(format(median(now, "upload_ms")), format(median(now, "download_ms")));
      await click("File sizes");
      await checkRows(4);
      await click("Profiles");
    }
  }
  await click("Encrypted files");
  const encrypted = rawRuns(await samples("encrypted"));
  assert.equal(encrypted.length, 144);
  for (const profile of ["local", "fiber", "remote"]) {
    await network.selectOption(profile);
    for (const size of sizes) {
      await click(size);
      const mb = size === "1 GB" ? 1000 : parseInt(size);
      const fields = ["feedback_ms", "local_ms", "upload_ms", "download_ms"];
      const trials = [];
      const rows = ["sqlite-files", "postgres-nfs", "postgres-s3", "foundationdb-s3"].map((backend) => {
        const matches = encrypted.filter((r) => r.backend === backend && r.profile === profile && +r.size_mb === mb);
        assert.deepEqual(matches.map((r) => r.trial), ["1", "2", "3"]);
        trials.push(...matches.map((r) => fields.map((key) => +r[key])));
        return fields.map((key) => median(matches, key));
      });
      const actual = await page.locator(".method tbody tr").evaluateAll((all) =>
        all.map((tr) => Array.from(tr.querySelectorAll("td"), (td) => Number(td.textContent))),
      );
      assert.deepEqual(actual, trials);
      assert.deepEqual(await page.locator(".encrypted-times td").allInnerTexts(), rows.flat().map(format));
      const bars = [2, 3].flatMap((field) => rows.map((row) => row[field]));
      const totals = page.locator(".encrypted .bar-row b");
      assert.deepEqual(await totals.allInnerTexts(), bars.map(format));
      await click("Effective speed");
      assert.deepEqual(await totals.allInnerTexts(), bars.map((ms) =>
        (mb * 1000 / ms).toLocaleString("en-US", { maximumFractionDigits: 2 }) + " MB/s"));
      await click("Elapsed time");
    }
  }
  await click("Cluster API");
  const clustered = rawRuns(await samples("clusters"));
  assert.equal(clustered.length, 96);
  for (const clients of ["1", "8", "32", "96"]) {
    await click(clients);
    for (const [name, field] of Object.entries({
      "Ops/s": "ops_per_sec", Median: "median_ms", p95: "p95_ms", p99: "p99_ms",
    })) {
      await click(name);
      const expected = [];
      for (const work of ["append", "read", "upload", "download"]) {
        for (const backend of ["cluster", "foundationdb-cluster"]) {
          const trials = clustered.filter((r) => r.clients === clients && r.work === work && r.backend === backend);
          assert.equal(trials.length, 3);
          const n = median(trials, field);
          expected.push(n.toLocaleString("en-US", { maximumFractionDigits: n < 10 ? 2 : 1 }));
        }
      }
      assert.deepEqual(await page.locator(".bar-row b").allInnerTexts(), expected);
    }
    await click("File steps");
    const times = [];
    for (const [prefix, fields] of Object.entries({
      upload: ["prepare", "reserve", "put", "edges", "commit"],
      download: ["session_lookup", "session_budget", "chunk_authorize", "object_read"],
      group: ["wait", "prepare", "put", "publish"],
    })) {
      const work = prefix === "download" ? "download" : "upload";
      for (const field of fields) {
        for (const backend of ["cluster", "foundationdb-cluster"]) {
          const key = prefix + "_" + field + "_ms";
          const trials = clustered.filter((r) => r.clients === clients && r.work === work && r.backend === backend);
          assert.ok(trials.every((r) => r[key] && Number.isFinite(+r[key]) && +r[key] >= 0));
          const n = median(trials, key);
          times.push(n > 0 && n < .01 ? "<0.01" : n.toLocaleString("en-US", { maximumFractionDigits: 2 }));
        }
      }
    }
    assert.deepEqual(await page.locator(".stages .measure span").allInnerTexts(), times);
  }
  await click("One account");
  const bursts = rawRuns(await samples("bursts"));
  assert.equal(bursts.length, 120);
  for (const [mode, title] of Object.entries({
    alternate: "Alternating", random: "Random", steady: "Steady", busy: "Busy",
  })) {
    await click(title);
    for (const parallel of ["1", "4", "8"]) {
      await click(parallel);
      const runs = ["before", "after"].map((build) =>
        bursts.filter((row) => row.mode === mode && row.parallel === parallel && row.build === build));
      for (const set of runs) assert.deepEqual(set.map((r) => r.trial), ["1", "2", "3", "4", "5"]);
      const times = runs.map((set) => mode === "steady" ?
        median(set, "p95_ms").toLocaleString("en-US", { maximumFractionDigits: 2 }) + " ms" :
        format(median(set, "seconds") * 1000));
      const writes = runs.map((set) => String(median(set, "traffic_commits")));
      await figures(times[1], writes[1]);
      assert.deepEqual(await page.locator(".bar-row b").allInnerTexts(), [...times, ...writes]);
    }
  }
  await click("Reconnects");
  const reconnects = rawRuns(await samples("reconnects"));
  assert.equal(reconnects.length, 396);
  for (const [load, count, width] of [["List 1,000", 1000, 1], ["1 × 20", 20, 1], ["1 × 1,000", 1000, 1], ["8 × 1,000", 1000, 8]]) {
    await click(load);
    const work = load === "List 1,000" ? "list" : "subscribe";
    const times = [];
    const trials = [];
    for (const profile of ["postgres", "delayed", "foundationdb"]) {
      for (const build of ["before", "after"]) {
        const records = reconnects.filter((r) => r.build === build && r.profile === profile
          && r.work === work && +r.spaces === count && +r.clients === width);
        assert.equal(records.length, width * 6);
        const slowest = [];
        for (let i = 0; i <= 5; i++) {
          const group = records.filter((r) => +r.trial === i);
          assert.deepEqual(group.map((r) => +r.client), Array.from({ length: width }, (_, j) => j));
          assert.equal(new Set(group.map((r) => r.trial_db_conflicts)).size, 1);
          assert.ok(group.every((r) => (r.trial_db_conflicts === "") === (work === "list")));
          if (i) slowest.push(Math.max(...group.map((r) => +r.elapsed_ms)));
        }
        times.push(format([...slowest].sort((a, b) => a - b)[2]));
        if (build === "after") trials.push(slowest.map(format));
      }
    }
    await figures(times[1], times[3], times[5]);
    assert.deepEqual(await page.locator(".bar-row b").allInnerTexts(), times);
    assert.deepEqual(await page.locator(".series td b").allInnerTexts(),
      trials[0].flatMap((_, i) => trials.map((site) => site[i])));
  }
  await click("Recovery");
  const drills = rawRuns(await samples("recovery"));
  assert.equal(drills.length, 9);
  assert.ok(drills.every((r) => r.verified === r.acknowledged && Number(r.verified) > 0));
  const guide = await readFile(new URL("../../../docs/impl/benchmarks/README.md", import.meta.url), "utf8");
  const acknowledged = drills.reduce((total, r) => total + Number(r.verified), 0);
  assert.ok(guide.includes("verified every acknowledged write, " + acknowledged.toLocaleString("en-US") + " in total."));
  for (const label of ["Median", "Worst trial"]) {
    await click(label);
    const expected = [
      ["postgres", "restart_ack_gap_ms"], ["stalled", "restart_ack_gap_ms"],
      ["foundationdb", "single_loss_ack_gap_ms"], ["foundationdb", "restart_ack_gap_ms"],
    ].map(([scenario, field]) => {
      const trials = drills.filter((r) => r.scenario === scenario);
      assert.equal(trials.length, 3);
      return format(label === "Median" ? median(trials, field) : Math.max(...trials.map((r) => +r[field])));
    });
    assert.deepEqual(await page.locator(".bar-row b").allInnerTexts(), expected);
  }
  await page.waitForURL(/#hosting\/recovery$/);
  await page.reload();
  await page.getByRole("heading", { name: "Write availability during recovery" }).waitFor();
  await samples("recovery");
  // WebKit rejects a burst of history writes even when they all replace
  // the same entry. The final selection must still get its own link.
  await page.getByRole("group", { name: "Hosting benchmarks" }).evaluate((group) => {
    const buttons = Array.from(group.querySelectorAll("button"));
    const views = ["Reconnects", "Recovery"].map(label => buttons.find(b => b.textContent.trim() === label));
    for (let i = 0; i < 151; i++) views[i % 2].click();
  });
  await samples("reconnects");
  await page.waitForURL(/#hosting\/reconnects$/);
  for (const [path, csv] of [
    ["drive/earlier", "streaming"], ["drive/upgrade", "split-transfers"],
    ["albums/sharing", "reference-example"], ["albums/reader", "references"], ["albums/sqlite", "reference-reader"], ["albums/index", "reference-index"],
    ["api/writes", "small-writes"], ["api/load", "write-load"],
    ["clients/exports", "exports"], ["hosting/reconnects", "reconnects"],
  ]) {
    await page.goto(pathToFileURL(input).href + "#" + path);
    await page.locator('.export[download="sync-' + csv + '.csv"]').waitFor();
    await samples(csv);
  }
  await enter("capacity");
  await samples("capacity");
  await samples("capacity-chunks", '[download="sync-capacity-chunks.csv"]');
  await samples("capacity-foundationdb", '[download="sync-capacity-foundationdb.csv"]');
  await figures("55 TB", "30.7 TB");
  await click("100 kB");
  await figures("3.39 PB", "2.64 PB");
  await page.getByRole("slider").press("Home");
  await figures("113 TB", "88 TB");
  await page.getByLabel("Retained log entries").selectOption("0");
  await page.getByLabel("Storage per account").selectOption("10");
  await page.getByLabel("Database copies").selectOption({ label: "3 copies" });
  await click("Model 1 GB");
  assert.match(await page.locator(".caption").innerText(), /^3 identical metadata copies/);
  await click("Dark theme");
  for (const width of [320, 390, 490, 560, 740, 880, 985, 1024, 1101, 1440]) {
    await page.setViewportSize({ width, height: 740 });
    for (const tab of ["drive", "earlier", "spaces", "paired", "zip", "albums", "publisher", "sqlite", "sharing", "index", "clients", "links", "destinations", "exports", "servers", "transfers", "office", "realtime", "api", "writes", "load", "native", "encrypted", "clusters", "stages", "bursts", "reconnects", "recovery", "capacity"]) {
      const hosting = { native: "Native files", encrypted: "Encrypted files", clusters: "Cluster API", stages: "Cluster API", bursts: "One account", reconnects: "Reconnects", recovery: "Recovery" }[tab];
      const space = { spaces: "Overview", paired: "Local pairs", zip: "ZIP saves" }[tab];
      const album = { albums: "Reader", publisher: "Publisher", sqlite: "SQLite", sharing: "Sharing", index: "Large index" }[tab];
      const api = { api: "API count", writes: "Small writes", load: "Write load" }[tab];
      await enter(api ? "api" : space ? "spaces" : album ? "albums" : tab === "earlier" ? "drive" : hosting ? "hosting" : ["links", "destinations", "exports", "servers"].includes(tab) ? "clients" : tab);
      if (api) await click(api);
      if (tab === "load") {
        await click("64");
        await click("60 seconds");
      }
      if (space) await click(space);
      if (album) await click(album);
      if (tab === "publisher") await albumAction.selectOption("import");
      if (tab === "albums" || tab === "sqlite") await albumAction.selectOption("reconnect");
      if (hosting) await click(hosting);
      if (tab === "drive") await click("Release upgrade");
      if (tab === "earlier") await click("Earlier clients");
      if (tab === "stages") await click("File steps");
      if (tab === "clients") await click("Installed");
      if (tab === "links") await click("Slow links");
      if (tab === "destinations") await click("Destinations");
      if (tab === "exports") await click("Exports");
      if (tab === "servers") await click("API builds");
      if (["drive", "native"].includes(tab) && width < 740) await click("File sizes");
      await page.locator("details").evaluate((details) => (details.open = true));
      const overflow = await page.evaluate(() => {
        const sizes = document.querySelectorAll(
          "body,.top,nav,main,.panel,.observation,.legend,.choices,.choices button,.bar-row,table,.method",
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
    "verified SDK, Drive, space, album, link, storage, API, hosting and capacity charts, CSV data and widths",
  );
} finally {
  await browser.close();
}
