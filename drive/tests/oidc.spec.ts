import { randomBytes, randomUUID } from "node:crypto";
import type { APIRequestContext, Page } from "@playwright/test";
import { action, add, button, dialog, field, heading, open, screenshot, signOut, sync } from "./actions";
import { diagnose, expect, finishSetup, Instance, register, test } from "./fixtures";
import { Provider } from "./oidc-provider";

const phrase=randomUUID();
const authButton=(page:Page)=>button(page,"Continue with Northwind");

async function start(options:{public?:boolean;open?:boolean;only?:boolean;postgres?:boolean;apps?:string}={}) {
  const drive=new Instance();
  const provider=new Provider();
  try {
    await provider.start();
    provider.confidential=!options.public;
    provider.configure(drive);
    if (options.apps) drive.environment.FSYNC_OIDC_SYNC_CLIENT_IDS=options.apps;
    if (options.open) drive.environment.FSYNC_OIDC_REGISTRATION="open";
    if (options.only) drive.environment.FSYNC_LOCAL_LOGIN="false";
    if (options.postgres && process.env.DRIVE_TEST_OIDC_URL_FILE) {
      drive.environment.FSYNC_DATABASE_URL_FILE=process.env.DRIVE_TEST_OIDC_URL_FILE;
    }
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
  await page.goto(url);
  await authButton(page).click();
  await choosePassword(page);
  return finishSetup(page);
}

async function authorize(request:APIRequestContext,drive:Instance) {
  const begin=await request.post(drive.origin+"/drive/oidc/start",{data:{}});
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

test("OIDC enrollment, browser unlock, email change and new-device recovery survive restart",async({page,browser,context})=>{
  const {drive,provider,close}=await start({postgres:true});
  diagnose(page);
  let leaked=false;
  context.on("request",r=>{ if([r.postData()??"",r.url()].some(t=>t.includes(phrase)||t.includes(provider.secret))) leaked=true; });
  try{
    await page.goto(drive.origin);
    await expect(authButton(page)).toBeVisible();
    await screenshot(page,"oidc-login");
    await authButton(page).click();
    await expect(page.getByRole("alert")).toContainText("setup link");
    await page.goto(drive.setup);
    await authButton(page).click();
    await expect(heading(page,"Protect this browser")).toBeVisible();
    await screenshot(page,"oidc-protect");
    await choosePassword(page);
    const recovery=await finishSetup(page);
    await add(page,"Field notes.md","The north trail reopens tomorrow.");
    await sync(page);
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
    await second.goto(drive.origin);
    await authButton(second).click();
    await choosePassword(second);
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

test("public OIDC clients can require provider login, cancel and recover from state loss",async({page,request})=>{
  const {drive,provider,close}=await start({only:true,public:true,open:true});
  try{
    expect((await request.post(drive.origin+"/drive/login",{data:{username:"alex",credential:"a".repeat(64)}})).status()).toBe(403);
    await page.goto(drive.origin);
    await expect(authButton(page)).toBeVisible();
    await expect(field(page,"Username")).toHaveCount(0);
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
    await expect(page.getByRole("button",{name:/Account menu for SSO /})).toBeVisible();
    await expect(page.getByText(provider.email)).toHaveCount(0);
    expect(provider.exchanges).toBe(1);
  }finally{await close();}
});

test("a signed-in device can renew with its provider without losing an open edit",async({page,context})=>{
  const {drive,provider,close}=await start({open:true});
  try {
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
    provider.subject=original;
    await authButton(page).click();
    await expect(modal).toHaveCount(0);
    await expect(field(page,"Contents")).toHaveValue(draft);
    await button(page,"Save version").click();
    await expect(dialog(page)).toHaveCount(0);
    await sync(page);
    await open(page,"Draft.txt").click();
    await expect(dialog(page)).toContainText(draft);
    expect(provider.exchanges).toBe(3);
  }finally {await close();}
});

test("a verified OIDC email can accept an encrypted invitation from a local account",async({page,browser})=>{
  const {drive,provider,close}=await start({open:true});
  const guest=await browser.newPage();
  try {
    await register(page,drive.setup,"jordan");
    await enroll(guest,drive.origin);
    await signOut(guest);
    await add(page,"Team plan.txt","Walk at noon.");
    await action(page,"Team plan.txt","Share");
    await field(page,"Username or email").fill(provider.email);
    await button(page,"Create invitation").click();
    const invitation=await field(page,"Private invitation").inputValue();
    await button(page,"Manage access").click();
    await guest.goto(invitation);
    await authButton(guest).click();
    await field(guest,"Browser password").fill(phrase);
    await button(guest,"Unlock Drive").click();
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
