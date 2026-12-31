import { cpSync, readdirSync } from "node:fs";
import { resolve } from "node:path";
import { credentials, expect, openLink, openSetup, register, test, type Instance } from "./fixtures";
import { add, button, createLink, heading, screenshot } from "./actions";

// Force the real server to return 404 for a previously referenced URL.
// Browser automation cannot intercept worker requests reliably on all engines.
async function missingBundle(drive: Instance, pattern: RegExp) {
  const web = test.info().outputPath("partial");
  const file = readdirSync("dist/assets").find(f => pattern.test(f));
  if (!file) throw new Error("No matching bundle");
  const asset = resolve("dist/assets",file);
  cpSync("dist",web,{recursive:true,filter:path => !resolve(path).startsWith(asset)});
  await drive.stop();
  await drive.start(false,web);
  return async () => { await drive.stop(); await drive.start(false); };
}

test("sign-in in a tab left open through an upgrade can reload the worker",async ({drive,page,browser}) => {
  await register(page,drive.setup);
  await page.close();
  const tab = await browser.newPage();
  await openSetup(tab,drive.origin);
  await expect(button(tab,"Sign in")).toBeEnabled();
  const restored = await missingBundle(drive,/^worker-.*\.js$/);
  await credentials(tab,"robin",false);
  await expect(heading(tab,"Drive couldn’t start")).toBeVisible();
  await expect(tab.locator("input")).toHaveCount(0);
  await screenshot(tab,"update");
  await restored();
  await button(tab,"Reload Drive").click();
  await credentials(tab,"robin",false);
  await expect(heading(tab,"Unlock this browser")).toBeVisible();
  await tab.close();
});

test("a setup invitation survives an upgrade before registration",async ({drive,page}) => {
  // Ordinary operator-issued invitations survive a host restart.
  await openSetup(page,drive.invite());
  await expect(button(page,"Create account")).toBeEnabled();
  const restored = await missingBundle(drive,/^worker-.*\.js$/);
  await credentials(page,"sky",true);
  await expect(button(page,"Reload Drive")).toBeVisible();
  await restored();
  await button(page,"Reload Drive").click();
  await expect(button(page,"Create account")).toBeVisible();
  expect(new URL(page.url()).hash).toBe("");
  await credentials(page,"sky",true);
  await expect(heading(page,"Save your recovery key")).toBeVisible();
});

test("a missing WASM bundle during an upgrade keeps the shared link usable on reload",async ({drive,page,browser}) => {
  await register(page,drive.setup);
  await add(page,"journal.txt","Evening light");
  const link = await createLink(page,"journal.txt");
  await page.close();
  const restored = await missingBundle(drive,/\.wasm$/);
  const tab = await browser.newPage();
  await openLink(tab,link);
  await expect(button(tab,"Reload Drive")).toBeVisible();
  expect(tab.url() === drive.origin + "/").toBe(true);
  await restored();
  await button(tab,"Reload Drive").click();
  await expect(tab.getByRole("region",{name:"File preview"})).toContainText("Evening light");
  expect(tab.url() === drive.origin + "/").toBe(true);
  await tab.close();
});
