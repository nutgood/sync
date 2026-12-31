import { randomBytes, randomUUID } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { nativeApp } from "./native-app";
import type { APIRequestContext, BrowserContext, Page } from "@playwright/test";
import { action, add, button, bytes, createLink, dialog, field, heading, open, screenshot, signOut, sync } from "./actions";
import { acknowledgeStorage, inspectWorker, diagnose, expect, finishSetup, Instance, openAdmin, openLink, openSetup, register, test } from "./fixtures";
import { Provider } from "./oidc-provider";

const phrase=randomUUID();
const authButton=(page:Page)=>button(page,"Continue with Northwind");

async function start(options:{public?:boolean;open?:boolean;only?:boolean;database?:string;apps?:string;operator?:string}={}) {
  const drive=new Instance();
  const provider=new Provider();
  try {
    await provider.start();
    provider.confidential=!options.public;
    provider.configure(drive);
    if (options.apps) {
      drive.environment.FSYNC_OIDC_SYNC_CLIENT_IDS=options.apps;
      for (const id of options.apps.split(",")) provider.publicApps.add(id.trim());
    }
    if (options.operator) {
      const path=join(drive.data,"operator");
      writeFileSync(path,options.operator+"\n",{mode:0o600});
      drive.environment.FSYNC_ADMIN_TOKEN_FILE=path;
    }
    if (options.open) drive.environment.FSYNC_OIDC_REGISTRATION="open";
    if (options.only) drive.environment.FSYNC_LOCAL_LOGIN="false";
    // A PostgreSQL database is paired with a single fixture's data volume.
    if (options.database) drive.environment.FSYNC_DATABASE_URL_FILE=options.database;
    await drive.start();
    return {drive,provider,close:async()=>{await drive.cleanup();await provider.close();}};
  } catch(e) {await drive.cleanup();await provider.close();throw e;}
}

async function choosePassword(page:Page) {
  await expect(heading(page,"Protect this browser")).toBeVisible();
  await field(page,"Browser password").fill(phrase);
  await field(page,"Confirm browser password").fill(phrase);
  await button(page,"Continue").click();
}

async function enroll(page:Page,url:string) {
  await openSetup(page,url);
  await authButton(page).click();
  return finishSetup(page);
}

async function authorize(request:APIRequestContext,drive:Instance,data:object={}) {
  const begin=await request.post(drive.origin+"/drive/oidc/start",{data});
  expect(begin.status()).toBe(200);
  const {url,state,browser}=await begin.json();
  const response=await request.get(url,{maxRedirects:0});
  expect(response.status()).toBe(302);
  const params=new URL(response.headers().location).searchParams;
  expect(params.get("state")===state).toBe(true);
  return {code:params.get("code"),state,browser,iss:params.get("iss")};
}

test("OIDC binds sign-in to one browser, one authorization code and a trusted identity",async({request})=>{
  const {drive,provider,close}=await start({open:true});
  try{
    const finish=(data:object)=>request.post(drive.origin+"/drive/oidc/finish",{data});
    const config=await (await request.get(drive.origin+"/drive/config")).text();
    expect(config.includes(provider.secret)).toBe(false);
    const data=await authorize(request,drive);
    for (const bad of [{...data,state:"other"},{...data,browser:randomBytes(32).toString("hex")},{...data,iss:"https://other.example"}]){
      expect((await finish(bad)).status()).toBe(401);
    }
    expect(provider.exchanges).toBe(0);
    const success=await finish(data);
    expect(success.status()).toBe(200);
    expect((await success.json()).username).toBe(provider.email);
    expect((await finish(data)).status()).toBe(401);
    expect(provider.exchanges).toBe(1);
    const now=Math.floor(Date.now()/1000);
    for (const override of [
      {nonce:"wrong"},{aud:"other"},{aud:[provider.id,"other"]},{azp:"other"},
      {iss:"https://other.example"},{exp:now-1},{nbf:now+600},{iat:now+3600},{sub:""},{at_hash:"wrong"},
    ]) {
      provider.override=override;
      const r=await finish(await authorize(request,drive));
      expect(r.status(),Object.keys(override)[0]).toBe(401);
    }
    provider.override={};
    provider.badSignature=true;
    expect((await finish(await authorize(request,drive))).status()).toBe(401);
    expect([provider.secret,data.browser,data.code].every(value=>!drive.diagnostics.includes(value))).toBe(true);
  }finally{await close();}
});

test("a used or damaged setup link only blocks sign-in when registration needs one",async({request})=>{
  for (const open of [true,false]) {
    const {drive,provider,close}=await start({open});
    try {
      const invite=new URL(drive.setup).hash.slice("#setup=".length);
      const finish=async(subject:string)=>{
        provider.subject=subject;
        return (await request.post(drive.origin+"/drive/oidc/finish",{data:await authorize(request,drive,{invite})})).status();
      };
      expect(await finish("first")).toBe(200);
      expect(await finish("second")).toBe(open?200:403);
      // An existing account never needs its link again.
      expect(await finish("first")).toBe(200);
      const damaged=await request.post(drive.origin+"/drive/oidc/start",{data:{invite:"damaged"}});
      expect(damaged.status()).toBe(open?200:403);
    } finally {await close();}
  }
});

test("OIDC enrollment, browser unlock, email change and new-device recovery survive restart", {tag:"@home-profile"}, async({page,browser,context})=>{
  const {drive,provider,close}=await start({database:process.env.DRIVE_TEST_OIDC_URL_FILE});
  diagnose(page);
  let leaked=false;
  context.on("request",r=>{ if([r.postData()??"",r.url()].some(t=>t.includes(phrase)||t.includes(provider.secret))) leaked=true; });
  try{
    await openSetup(page,drive.origin);
    await expect(authButton(page)).toBeVisible();
    await screenshot(page,"oidc-login");
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("setup link");
    await page.goto(drive.setup);
    await page.getByRole("checkbox",{name:/Require a browser password/}).check();
    await authButton(page).click();
    await expect(heading(page,"Protect this browser")).toBeVisible();
    await screenshot(page,"oidc-protect");
    await choosePassword(page);
    const recovery=await finishSetup(page);
    await add(page,"Field notes.md","The north trail reopens tomorrow.");
    await sync(page);
    const authorizations=provider.authorizations;
    await page.reload();
    await expect(open(page,"Field notes.md")).toBeVisible();
    expect(provider.authorizations).toBe(authorizations);
    await expect(page.getByRole("button",{name:"Account menu for "+provider.email})).toBeVisible();
    await signOut(page);
    const saved=await page.evaluate(()=>JSON.stringify([sessionStorage,localStorage,document.cookie]));
    expect(saved.includes(phrase)||saved.includes(provider.secret)||saved.includes("drive.oidc")).toBe(false);
    expect(page.url()).toBe(drive.origin+"/");
    expect(leaked).toBe(false);

    await drive.stop();
    await drive.start(false);
    provider.email="alex.lee@example.org";
    await authButton(page).click();
    await expect(heading(page,"Unlock this browser")).toBeVisible();
    await screenshot(page,"oidc-unlock");
    await field(page,"Browser password").fill(randomUUID());
    await button(page,"Unlock Drive").click();
    await expect(page.getByRole("alert")).toContainText("Couldn’t unlock");
    await field(page,"Browser password").fill(phrase);
    await button(page,"Unlock Drive").click();
    await expect(open(page,"Field notes.md")).toBeVisible();
    await expect(page.getByRole("button",{name:"Account menu for "+provider.email})).toBeVisible();
    await sync(page);

    const second=await browser.newPage();
    await openSetup(second,drive.origin);
    await authButton(second).click();
    await acknowledgeStorage(second);
    await button(second,"Use recovery key").click();
    await field(second,"Recovery key").fill(recovery);
    await button(second,"Recover access").click();
    await expect(open(second,"Field notes.md")).toBeVisible();
    await open(second,"Field notes.md").click();
    await expect(dialog(second)).toContainText("The north trail reopens tomorrow.");
    await second.close();
    provider.subject="other-subject-same-email";
    await signOut(page);
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("setup link");
    expect(leaked).toBe(false);
  }finally{await close();}
});

// Inspect only the type of local protection. Never export browser keys.
async function protection(page:Page,damage=false) {
  return page.evaluate(async damage=>{
    const replicas=(await indexedDB.databases()).filter(x=>x.name?.startsWith("drive-v1-"));
    if (replicas.length!==1) throw new Error("Expected the same device replica");
    const db=await new Promise<IDBDatabase>((resolve,reject)=>{
      const req=indexedDB.open(replicas[0].name!);
      req.onerror=()=>reject(req.error);
      req.onsuccess=()=>resolve(req.result);
    });
    try {
      const tx=db.transaction("salt",damage?"readwrite":"readonly");
      const table=tx.objectStore("salt");
      const key=table.get("protection");
      const device=table.get("device");
      if (damage) key.onsuccess=()=>table.put({...key.result,key:undefined},"protection");
      await new Promise<void>((resolve,reject)=>{
        tx.oncomplete=()=>resolve();
        tx.onabort=()=>reject(tx.error);
      });
      const envelope=key.result;
      return {device:device.result,mode:envelope?.mode??"legacy",key:envelope?.key?.extractable??null};
    } finally {db.close();}
  },damage);
}

test("OIDC remembers a device by default and can turn password protection on and off",async({page})=>{
  const {drive,provider,close}=await start({open:true});
  try {
    await enroll(page,drive.origin);
    await add(page,"Draft.md","Proof of continuity");
    await sync(page);
    const original=await protection(page);
    expect(original).toMatchObject({mode:"automatic",key:false});
    await signOut(page);
    await page.reload();
    await expect(authButton(page)).toBeVisible();
    expect(provider.exchanges).toBe(1);
    await authButton(page).click();
    await expect(open(page,"Draft.md")).toBeVisible();
    expect(provider.exchanges).toBe(2);
    await signOut(page);

    await page.getByRole("checkbox",{name:/Require a browser password/}).check();
    await authButton(page).click();
    await choosePassword(page);
    await expect(open(page,"Draft.md")).toBeVisible();
    expect(await protection(page)).toEqual({...original,mode:"password",key:null});
    await signOut(page);

    await authButton(page).click();
    const keep=page.getByRole("checkbox",{name:/Keep requiring a browser password/});
    await expect(keep).toBeChecked();
    await keep.uncheck();
    await field(page,"Browser password").fill(phrase);
    await button(page,"Unlock Drive").click();
    await expect(open(page,"Draft.md")).toBeVisible();
    expect(await protection(page)).toEqual(original);
    await signOut(page);
    await authButton(page).click();
    await expect(open(page,"Draft.md")).toBeVisible();
    await signOut(page);

    // A missing wrapping key must not silently reset the device.
    await protection(page,true);
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("unlock data is incomplete");
    expect(await protection(page)).toEqual({...original,key:null});
  }finally{await close();}
});

test("an older password-protected OIDC replica upgrades in place with unsent files",async({page})=>{
  test.skip(!process.env.DRIVE_TEST_LEGACY_WEB,"Set DRIVE_TEST_LEGACY_WEB to the previous web build");
  const {drive,close}=await start({open:true});
  try {
    await drive.stop();
    await drive.start(false,process.env.DRIVE_TEST_LEGACY_WEB);
    await openSetup(page,drive.origin);
    await authButton(page).click();
    await choosePassword(page);
    await finishSetup(page);
    await sync(page);
    const original=await protection(page);
    expect(original.mode).toBe("legacy");
    // Stop the API itself. Simulated offline mode can also prevent WebKit
    // from reading a local File, and can miss a shared worker's requests.
    await drive.stop();
    await add(page,"Pending.md","Saved before the upgrade");
    await page.getByRole("button",{name:/Account menu for/}).click();
    await page.getByRole("menuitem",{name:"Sign out",exact:true}).click();
    await button(page,"Sign out anyway").click();
    await page.goto("about:blank");
    await drive.start(false);

    await page.goto(drive.origin);
    await authButton(page).click();
    await expect(page.getByRole("checkbox",{name:/Keep requiring a browser password/})).not.toBeChecked();
    await screenshot(page,"oidc-upgrade");
    await field(page,"Browser password").fill(randomUUID());
    await button(page,"Unlock Drive").click();
    await expect(page.getByRole("alert")).toContainText("Couldn’t unlock");
    expect(await protection(page)).toEqual(original);
    await field(page,"Browser password").fill(phrase);
    await button(page,"Unlock Drive").click();
    await expect(open(page,"Pending.md")).toBeVisible();
    expect(await protection(page)).toEqual({...original,mode:"automatic",key:false});
    await sync(page);
    await signOut(page);
    await authButton(page).click();
    await open(page,"Pending.md").click();
    await expect(dialog(page)).toContainText("Saved before the upgrade");
  }finally{await close();}
});

test("two tabs share one OIDC grant, with no provider visit on attach or refresh",async ({context,page})=>{
  const {drive,provider,close}=await start({only:true,open:true});
  try {
    await enroll(page,drive.origin);
    const other=await context.newPage();
    await openSetup(other,drive.origin);
    const menu=other.getByRole("button",{name:"Account menu for "+provider.email});
    await menu.click();
    await expect(other.getByText("Signing out locks all 2 tabs for this account.")).toBeVisible();
    await other.keyboard.press("Escape");
    await add(page,"Outline.txt","Ideas to discuss");
    await expect(open(other,"Outline.txt")).toBeVisible();
    await sync(other);
    await other.reload();
    await expect(open(other,"Outline.txt")).toBeVisible();
    expect(provider.exchanges).toBe(1);
    await menu.click();
    await other.getByRole("menuitem",{name:"Sign out",exact:true}).click();
    await expect(authButton(page)).toBeVisible();
    await expect(authButton(other)).toBeVisible();
    await other.reload();
    await expect(authButton(other)).toBeVisible();
    expect(provider.exchanges).toBe(1);
    await authButton(other).click();
    await expect(open(other,"Outline.txt")).toBeVisible();
    await expect(open(page,"Outline.txt")).toBeVisible();
    expect(provider.exchanges).toBe(2);
  } finally {await close();}
});

for (const [platform,id] of [["Mac","mac"], ["iOS","ios"]]) test("only an explicit native authorization can return to Drive for "+platform,async({page})=>{
  const {drive,provider,close}=await start({only:true,open:true});
  try {
    const base=drive.origin+"/drive/oidc/callback?";
    const link=page.getByRole("link",{name:"Open Drive for "+platform});
    const prefix="drive-"+id+"-v1.";
    for (const query of ["state=web&code=test","state="+prefix+"&code=test",
                         "state="+prefix+"test&code=a&code=b","state="+prefix+"test&code=a&iss=wrong"]) {
      await page.goto(base+query);
      await expect(page.getByRole("alert")).toContainText("expired");
      await expect(link).toHaveCount(0);
    }
    for (const query of ["state=web&error=access_denied","state="+prefix+"&error=access_denied",
                         "state="+prefix+"test&error=access_denied&code=a","state="+prefix+"test&error=access_denied&iss=wrong"]) {
      await page.goto(base+query);
      await expect(page.getByRole("alert")).toBeVisible();
      await expect(heading(page,"Sign-in wasn’t completed")).toHaveCount(0);
    }
    await page.goto(base+"error=access_denied&error_description=untrusted&state="+prefix+"test&iss="+encodeURIComponent(provider.issuer));
    await expect(heading(page,"Sign-in wasn’t completed")).toBeVisible();
    await expect(page.getByText("try again in Drive for "+platform)).toBeVisible();
    await expect(page.getByText(/untrusted|same tab/)).toHaveCount(0);
    await expect(link).toHaveCount(0);
    expect(new URL(page.url()).search).toBe("");
    await button(page,"Sign in here instead").click();
    await expect(authButton(page)).toBeVisible();
    await page.goto(base+"state="+prefix+"test&code=first%2Bsecond&target=untrusted");
    await expect(link).toHaveAttribute("href","org.fsync.drive."+id+"://login/callback?state="+prefix+"test&code=first%2Bsecond");
    expect(new URL(page.url()).search).toBe("");
    await button(page,"Sign in here instead").click();
    await expect(authButton(page)).toBeVisible();
    expect(provider.exchanges).toBe(0);
  } finally { await close(); }
});

test("public OIDC clients can require provider login, cancel and recover from state loss",async({page,request,browser})=>{
  const operator=randomBytes(32).toString("hex");
  const {drive,provider,close}=await start({only:true,public:true,open:true,operator});
  try{
    expect((await request.post(drive.origin+"/drive/login",{data:{username:"alex",credential:"a".repeat(64)}})).status()).toBe(403);
    await openSetup(page,drive.origin);
    await expect(authButton(page)).toBeVisible();
    await expect(field(page,"Username")).toHaveCount(0);
    await screenshot(page,"oidc-default");
    await expect(button(page,"Use a setup link")).toHaveCount(0);
    provider.deny=true;
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("cancelled");
    provider.deny=false;
    provider.dropState=true;
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("doesn’t match");
    provider.dropState=false;
    provider.verified=false;
    await enroll(page,drive.origin);
    const menu = page.getByRole("button",{name:"Account menu for "+provider.email});
    await menu.click();
    await expect(page.getByText("Unverified email",{exact:true})).toBeVisible();
    await expect(page.getByText(provider.email,{exact:true})).toBeVisible();
    await screenshot(page,"oidc-display");
    await page.reload();
    await menu.click();
    await expect(page.getByText("Unverified email",{exact:true})).toBeVisible();
    expect(provider.exchanges).toBe(1);

    const admin=await browser.newPage();
    await openAdmin(admin,drive.origin);
    await field(admin,"Administrator key").fill(operator);
    await button(admin,"Sign in to admin").click();
    await admin.getByRole("navigation",{name:"Administration"}).getByRole("link",{name:"Users"}).click();
    await admin.getByRole("link",{name:"Details for "+provider.email}).click();
    await expect(admin.getByText(/Unverified email/)).toBeVisible();
    await screenshot(admin,"oidc-account");
    await expect(page.locator("#sync-status")).toHaveText("Synced");
    await page.getByRole("menuitem",{name:"Sign out",exact:true}).click();
    provider.verified=true;
    await authButton(page).click();
    await menu.click();
    await expect(page.getByText("Unverified email",{exact:true})).toHaveCount(0);
    await button(admin,"Refresh data").click();
    await expect(admin.getByText(/Unverified email/)).toHaveCount(0);
    await expect(heading(admin,provider.email)).toBeVisible();
    await admin.close();
  }finally{await close();}
});

test("a brief outage on return from the provider doesn’t discard the sign-in",async({page,context})=>{
  const {drive,provider,close}=await start();
  let failures=0;
  await context.route("**/v1/identity/config",async route=>{
    if (failures && new URL(route.request().headers().referer ?? drive.origin).origin===drive.origin) {
      failures--;
      return route.fulfill({status:503,contentType:"text/plain",body:failures?"":"  \n"});
    }
    await route.continue();
  });
  try {
    // A first-time user keeps the setup link that started this sign-in.
    await openSetup(page,drive.setup);
    await expect(authButton(page)).toBeEnabled();
    failures=2;
    await authButton(page).click();
    await expect(heading(page,"Drive is unavailable")).toBeVisible();
    await expect(button(page,"Cancel sign-in")).toHaveCount(0);
    await button(page,"Try again").click();
    await expect(page.getByRole("alert")).toContainText("unavailable");
    expect(provider.exchanges).toBe(0);
    await button(page,"Try again").click();
    await finishSetup(page);
    expect([provider.authorizations,provider.exchanges]).toEqual([1,1]);
    await sync(page);
    await signOut(page);

    // Signing in for an invitation uses a separate window.
    const invitation=drive.origin+"/join/test#key";
    await page.goto(invitation);
    const separate=async()=>{
      await expect(authButton(page)).toBeEnabled();
      failures=1;
      const [popup]=await Promise.all([page.waitForEvent("popup"),authButton(page).click()]);
      await expect(heading(popup,"Drive is unavailable")).toBeVisible();
      await expect(button(popup,"Cancel sign-in")).toBeVisible();
      await expect(heading(page,"Continue signing in")).toBeVisible();
      return popup;
    };
    // Firefox can close the popup before Playwright acknowledges the click.
    // Require the close and check the result in the original tab.
    const finishPopup=async(label:string)=>{
      const popup=await separate();
      const closing=popup.waitForEvent("close");
      await Promise.race([closing,button(popup,label).click()]);
      await closing;
    };
    await finishPopup("Cancel sign-in");
    await expect(page.getByRole("alert")).toHaveText("Sign-in was cancelled. Try again.");
    const closed=await separate();
    // A browser close can discard the last pagehide message. Deliberately
    // suppress it so a working window-lifetime check is required.
    await closed.evaluate(()=>window.addEventListener("pagehide",e=>e.stopImmediatePropagation(),true));
    await closed.close({runBeforeUnload:true});
    await expect(page.getByRole("alert")).toContainText("cancelled");
    const lost=await separate();
    await lost.close();
    await expect(page.getByRole("alert")).toContainText("cancelled");
    expect(provider.exchanges).toBe(1);
    await finishPopup("Try again");
    await expect(heading(page,"Continue signing in")).toHaveCount(0);
    await expect.poll(()=>provider.exchanges).toBe(2);
    // The placeholder link raises its own alert once Drive opens it.
    // Confirm the handoff before checking for any remaining sign-in error.
    await expect(heading(page,"Open an invitation")).toBeVisible();
    await expect(field(page,"Invitation link")).toHaveValue(invitation);
    await button(page,"Close").click();
    await expect(page.getByRole("alert")).toHaveCount(0);
  } finally {await close();}
});

test("a grant from a cancelled sign-in window is revoked",async({page,context,request})=>{
  const {drive,provider,close}=await start({open:true});
  try {
    let release!:()=>void;
    const held=new Promise<void>(done=>{release=done;});
    let issued="";
    await context.route("**/v1/identity/oidc/finish",async route=>{
      const response=await route.fetch();
      issued=(await response.json()).token;
      await held;
      await route.fulfill({response});
    });
    const lookup=async()=>(await request.post(drive.origin+"/v1/recovery/master-blob",{data:{id_token:issued}})).status();
    await page.goto(drive.origin+"/join/test#key");
    const [popup]=await Promise.all([page.waitForEvent("popup"),authButton(page).click()]);
    await expect.poll(()=>issued.length).toBe(64);
    expect(await lookup()).not.toBe(401);
    await button(page,"Cancel").click();
    await expect(page.getByRole("alert")).toContainText("cancelled");
    const revoked=page.waitForResponse(r=>r.url().endsWith("/v1/identity/logout"));
    release();
    expect((await revoked).status()).toBe(204);
    expect(await lookup()).toBe(401);
    if (!popup.isClosed()) await popup.close();
    await expect(authButton(page)).toBeEnabled();
    expect(provider.exchanges).toBe(1);
  } finally {await close();}
});

test("another attempt after a refused account asks the provider for a new sign-in",async({page})=>{
  const {drive,provider,close}=await start();
  const prompt=()=>provider.lastAuthorization!.get("prompt");
  try {
    await openSetup(page,drive.origin);
    for (const expected of [null,"login"]) {
      await authButton(page).click();
      await expect(page.getByRole("alert")).toContainText("setup link");
      expect(prompt()).toBe(expected);
    }
    // Cancelling the new sign-in must not bring the refused account back.
    provider.deny=true;
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("cancelled");
    provider.deny=false;
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("setup link");
    expect(prompt()).toBe("login");
    // The same account can continue once it has a link.
    await button(page,"Use a setup link").click();
    await field(page,"Setup link").fill(drive.setup);
    await button(page,"Continue").click();
    await authButton(page).click();
    await finishSetup(page);
    expect(prompt()).toBe(null);
    await sync(page);
    await signOut(page);
    // A cancelled sign-in doesn't need another account.
    provider.deny=true;
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("cancelled");
    provider.deny=false;
    provider.subject="someone-else";
    await page.goto(drive.origin+"/join/test#key");
    for (const expected of [null,"login"]) {
      await authButton(page).click();
      await expect(page.getByRole("alert")).toContainText("setup link");
      expect(prompt()).toBe(expected);
    }
  } finally {await close();}
});

test("another account can be chosen while the Sync API is older than the page",async({page})=>{
  const {drive,provider,close}=await start();
  const starts:object[]=[];
  try {
    await page.context().route("**/v1/identity/oidc/start",async route=>{
      const body=route.request().postDataJSON();
      starts.push(body);
      if (!("fresh" in body)) return route.continue();
      await route.fulfill({status:422,contentType:"text/plain; charset=utf-8",
        body:"Failed to deserialize the JSON body into the target type: unknown field `fresh`"});
    });
    // Once by redirect and once through the separate sign-in window.
    for (const path of ["/","/join/test#key"]) {
      await page.goto(drive.origin+path);
      for (const expected of [null,"login"]) {
        await authButton(page).click();
        await expect(page.getByRole("alert")).toContainText("setup link");
        expect(provider.lastAuthorization!.getAll("prompt")).toEqual(expected?[expected]:[]);
      }
    }
    expect(starts).toEqual([{},{fresh:true},{},{},{fresh:true},{}]);
    expect(provider.exchanges).toBe(4);
  } finally {await close();}
});

test("a reload waits briefly for the previous writer without starting a second one",async({page,context})=>{
  const {drive,provider,close}=await start({only:true,open:true});
  try {
    // Use a dedicated worker so reload always transfers the writer lock.
    await inspectWorker(page);
    await enroll(page,drive.origin);
    const menu=button(page,"Account menu for "+provider.email);
    await expect(menu).toBeVisible();
    for(const release of [true,false]) {
      // Queue behind the current writer and hold the lock across navigation.
      // A blank page stands in for a worker that's still shutting down.
      const previous=await context.newPage();
      try {
        await previous.route(drive.origin+"/hold",route=>route.fulfill({contentType:"text/html",body:"<!doctype html>"}));
        await previous.goto(drive.origin+"/hold");
        await previous.evaluate(async()=>{
          const {held}=await navigator.locks.query();
          const name=held?.find(lock=>lock.name?.startsWith("drive-v1-"))?.name;
          if(!name) throw new Error("Missing writer lock");
          void navigator.locks.request(name,()=>{
            document.title="Holding";
            return new Promise<void>(()=>{});
          });
        });
        const queued=()=>previous.evaluate(async()=>{
          const {pending}=await navigator.locks.query();
          return pending?.some(lock=>lock.name?.startsWith("drive-v1-"));
        });
        await expect.poll(queued).toBe(true);
        await page.reload();
        await expect(previous).toHaveTitle("Holding");
        if(release) {
          await expect.poll(queued,{intervals:[25,50,100]}).toBe(true);
        } else {
          await expect(page.getByText(/Sign in to reopen/)).toBeVisible();
          expect(await queued()).toBe(false);
        }
      } finally {await previous.close();}
      if(release) await expect(menu).toBeVisible();
      else await expect(menu).toHaveCount(0);
      expect(provider.exchanges).toBe(1);
    }
  } finally {await close();}
});

test("a signed-in device can renew with its provider without losing an open edit",async({page,context})=>{
  const {drive,provider,close}=await start({open:true});
  try {
    await inspectWorker(page);
    await enroll(page,drive.origin);
    await add(page,"Draft.txt","First line");
    await sync(page);
    await open(page,"Draft.txt").click();
    await button(page,"Edit").click();
    const draft="This stays in the editor during sign-in.";
    await field(page,"Contents").fill(draft);
    let stage="signed";
    await context.route("**/v1/**",async route=>{
      const req=route.request();
      if (stage==="signed" && req.headers()["fsync-mac"]) {
        stage="session";
        return route.fulfill({status:401,body:""});
      }
      if (stage==="session" && req.method()==="POST" && new URL(req.url()).pathname==="/v1/sessions") {
        stage="done";
        return route.fulfill({status:401,json:{type:"urn:fsync:error:signin_required",title:"Sign in required",status:401,code:"signin_required"}});
      }
      await route.continue();
    });
    await page.evaluate(()=>window.dispatchEvent(new Event("online")));
    const modal=page.getByRole("dialog",{name:"Reconnect to Drive"});
    await expect(modal).toBeVisible();
    await screenshot(page,"oidc-reconnect");
    const original=provider.subject;
    provider.subject="different";
    await authButton(page).click();
    await expect(modal.getByRole("alert")).toContainText("same account");
    expect(provider.lastAuthorization!.has("prompt")).toBe(false);
    provider.subject=original;
    await authButton(page).click();
    await expect(modal).toHaveCount(0);
    expect(provider.lastAuthorization!.get("prompt")).toBe("login");
    await expect(field(page,"Contents")).toHaveValue(draft);
    await button(page,"Save version").click();
    await expect(dialog(page)).toHaveCount(0);
    await sync(page);
    await open(page,"Draft.txt").click();
    await expect(dialog(page)).toContainText(draft);
    expect(provider.exchanges).toBe(3);
  }finally {await close();}
});

test("a display-only OIDC address cannot accept an email invitation",async ({page,browser})=>{
  const {drive,provider,close}=await start({open:true});
  const guest=await browser.newPage();
  try {
    await register(page,drive.setup,"jordan");
    provider.verified=false;
    await inspectWorker(guest);
    await enroll(guest,drive.origin);
    // The new account's root can still be pending when Upload is enabled.
    // Wait for it so sign-out doesn't ask to leave with unsent changes.
    await sync(guest);
    await signOut(guest);
    await add(page,"Private.txt","Still private");
    await action(page,"Private.txt","Share");
    await field(page,"Username or email").fill(provider.email);
    await button(page,"Create invitation").click();
    await guest.goto(await field(page,"Private invitation").inputValue());
    await authButton(guest).click();
    // An outage has nothing to do with the address. Name the real problem.
    await guest.route("**/v1/me/invites*",route=>route.abort());
    await button(guest,"Accept invitation").click();
    await expect(dialog(guest).getByRole("alert")).toContainText("Could not reach the drive");
    await guest.unroute("**/v1/me/invites*");
    await button(guest,"Accept invitation").click();
    await expect(dialog(guest).getByRole("alert")).toContainText("Verify your email in Northwind");
    await expect(open(guest,"Private.txt")).toHaveCount(0);
  } finally {await guest.close();await close();}
});

test("a verified OIDC email can accept an encrypted invitation from a local account",async({page,browser})=>{
  const {drive,provider,close}=await start({open:true});
  const guest=await browser.newPage();
  try {
    await register(page,drive.setup,"jordan");
    await enroll(guest,drive.origin);
    await sync(guest);
    await signOut(guest);
    await add(page,"Team plan.txt","Walk at noon.");
    await action(page,"Team plan.txt","Share");
    await field(page,"Username or email").fill(provider.email);
    await button(page,"Create invitation").click();
    const invitation=await field(page,"Private invitation").inputValue();
    await button(page,"Manage access").click();
    await guest.goto(invitation);
    await authButton(guest).click();
    await button(guest,"Accept invitation").click();
    const id=await dialog(guest).locator("code").innerText();
    await button(guest,"Done").click();
    await button(page,"Refresh access").click();
    await button(page,"Review request").click();
    await expect(dialog(page).locator("code").first()).toHaveText(id);
    await button(page,"Grant access").click();
    await expect(field(page,"Member permission")).toBeVisible();
    await button(page,"Close").click();
    await sync(page);
    await sync(guest);
    await button(guest,"Shared").click();
    await expect(open(guest,"Team plan.txt")).toBeVisible();
    await open(guest,"Team plan.txt").click();
    await expect(dialog(guest)).toContainText("Walk at noon.");
  } finally {await guest.close();await close();}
});

test("only listed native Sync clients can use an enrolled OIDC identity on the protocol API",async({page,request})=>{
  const {drive,provider,close}=await start({apps:"org.example.trails, org.example.books"});
  try {
    const discovery=await (await request.get(drive.origin+"/.well-known/fsync.json")).json();
    expect(discovery.issuers).toEqual([provider.issuer]);
    const lookup=async(token:string)=>(await request.post(drive.origin+"/v1/recovery/master-blob",{data:{id_token:token}})).status();
    const app="org.example.trails";
    // An allowed client cannot bypass the server's registration policy.
    expect(await lookup(provider.appToken(app))).toBe(401);
    await enroll(page,drive.setup);
    expect(await lookup(provider.appToken("unlisted"))).toBe(401);
    expect(await lookup(provider.appToken(provider.id))).toBe(401);
    expect(await lookup(provider.appToken(app,{azp:"unlisted"}))).toBe(401);
    expect(await lookup(provider.appToken(app,{sub:"different-user"}))).toBe(401);
    expect(await lookup(provider.appToken(app,{nbf:Math.floor(Date.now()/1000)+600}))).toBe(401);
    expect(await lookup(provider.appToken(app))).toBe(200);
    expect(await lookup(provider.appToken("org.example.books"))).toBe(200);
  } finally {await close();}
});

test("untrusted discovery metadata is rejected without breaking local login",async({page,request})=>{
  const {drive,provider,close}=await start();
  try {
    const attempt=()=>request.post(drive.origin+"/drive/oidc/start",{data:{}});
    provider.discovery={issuer:provider.issuer+"-unexpected"};
    expect((await attempt()).status()).toBe(503);
    provider.discovery={authorization_endpoint:"http://id.example.org/sign-in"};
    expect((await attempt()).status()).toBe(503);
    provider.discovery={token_endpoint:"http://id.example.org/token"};
    expect((await attempt()).status()).toBe(503);
    provider.discovery={jwks_uri:"http://id.example.org/keys"};
    expect((await attempt()).status()).toBe(503);
    await register(page,drive.setup,"alex");
    expect(provider.exchanges).toBe(0);
  } finally { await close(); }
});

test("two native OIDC apps pair with Drive and appear under one user in Sync admin",async({page,browser,request})=>{
  test.skip(!process.env.DRIVE_NATIVE_BIN,"requires fsync with the oidc feature");
  const operator=randomBytes(32).toString("hex");
  const {drive,provider,close}=await start({operator,apps:"trails-cli,books-cli",database:process.env.DRIVE_TEST_NATIVE_URL_FILE});
  const dir=mkdtempSync(join(tmpdir(),"sync-native-"));
  const admin=await browser.newPage();
  try {
    await enroll(page,drive.setup);
    await add(page,"Private.txt","Visible to Drive");
    await sync(page);
    const base={dir,origin:drive.origin,issuer:provider.issuer};
    for (const label of ["Trails","Books"]) {
      const client=label.toLowerCase()+"-cli";
      const namespace="org.example."+label.toLowerCase();
      const app={...base,label,client,namespace};
      // Trails asks for an account key. Choose a separate key instead.
      // Books only asks for an independent key in the first place.
      const cli=nativeApp(app,"enroll",...(label==="Books"?["--own-key"]:[]));
      try {
        const login=await cli.login();
        const auth=await request.get(login,{maxRedirects:0});
        expect(auth.status()).toBe(302);
        const url=new URL(auth.headers().location);
        expect(url.pathname).toBe("/fsync/oidc/callback");
        expect(url.hostname).toBe("127.0.0.1");
        for (const key of ["iss","state","code"]) {
          const invalid=new URL(url);
          invalid.searchParams.append(key,"duplicate");
          expect((await request.get(invalid.href)).status()).toBe(400);
        }
        for (const key of ["iss","state"]) {
          const invalid=new URL(url);
          invalid.searchParams.set(key,"mismatch");
          expect((await request.get(invalid.href)).status()).toBe(400);
        }
        const response=await request.get(url.href);
        expect(response.status()).toBe(200);
        expect(response.headers()["cache-control"]).toBe("no-store");
        expect((await response.text()).includes(url.searchParams.get("code")!)).toBe(false);
        const values=await cli.pairing();
        await button(page,"Devices").click();
        const prompt=page.getByRole("region",{name:"Pairing request"});
        await expect(prompt).toContainText(namespace);
        await expect(prompt).toContainText(client);
        const received=await prompt.locator(".pair-values strong").allInnerTexts();
        expect(values.length===2 && values.every((v,i)=>v.length>0 && v===received[i])).toBe(true);
        const approve=button(page,"Approve device");
        const match=field(page,"Both values match my other device");
        const choice=page.getByRole("combobox",{name:"App access"});
        if (label==="Trails") {
          await expect(choice).toHaveValue("own");
          await choice.selectOption("primary");
          await match.check();
          await expect(approve).toBeDisabled();
          await field(page,"Give this app my primary key").check();
          await expect(approve).toBeEnabled();
          await choice.selectOption("own");
          await expect(match).not.toBeChecked();
        } else await expect(choice).toHaveCount(0);
        await expect(approve).toBeDisabled();
        await match.check();
        await approve.click();
        await expect(prompt).toHaveCount(0);
        // The binary output includes the private comparison values.
        expect((await cli.finish()).includes("approved (own data")).toBe(true);
        await expect(dialog(page)).toContainText(client);
        await button(page,"Close").click();
      } finally {await cli.stop();}
      const bytes=randomBytes(label==="Trails"?48000:32000);
      writeFileSync(join(dir,"input"),bytes);
      await nativeApp(app,"put","input","/sample.bin").finish();
      await nativeApp(app,"get","/sample.bin",client+".bin").finish();
      expect(bytes.equals(readFileSync(join(dir,client+".bin")))).toBe(true);
      expect(await nativeApp(app,"ls").finish()).toContain("sample.bin");
    }
    // The two apps have separate keys, namespaces and stores. Reopening
    // the CLI uses a device proof without another issuer interaction.
    expect(provider.exchanges).toBe(3);
    await expect(open(page,"Private.txt")).toBeVisible();
    await expect(open(page,"sample.bin")).toHaveCount(0);
    await openAdmin(admin,drive.origin);
    await field(admin,"Administrator key").fill(operator);
    await button(admin,"Sign in to admin").click();
    await admin.getByRole("navigation",{name:"Administration"}).getByRole("link",{name:"Users"}).click();
    await admin.getByRole("link",{name:"Details for "+provider.email}).click();
    const spaces=admin.getByRole("table",{name:"Account namespaces"});
    await expect(spaces.locator("tbody tr")).toHaveCount(3);
    for (const ns of ["org.fsync.drive","org.example.trails","org.example.books"]) {
      await expect(spaces.getByRole("link",{name:ns,exact:true})).toBeVisible();
    }
    await screenshot(admin,"admin-native-apps",spaces);
    await spaces.getByRole("link",{name:"org.example.books"}).click();
    await expect(admin.getByRole("table",{name:"Users"})).toContainText(provider.email);

    // The operator can invalidate the device-only sign-in window. The app
    // now needs fresh provider authentication without a new pairing.
    await admin.getByRole("link",{name:"Details for "+provider.email}).click();
    await button(admin,"End sessions").click();
    await dialog(admin).getByRole("button",{name:"End sessions",exact:true}).click();
    await expect(heading(admin,"Active sessions").locator("..")).toContainText("0");
    // The issuer expresses iat in whole seconds. Do not let the new
    // grant predate the operator's millisecond cutoff.
    const ended=Math.floor(Date.now()/1000);
    await expect.poll(()=>Math.floor(Date.now()/1000)).toBeGreaterThan(ended);
    const cli=nativeApp({...base,client:"books-cli",namespace:"org.example.books",label:"Books"},"ls");
    try {
      const url=await cli.login();
      expect(new URL(url).searchParams.get("prompt")).toBe("login");
      expect((await request.get(url)).status()).toBe(200);
      expect((await cli.finish()).includes("sample.bin")).toBe(true);
      expect(provider.exchanges).toBe(4);
    } finally {await cli.stop();}
  } finally {
    await admin.close();
    await close();
    rmSync(dir,{recursive:true,force:true});
  }
});

test("the native login rejects a denied request and invalid provider responses before pairing",async({page,request})=>{
  test.skip(!process.env.DRIVE_NATIVE_BIN,"requires fsync with the oidc feature");
  const {drive,provider,close}=await start({apps:"trails-cli"});
  const dir=mkdtempSync(join(tmpdir(),"sync-native-reject-"));
  try {
    await enroll(page,drive.setup);
    const app={dir,origin:drive.origin,issuer:provider.issuer,client:"trails-cli",namespace:"org.example.trails",label:"Trails"};
    for (const override of [
      {nonce:"mismatch"}, {at_hash:"mismatch"}, {azp:"other-app"}, {aud:"other-app"},
      {nbf:Math.floor(Date.now()/1000)+600}, {exp:Math.floor(Date.now()/1000)-600}, {}, null,
    ]) {
      provider.deny=override===null;
      provider.badSignature=!!override && !Object.keys(override).length;
      provider.override=override??{};
      const cli=nativeApp(app,"enroll","--own-key");
      try {
        const url=await cli.login();
        expect((await request.get(url)).status()).toBe(200);
        const failure=await cli.finish(false);
        expect(failure.includes(provider.deny?"cancelled":"Could not verify")).toBe(true);
        expect(failure.includes(provider.secret)||failure.includes("eyJ")).toBe(false);
      } finally {await cli.stop();}
    }
    await button(page,"Devices").click();
    await expect(dialog(page)).toContainText("Sign in on another device");
    await expect(dialog(page).locator(".pair-values")).toHaveCount(0);
  } finally {
    await close();
    rmSync(dir,{recursive:true,force:true});
  }
});

test("an OIDC device resumes a sealed offline upload after a browser process restart",async({playwright,browserName,browser},info)=>{
  const {drive,provider,close}=await start({only:true,open:true});
  const directory=mkdtempSync(join(tmpdir(),"drive-restart-"));
  const {launchOptions,viewport}=info.project.use;
  let context:BrowserContext|undefined;
  const launch=async()=>{
    context=await playwright[browserName].launchPersistentContext(directory,{...launchOptions,viewport});
    return context.pages()[0] ?? await context.newPage();
  };
  try {
    const file="Journey.bin";
    const original=randomBytes(12*1024*1024+13);
    const first=await launch();
    await enroll(first,drive.origin);
    const before=await protection(first);
    expect(before).toMatchObject({mode:"automatic",key:false});
    await sync(first);
    await drive.stop();
    await add(first,file,original,"application/octet-stream");
    await first.context().close();
    context=undefined;

    // A full process restart needs a new provider grant. The existing
    // browser profile can unlock the device without another password.
    await drive.start(false);
    const second=await launch();
    await openSetup(second,drive.origin);
    await authButton(second).click();
    await expect(open(second,file)).toBeVisible();
    expect(await protection(second)).toEqual(before);
    expect(provider.exchanges).toBe(2);
    await sync(second);
    const link=await createLink(second,file);
    const guest=await browser.newPage();
    try {
      await openLink(guest,link);
      const saved=await bytes(guest,()=>button(guest,"Download").click());
      expect(saved.data.equals(original)).toBe(true);
    } finally {await guest.close();}
  } finally {
    try {await context?.close();}
    finally {
      rmSync(directory,{recursive:true,force:true,maxRetries:3});
      await close();
    }
  }
});

test("Use another account asks the provider again in both entry points, even after going back",async({page,context})=>{
  const {drive,provider,close}=await start({only:true,open:true});
  try {
    const first=provider.email;
    await enroll(page,drive.origin);
    expect(provider.lastAuthorization!.has("prompt")).toBe(false);
    const menu=page.getByRole("button",{name:"Account menu for "+first});
    await menu.click();
    const opening=context.waitForEvent("page");
    await page.getByRole("menuitem",{name:"Use another account"}).click();
    const second=await opening;
    provider.subject="second";
    provider.email="second@example.org";
    await second.getByRole("checkbox",{name:/Require a browser password/}).check();
    await authButton(second).click();
    await expect(heading(second,"Protect this browser")).toBeVisible();
    expect(provider.lastAuthorization!.getAll("prompt")).toEqual(["login"]);
    await button(second,"Back to sign in").click();
    await authButton(second).click();
    await finishSetup(second);
    expect(provider.lastAuthorization!.getAll("prompt")).toEqual(["login"]);
    await expect(second.getByRole("button",{name:"Account menu for "+provider.email})).toBeVisible();

    const third=await context.newPage();
    await openSetup(third,drive.origin);
    await expect(heading(third,"Choose a drive")).toBeVisible();
    await button(third,"Use another account").click();
    provider.subject="third";
    provider.email="third@example.org";
    await authButton(third).click();
    await finishSetup(third);
    expect(provider.lastAuthorization!.getAll("prompt")).toEqual(["login"]);
    const current=third.getByRole("button",{name:"Account menu for "+provider.email});
    await expect(current).toBeVisible();
    await expect(menu).toBeVisible();

    // Setup can still be publishing the new home. Signing out then asks
    // about unsynced changes before it can return to the provider.
    await expect(third.locator("#sync-status")).toHaveText("Synced");
    // A successful switch consumes the explicit choice, even without a reload.
    await current.click();
    await third.getByRole("menuitem",{name:"Sign out",exact:true}).click();
    await authButton(third).click();
    await expect(current).toBeVisible();
    expect(provider.lastAuthorization!.has("prompt")).toBe(false);
  } finally {await close();}
});

test("a canceled account switch still asks for a choice after pasting a setup link",async({page,context})=>{
  const {drive,provider,close}=await start();
  try {
    await page.goto(drive.origin+"/?signin");
    provider.deny=true;
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("cancelled");
    expect(provider.lastAuthorization!.getAll("prompt")).toEqual(["login"]);
    provider.deny=false;
    provider.subject="new-account";
    await button(page,"Use a setup link").click();
    await field(page,"Setup link").fill(drive.setup);
    await button(page,"Continue").click();
    await authButton(page).click();
    await finishSetup(page);
    expect(provider.lastAuthorization!.getAll("prompt")).toEqual(["login"]);

    // Sign out of both tabs. A fresh sign-in on the other tab can now
    // reopen the same account here, without another provider round trip.
    const other=await context.newPage();
    await openSetup(other,drive.origin);
    const menu=(tab:Page)=>tab.getByRole("button",{name:"Account menu for "+provider.email});
    await expect(menu(other)).toBeVisible();
    await expect(page.locator("#sync-status")).toHaveText("Synced");
    await signOut(page);
    await expect(authButton(other)).toBeVisible();
    const exchanges=provider.exchanges;
    await authButton(other).click();
    await expect(menu(other)).toBeVisible();
    await expect(menu(page)).toBeVisible();
    expect(provider.exchanges).toBe(exchanges+1);
  } finally {await close();}
});
