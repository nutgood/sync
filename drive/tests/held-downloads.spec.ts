import { randomBytes } from "node:crypto";
import { action, add, button, bytes, choose, dialog, field, heading, newFolder, open, pair, sync } from "./actions";
import { expect, openSetup, register, test } from "./fixtures";
import { proxied } from "./proxy";

test.beforeEach(async({page})=>{
  test.skip(!await page.evaluate(()=>typeof SharedWorker==="function"),"Requires shared workers");
});

const large="Tide survey.bin";

for (const task of ["Make a copy","Make available offline"]) {
  test("other tabs keep editing while a large download is held for: "+task,async({page,browser})=>{
    const site=await proxied();
    const context=await browser.newContext();
    let release=()=>{};
    try {
      await register(page,site.server.setup.replace(site.server.origin,site.origin));
      const contents=randomBytes(9*1024*1024);
      await add(page,large,contents,"application/octet-stream");
      await add(page,"Notes.txt","Leave at dawn");
      await sync(page);
      // This browser has the list but none of the large file's data.
      const first=await context.newPage();
      await pair(page,first,site.origin);
      await expect(open(first,large)).toBeVisible();
      await action(first,"Notes.txt","Make available offline");
      await expect(open(first,"Notes.txt").locator('[aria-label="Available offline"]')).toHaveCount(1);
      const second=await context.newPage();
      await openSetup(second,site.origin);
      await expect(open(second,large)).toBeVisible();

      let held=0;
      const gate=new Promise<void>(done=>{release=done;});
      site.fault=path=>{ if (/\/chunks\/read/.test(path)) { held++; return gate; } return undefined; };
      await action(first,large,task);
      if (task==="Make a copy") {
        await field(first,"Copy name").fill("Survey copy.bin");
        await button(first,"Copy here").click();
      }
      await expect.poll(()=>held).toBeGreaterThan(0);

      await newFolder(second,"While copying");
      await button(second,"More upload options").click();
      await choose(second,"Collaborative document");
      await field(second,"Document name").fill("Journal");
      await button(second,"Create document").click();
      const text=second.getByRole("textbox",{name:"Document text"});
      await expect(text).toBeEditable();
      await text.fill("Fog lifted at ten");
      await expect(dialog(second).getByRole("status")).toHaveText(/Synced|Saved locally/);
      await button(second,"Done").click();
      await action(second,"Notes.txt","Remove offline copy");
      await expect(second.locator(".toast")).toContainText("Offline selection removed");
      await expect(open(second,"Notes.txt").locator('[aria-label="Available offline"]')).toHaveCount(0);
      await expect(open(second,"Survey copy.bin")).toHaveCount(0);

      release();
      if (task==="Make a copy") {
        await expect(dialog(first)).toHaveCount(0);
        await expect(heading(first,"My drive")).toBeVisible();
        const saved=await bytes(second,()=>action(second,"Survey copy.bin","Download"));
        expect(saved.data.equals(contents)).toBe(true);
      } else await expect(open(second,large).locator('[aria-label="Available offline"]')).toHaveCount(1);
    } finally {
      release();
      await context.close();
      await site.close();
    }
  });
}
