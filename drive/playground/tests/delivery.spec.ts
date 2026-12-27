import { readFileSync } from "node:fs";
import { strFromU8, unzipSync } from "fflate";
import { button, dist, expect, offline, test } from "./browser";

// Serve the exact contents of the distribution ZIP at a nested path using
// Playwright's route handler. No test web server or internet access is needed.
test("the static ZIP runs from a subdirectory and works after the network goes away", async ({ page }) => {
  const files = unzipSync(readFileSync(new URL("sync-playground.zip", dist)));
  const base = "https://demo.invalid/examples/sync/";
  const types: Record<string, string> = {
    html: "text/html; charset=utf-8",
    js: "text/javascript",
    css: "text/css",
    wasm: "application/wasm",
  };
  expect(Object.keys(files)).toContain("index.html");
  const seen = new Set<string>();
  const unknown: string[] = [];
  await page.route(/^https?:/, async route => {
    const url = route.request().url();
    const asset = url.startsWith(base) ? url.slice(base.length) || "index.html" : "";
    const type = types[asset.split(".").at(-1)!];
    if (!files[asset] || !type) {
      unknown.push(url);
      return route.abort();
    }
    seen.add(asset);
    await route.fulfill({ body: Buffer.from(files[asset]), contentType: type });
  });
  // Firefox rejects offline navigation before its route handler can
  // return the ZIP. The handler above fulfills or aborts every web request.
  await page.context().setOffline(false);
  await page.goto(base + "#guide/start");
  await button(page, "Open both copies").click();
  expect([...seen].sort()).toEqual(Object.keys(files).filter(name => name !== "NOTICES.txt").sort());
  expect(strFromU8(files["NOTICES.txt"])).toContain("Source First License");
  expect(strFromU8(files["NOTICES.txt"])).toContain("@fontsource-variable/inter");
  await page.context().setOffline(true);
  await page.unrouteAll({ behavior: "wait" });
  await page.route(/^https?:/, route => {
    unknown.push(route.request().url());
    return route.abort();
  });
  const download = page.waitForEvent("download");
  await button(page, "License and notices").click();
  expect(readFileSync(await (await download).path()).equals(files["NOTICES.txt"])).toBe(true);
  await button(page, "12").click();
  await button(page, "Send change").click();
  await button(page, "Open on phone").click();
  await expect(page.locator(".proof .sample").last()).toContainText("12.");
  await button(page, "Restart lesson").click();
  await expect(button(page, "Open both copies")).toBeVisible();
  // The guide and the free workspace share one engine download. They
  // must not share an account, a change log, or a live worker.
  await button(page, "Playground").click();
  await expect(button(page, "Send & sync")).toBeVisible();
  await button(page, "Send & sync").click();
  await expect(button(page, /Inspect transaction/)).toBeVisible();
  await button(page, "Guide").click();
  await button(page, "Open both copies").click();
  await expect(page.locator(".proof .sample").first()).toContainText("10.");
  expect(unknown).toEqual([]);
});

test("the standalone file has no external assets and starts with disposable data after a reload", async ({ page }) => {
  const urls: string[] = [];
  page.on("request", request => {
    const url = request.url();
    if (!/^(data|blob):/.test(url) && url.split("#")[0] !== offline) urls.push(url);
  });
  await page.goto(offline + "#playground");
  const download = page.waitForEvent("download");
  await button(page, "License and notices").click();
  const notices = readFileSync(await (await download).path(), "utf8");
  for (const name of ["Source First License", "svelte", "fflate", "rusqlite", "ml-kem", "ml-dsa"]) {
    expect(notices.includes(name), name).toBe(true);
  }
  await button(page, "Send & sync").click();
  await expect(button(page, /Inspect transaction/)).toBeVisible();
  await button(page, "Browse files").click();
  await expect(button(page, /hello\.txt/)).toBeVisible();
  await page.reload();
  await button(page, "Browse files").click();
  await expect(button(page, /welcome\.txt/)).toBeVisible();
  await expect(button(page, /hello\.txt/)).toHaveCount(0);
  expect(urls).toEqual([]);
});
