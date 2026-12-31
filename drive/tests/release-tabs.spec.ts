import { randomBytes } from "node:crypto";
import { resolve } from "node:path";
import type { Page } from "@playwright/test";
import { action, add, button, bytes, createLink, field, heading, open, reloadDocument, screenshot, signOut, sync } from "./actions";
import { driveWeb } from "./drive-web";
import { credentials, expect, finishSetup, openLink, openSetup, register, test } from "./fixtures";
import { Provider } from "./oidc-provider";
import { split } from "./split";

// Keep the real worker, storage and session protocol. Changing the script
// URL on the initial load gives the next release its own SharedWorker.
async function previousBuild(page:Page) {
  await page.addInitScript(()=>{
    const raw=sessionStorage.getItem("sync.reload.drive");
    if (raw) {
      Object.defineProperty(window,"leftAt",{value:JSON.parse(raw).at});
      return;
    }
    const Base=window.SharedWorker;
    window.SharedWorker=class extends Base {
      constructor(url:string|URL,options?:string|WorkerOptions) {
        const previous=new URL(url,location.href);
        previous.searchParams.set("build","previous");
        super(previous,options);
      }
    };
  });
}

const waiting=(page:Page)=>heading(page,"Finish updating Drive");
const leftAt=(page:Page)=>page.evaluate(()=>(window as Window & {leftAt?:number}).leftAt);
test.beforeEach(async({page})=>{
  test.skip(!await page.evaluate(()=>typeof SharedWorker==="function"),"Requires shared workers");
});

for (const mode of ["reload","close","sign out","cancel","expire"]) {
  test("a tab updates while the previous build is open, then "+mode,async({page,context,drive})=>{
    const other=await context.newPage();
    await previousBuild(page);
    await previousBuild(other);
    await register(page,drive.setup);
    const name="Tide chart.txt";
    await add(page,name,"High tide at noon");
    await sync(page);
    await openSetup(other,drive.origin);
    await expect(open(other,name)).toBeVisible();
    await reloadDocument(page);
    await expect(waiting(page)).toBeVisible();
    if (mode==="sign out" || mode==="cancel" || mode==="expire") {
      if (mode==="sign out") await signOut(other);
      else {
        if (mode==="cancel") await button(page,"Return to sign in").click();
        else {
          // Simulate returning to the waiting tab near its deadline. A
          // simulated browser clock also replaces Navigation Timing.
          await page.addInitScript(()=>{
            const key="sync.reload.drive";
            const raw=sessionStorage.getItem(key);
            if (raw) sessionStorage.setItem(key,JSON.stringify({...JSON.parse(raw),at:Date.now()-84_000}));
          });
          await reloadDocument(page);
          await expect(waiting(page)).toBeVisible();
        }
        await expect(button(page,"Sign in")).toBeVisible();
        await reloadDocument(other);
        await expect(open(other,name)).toBeVisible();
      }
      await expect(button(page,"Sign in")).toBeVisible();
      await expect(open(page,name)).toHaveCount(0);
      return;
    }
    if (mode==="close") await other.close();
    else {
      const first=await leftAt(page);
      expect(first).toBeGreaterThan(0);
      await screenshot(page,"waiting-for-tabs");
      await reloadDocument(page);
      await expect(waiting(page)).toBeVisible();
      expect(await leftAt(page)).toBe(first);
      const fresh=await context.newPage();
      await openSetup(fresh,drive.origin);
      await expect(fresh.getByText(/Reload the other tab/)).toBeVisible();
      await reloadDocument(other);
      await expect(open(other,name)).toBeVisible();
      await expect(open(fresh,name)).toBeVisible();
    }
    await expect(open(page,name)).toBeVisible();
    expect((await bytes(page,()=>action(page,name,"Download"))).data.toString()).toBe("High tide at noon");
    if (mode==="reload") {
      await add(page,"New.txt","Saved after updating");
      await expect(open(other,"New.txt")).toBeVisible();
    }
  });
}

for (const mode of ["reload","sign in"]) {
  test("an invitation survives an open tab from the previous build, then "+mode,async({page,context,drive})=>{
    await previousBuild(page);
    await register(page,drive.setup);
    await sync(page);
    const guest=await context.newPage();
    const url=drive.origin+"/join/example#private-secret";
    await guest.goto(url);
    await expect(guest.getByText(/Reload the other tab/)).toBeVisible();
    expect(guest.url()).toBe(drive.origin+"/");
    await expect(guest.getByText("Sign in to the account invited to this shared item.")).toBeVisible();
    if (mode==="reload") await reloadDocument(page);
    else {
      await page.close();
      await credentials(guest,"robin",false);
    }
    await expect(heading(guest,"Open an invitation")).toBeVisible();
    await expect(field(guest,"Invitation link")).toHaveValue(url);
    // The session took it. Signing out on purpose must not offer it again.
    await button(guest,"Close").click();
    await signOut(guest);
    await expect(guest.getByText("Sign in to the account invited to this shared item.")).toHaveCount(0);
  });
}

const previous=process.env.DRIVE_TEST_DEPLOYED_WEB;
const bin=process.env.DRIVE_WEB_BIN;
test("three OIDC tabs recover offline files through a Drive update and Sync restart",async({page,context,browser})=>{
  test.skip(!previous || !bin,"Set DRIVE_TEST_DEPLOYED_WEB and DRIVE_WEB_BIN for a split deployment upgrade");
  const provider=new Provider();
  const host=await split(provider);
  const older=driveWeb(bin!,host.app,host.api,previous);
  const writers=()=>page.evaluate(async()=>
    (await navigator.locks.query()).held?.filter(lock=>lock.name?.startsWith("drive-v1-")).length);
  const name="Survey.bin";
  const original=randomBytes(1_260_019);
  try {
    await host.stop();
    await older.start();
    await openSetup(page,host.server.setup);
    await button(page,"Continue with Northwind").click();
    await finishSetup(page);
    const other=await context.newPage();
    const last=await context.newPage();
    for (const tab of [other,last]) {
      await openSetup(tab,host.app);
      await expect(heading(tab,"My drive")).toBeVisible();
    }
    await sync(page);
    expect(await writers()).toBe(1);
    await host.server.stop();
    await add(page,name,original,"application/octet-stream");
    await expect(open(last,name)).toBeVisible();
    await older.stop();
    await host.start();
    for (const tab of [page,other]) {
      await reloadDocument(tab);
      await expect(waiting(tab)).toBeVisible();
    }
    expect(await writers()).toBe(1);
    await add(last,"Observation.txt","Saved in the last tab while offline");
    await host.server.start(false,resolve("dist-admin"));
    await reloadDocument(last);
    for (const tab of [page,other,last]) {
      await expect(button(tab,"Account menu for "+provider.email)).toBeVisible();
      await expect(open(tab,name)).toBeVisible();
      await expect(open(tab,"Observation.txt")).toBeVisible();
    }
    await sync(page);
    expect(await writers()).toBe(1);
    const link=await createLink(page,name);
    const guest=await browser.newPage();
    try {
      await openLink(guest,link);
      const result=await bytes(guest,()=>button(guest,"Download").click());
      expect(result.data.equals(original)).toBe(true);
    } finally { await guest.close(); }
    await signOut(page);
    for (const tab of [other,last]) await expect(button(tab,"Continue with Northwind")).toBeVisible();
    expect(provider.exchanges).toBe(1);
  } finally {
    await older.stop();
    await host.cleanup();
  }
});
