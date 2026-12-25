// Film the checked-in samples. None of these scenes need a host or a live account.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { expect, test, type Browser, type Page } from "@playwright/test";
import { both, chapter, hit, out, point, profile, tap, wait } from "./film";

const transfers = chapter(1, "File transfers");
const delivery = chapter(2, "Drafts and realtime delivery");
const service = chapter(3, "API measurements");
const storage = chapter(4, "Metadata capacity");

async function report(browser: Browser, tab = "transfers", size: "wide" | "pair" = "wide") {
  const p = await profile(browser, size);
  await p.context().setOffline(true);
  await p.emulateMedia({ colorScheme: "light" });
  await p.goto(pathToFileURL(join(out, "sync-performance.html")).href + "#" + tab);
  await expect(p.locator("nav a[aria-current]")).toHaveAttribute("href", "#" + tab);
  await p.evaluate(() => document.fonts.ready);
  return p;
}

async function values(p: Page, ...labels: string[]) {
  await expect(p.locator(".headline strong")).toHaveText(labels);
  await wait(450);
}

async function network(p: Page, name: string) {
  const select = p.getByLabel("Network profile");
  await point(select, 0.87);
  await wait(200);
  await select.selectOption(name);
  await wait(480);
}

async function visit(p: Page, name: string) {
  const link = p.getByRole("link", { name, exact: true });
  await hit(link);
  await expect(link).toHaveAttribute("aria-current", "page");
}

test("Compare the time the sender and receiver actually wait", async ({ browser }) => {
  const p = await report(browser);
  await transfers(
    1,
    "One file, two browsers",
    "Start with a one-gigabyte file on local disk. Upload time ends when the second browser lists it. The median fell from ninety seconds to just under thirteen.",
    p,
    async () => {
      await values(p, "12.84 s", "5.78 s");
      await point(p.locator(".pair").first().locator(".track").last(), 0.16);
      await wait(800);
    },
  );
  await transfers(
    2,
    "Saving the other copy",
    "The download clock runs until the second browser finishes saving. That took under six seconds. Each run checked the downloaded bytes.",
    p,
    async () => {
      await point(p.locator(".teal .track").last(), 0.54);
      await wait(520);
      await point(p.locator("tr.selected"), 0.9);
    },
  );
  await transfers(
    3,
    "Compare smaller files",
    "Switch to one megabyte. The local download actually took seventeen milliseconds longer. With just three runs per build, small differences are worth checking again.",
    p,
    async () => {
      await tap(p, "1 MB");
      await values(p, "460 ms", "99 ms");
      await tap(p, "Profiles");
      await expect(p.locator(".comparison tbody tr")).toHaveCount(6);
    },
  );
  await transfers(
    4,
    "A slow uplink",
    "On a simulated mobile link, ten megabits per second sets a hard limit. Even after the improvements, sending a gigabyte took about fourteen minutes.",
    p,
    async () => {
      await tap(p, "1 GB");
      await network(p, "mobile");
      await values(p, "14m 9s", "3m 23s");
      await point(p.locator("tr.selected"), 0.2);
    },
  );
  await transfers(
    5,
    "A longer round trip",
    "Now give both directions two hundred megabits per second, with a hundred and fifty milliseconds of round trip delay. The upload dropped from over two minutes to fifty seconds.",
    p,
    async () => {
      await network(p, "remote");
      await values(p, "50.43 s", "41.34 s");
      await point(p.locator(".pair").first().locator(".track").last(), 0.36);
    },
  );
  await transfers(
    6,
    "A different storage experiment",
    "Object storage uses a different pair of builds. On this same link, a hundred-megabyte upload improved, while the download took about seven percent longer.",
    p,
    async () => {
      await tap(p, "Object storage");
      await tap(p, "100 MB");
      await values(p, "6.96 s", "5.14 s");
      await expect(p.locator(".change.loss")).toContainText("7.4%");
      await point(p.locator("tr.selected"), 0.87);
    },
  );
  await transfers(
    7,
    "Inspect the three runs",
    "Remove the simulated network limits. Object storage uploads fell from forty-two to sixteen seconds for a gigabyte. Open the measurements to see every trial.",
    p,
    async () => {
      await network(p, "local");
      await tap(p, "1 GB");
      await values(p, "15.57 s", "4.96 s");
      await hit(p.locator("summary"));
      await p.locator(".method table").scrollIntoViewIfNeeded();
      await expect(p.locator(".method tbody tr")).toHaveCount(6);
      await wait(800);
    },
  );
  await p.context().close();
});

test("Show the effects of frequent saves and uneven readers", async ({ browser }) => {
  const p = await report(browser, "office");
  await delivery(
    1,
    "Thirty seconds of typing",
    "The browser used to rewrite the whole draft. Saving just the changed parts cut local writes from over a gigabyte to about forty-six megabytes. All six documents reopened exactly.",
    p,
    async () => {
      await values(p, "45.8 MB", "823 ms");
      await point(p.locator(".drafts .selected").first(), 0.69);
      await wait(750);
      await point(p.locator(".pair").last().locator(".track").last(), 0.36);
    },
  );
  await delivery(
    2,
    "When readers pause",
    "Here, nineteen hundred readers stopped consuming updates for twenty-five seconds. With a shared queue budget, average peak memory fell from about nineteen GiB to seven hundred MiB.",
    p,
    async () => {
      await visit(p, "Realtime");
      await values(p, "706.5 MiB", "119 ms");
      await point(p.locator(".peaks tbody tr").first(), 0.63);
      await wait(720);
    },
  );
  const left = await report(browser, "realtime", "pair");
  const right = await report(browser, "realtime", "pair");
  await tap(right, "Throughput");
  const sides = both(left, right, "1,900 paused readers", "One active reader");
  await delivery(
    3,
    "What the memory limit costs",
    "The separate test on the right has one active reader. For the largest events, throughput fell by thirty-one percent. File transfers use a different path.",
    sides,
    async () => {
      await values(left, "706.5 MiB", "119 ms");
      await values(right, "7,500/s", "6.44 GiB/s");
      await point(right.locator("tr.selected"), 0.82);
      await wait(640);
    },
  );
  await delivery(
    4,
    "Small updates",
    "Smaller updates tell a different story. At two hundred bytes, the shared build delivered about two hundred and ninety thousand events per second on this machine.",
    sides,
    async () => {
      await tap(right, "16 KiB");
      await wait(390);
      await tap(right, "200 B");
      await values(right, "291,000/s", "55.5 MiB/s");
    },
  );
  await delivery(
    5,
    "A second memory setting",
    "Using four memory arenas reduced the peak further in these two runs. The totals include the test clients. Other machines and memory allocators may behave differently.",
    p,
    async () => {
      await hit(p.getByRole("checkbox"));
      await values(p, "278.5 MiB", "124 ms");
      await point(p.locator(".peaks tbody tr").first(), 0.65);
    },
  );
  await Promise.all([p, left, right].map((page) => page.context().close()));
});

test("Compare throughput and tail latency under the same workload", async ({ browser }) => {
  const p = await report(browser, "api");
  const plots = p.locator(".bar-set");
  await service(
    1,
    "One, two or four API instances",
    "With thirty-two clients, signed log appends rose from about three hundred and twenty to eight hundred and fifty-seven per second. All instances ran on one machine.",
    p,
    async () => {
      await expect(plots.first().locator(".bar-row b")).toHaveText(["320.4", "638.8", "856.7"]);
      await point(plots.first().locator(".bar-row").last(), 0.77);
      await wait(690);
    },
  );
  await service(
    2,
    "File writes peak at two",
    "File writes peaked at two instances. Repeated file reads were fastest with one. Compare these charts within the same workload, since each has a separate scale.",
    p,
    async () => {
      await point(plots.nth(2).locator(".best"), 0.72);
      await expect(plots.nth(2).locator(".best b")).toHaveText("96.3");
      await wait(560);
      await point(plots.last().locator(".best"), 0.72);
    },
  );
  await service(
    3,
    "The slowest one percent",
    "Choose the ninety-ninth percentile. In this test, the cutoff for the slowest one percent of file writes was just over half a second with two instances.",
    p,
    async () => {
      await tap(p, "p99");
      await expect(plots.nth(2).locator(".best b")).toHaveText("524.3");
      await point(plots.nth(2).locator(".best"), 0.74);
    },
  );
  await service(
    4,
    "Compare storage setups",
    "Return to operations per second and compare storage with a single API. Change the client count, or download the raw measurements to inspect each five-second window.",
    p,
    async () => {
      await tap(p, "Ops/s");
      await tap(p, "Storage", 650);
      await expect(plots.nth(2).locator(".best b")).toHaveText("84.7");
      await tap(p, "8", 710);
      const pending = p.waitForEvent("download");
      await hit(p.locator(".export"));
      const download = await pending;
      expect(download.suggestedFilename()).toBe("sync-api.csv");
      expect((await readFile(await download.path(), "utf8")).trim().split("\n")).toHaveLength(217);
    },
  );
  await p.context().close();
});

test("Distinguish a capacity estimate from a deployment", async ({ browser }) => {
  const p = await report(browser, "api");
  const volume = p.getByRole("slider");
  await storage(
    1,
    "Planning for a petabyte",
    "The capacity calculator projects from smaller measured samples. At one petabyte of user data, a million one-gigabyte files need about 1.8 terabytes of metadata in PostgreSQL, or one in FoundationDB.",
    p,
    async () => {
      await visit(p, "Capacity");
      await point(volume, 0.98);
      await volume.press("Home");
      await expect(volume).toHaveValue("1");
      await expect(p.locator(".intro p")).toContainText("1M files");
    },
  );
  await storage(
    2,
    "Scale up to thirty petabytes",
    "Move the slider to thirty petabytes. The estimate rises to fifty-five terabytes in PostgreSQL and about thirty-one in FoundationDB. The references to encrypted chunks account for most of it.",
    p,
    async () => {
      await point(volume, 0.01);
      await p.mouse.down();
      await point(volume, 0.99);
      await p.mouse.up();
      await volume.press("End");
      await values(p, "55 TB", "30.7 TB");
      await point(p.locator(".stack").first(), 0.68);
    },
  );
  await storage(
    3,
    "The same volume in smaller files",
    "Keep the data volume fixed and choose one-megabyte files. Now choose a hundred kilobytes. Three hundred billion files would take over three petabytes of PostgreSQL metadata and about 2.6 in FoundationDB.",
    p,
    async () => {
      await tap(p, "1 MB");
      await values(p, "385 TB", "291 TB");
      await wait(380);
      await tap(p, "100 kB");
      await values(p, "3.39 PB", "2.64 PB");
      await point(p.locator("tr.selected"), 0.66);
    },
  );
  await storage(
    4,
    "What the model leaves out",
    "Change the retained history to see its contribution. These estimates exclude extra copies, backups and room for growth. The full report opens offline alongside this video.",
    p,
    async () => {
      const history = p.getByLabel("Retained log entries");
      await point(history);
      await history.selectOption("10");
      await wait(540);
      await hit(p.locator("summary"));
      await p.locator(".method").scrollIntoViewIfNeeded();
      await expect(p.locator(".method")).toContainText("projections do not establish a tested capacity");
      await wait(560);
    },
  );
  await p.context().close();
});
