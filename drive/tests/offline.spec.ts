import { randomBytes } from "node:crypto";
import type { Page } from "@playwright/test";
import { inspectWorker, credentials, diagnose, expect, register, test } from "./fixtures";
import { action, add, button, bytes, choose, clearCache, field, heading, newFolder, open, pair, screenshot, signOut, sync } from "./actions";

const saved = (page: Page, name: string) => open(page,name).locator('[aria-label="Available offline"]');
const inherited = (page: Page, name: string) => open(page,name).locator('[aria-label="Available offline with folder"]');

test("offline folder survives ordinary cache loss, reload and a disconnected download",async ({drive,page,context}) => {
  diagnose(page);
  await inspectWorker(page);
  await register(page,drive.setup);
  const text = "Local copy check 7c2c0caf";
  const file = Buffer.concat([Buffer.from(text),randomBytes(1_400_000)]);
  await newFolder(page,"Field trip");
  await open(page,"Field trip").click();
  await add(page,"map.bin",file,"application/octet-stream");
  await sync(page);
  await page.goBack();
  await action(page,"Field trip","Make available offline");
  await expect(saved(page,"Field trip")).toHaveCount(1);
  await signOut(page);
  expect(await clearCache(page,text)).toBeGreaterThan(1);

  await page.reload();
  await credentials(page,"robin",false);
  await expect(saved(page,"Field trip")).toHaveCount(1);
  const chunks: string[] = [];
  context.on("request",req => { if (req.url().endsWith("/chunks/read")) chunks.push(req.method()); });
  await context.setOffline(true);
  try {
    await button(page,"Offline files").click();
    await expect(saved(page,"Field trip")).toHaveCount(1);
    await expect(page.getByRole("progressbar",{name:"Offline storage used"})).toBeVisible();
    await open(page,"Field trip").click();
    await expect(inherited(page,"map.bin")).toHaveCount(1);
    const result = await bytes(page,() => action(page,"map.bin","Download"));
    expect(file.equals(result.data)).toBe(true);
    expect(chunks).toHaveLength(0);
    await action(page,"map.bin","Keep offline separately");
    await expect(saved(page,"map.bin")).toHaveCount(1);
    await page.goBack();
    await expect(saved(page,"Field trip")).toHaveCount(1);
    await action(page,"Field trip","Remove offline copy");
    await expect(open(page,"Field trip")).toHaveCount(0);
    await expect(saved(page,"map.bin")).toHaveCount(1);
    await action(page,"map.bin","Remove offline copy");
    await expect(heading(page,"No offline files yet")).toBeVisible();
  } finally { await context.setOffline(false); }
});

test("offline selections belong to one browser and include new files in My drive",async ({drive,page,browser}) => {
  await register(page,drive.setup);
  await button(page,"Add sample files").click();
  await expect(open(page,"Travel plans")).toBeVisible();
  await expect(page.locator(".transfer")).toHaveCount(0);
  await sync(page);
  const second = await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await pair(page,second,drive.origin);
    await expect(open(second,"Travel plans")).toBeVisible();
    await action(second,"Travel plans","Make available offline");
    await expect(saved(second,"Travel plans")).toHaveCount(1);
    await action(second,"Trip budget.csv","Make available offline");
    await expect(saved(second,"Trip budget.csv")).toHaveCount(1);
    await action(second,"First light.jpg","Make available offline");
    await button(second,"Offline files").click();
    await expect(saved(second,"First light.jpg")).toHaveCount(1);
    await expect(second.locator(".toast")).toHaveCount(0);
    await screenshot(second,"offline");
    await second.setViewportSize({width:390,height:844});
    await screenshot(second,"offline-mobile");
    for (const width of [390,320,768]) {
      await second.setViewportSize({width,height:844});
      expect(await second.locator(".scroller").evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    }
    await button(page,"Offline files").click();
    await expect(heading(page,"No offline files yet")).toBeVisible();
    await button(page,"Save My drive offline").click();
    await expect(saved(page,"My drive")).toHaveCount(1);
    await open(page,"My drive").click();
    await expect(inherited(page,"Travel plans")).toHaveCount(1);
    await add(page,"receipt.txt","Pack pocket change.");
    await sync(page);
    await expect(inherited(page,"receipt.txt")).toHaveCount(1);
    await page.goBack();
    await action(page,"My drive","Remove offline copy");
    await expect(heading(page,"No offline files yet")).toBeVisible();
    await expect(saved(second,"Travel plans")).toHaveCount(1);
  } finally { await second.close(); }
});

test("a pinned document reopens and accepts edits offline after a reload",async ({drive,page,context}) => {
  diagnose(page);
  await inspectWorker(page);
  await register(page,drive.setup);
  const name = "Trail journal";
  const text = page.getByRole("textbox",{name:"Document text"});
  await button(page,"More upload options").click();
  await choose(page,"Collaborative document");
  await field(page,"Document name").fill(name);
  await button(page,"Create document").click();
  await text.fill("Boardwalk by the lake");
  await button(page,"Done").click();
  await sync(page);
  await action(page,name,"Make available offline");
  await expect(saved(page,name)).toHaveCount(1);
  await signOut(page);
  await page.reload();
  await credentials(page,"robin",false);
  await expect(saved(page,name)).toHaveCount(1);
  await context.setOffline(true);
  try {
    await button(page,"Offline files").click();
    await open(page,name).click();
    await expect(text).toHaveText("Boardwalk by the lake");
    await text.fill("Take the northern trail");
    await button(page,"Done").click();
    await open(page,name).click();
    await expect(text).toHaveText("Take the northern trail");
    await button(page,"Done").click();
  } finally { await context.setOffline(false); }
  await sync(page);
  await expect(saved(page,name)).toHaveCount(1);
  await open(page,name).click();
  await expect(text).toHaveText("Take the northern trail");
});
