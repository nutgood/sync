import { randomBytes } from "node:crypto";
import { mkdirSync, mkdtempSync, readdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { APIRequestContext, Page } from "@playwright/test";
import { loopbackPorts } from "./ports";
import { credentials, diagnose, expect, inspectWorker, Instance, openAdmin, openSetup, register, test } from "./fixtures";
import { action, add, button, bytes, field, heading, newFolder, reloadDocument, screenshot, sync } from "./actions";
import type { Detail, StorageSample, Summary, UserPage } from "../src/admin/api";

const auth = (token:string) => ({Authorization:"Bearer "+token});
function instance() {
  const drive=new Instance();
  const key=randomBytes(32).toString("hex");
  const file=join(drive.data,"operator");
  writeFileSync(file,key+"\n",{mode:0o600});
  drive.environment={FSYNC_ADMIN_TOKEN_FILE:file};
  return {drive,key};
}

async function admin(page:Page,drive:Instance,key:string) {
  await openAdmin(page,drive.origin);
  await field(page,"Administrator key").fill(key);
  await button(page,"Sign in to admin").click();
  await expect(heading(page,"Overview")).toBeVisible();
}

async function session(request:APIRequestContext,drive:Instance,key:string) {
  const res=await request.post(drive.origin+"/admin/api/login",{headers:auth(key)});
  expect(res.status()).toBe(200);
  return (await res.json()).session as string;
}

test("admin is opt-in and the public probes expose no account data",async ({drive,request})=>{
  for (const path of ["/healthz","/readyz"]) {
    const res=await request.get(drive.origin+path,{headers:{Host:"kube-probe.local"}});
    expect(res.status()).toBe(200);
    expect(await res.text()).toBe("");
  }
  expect((await request.post(drive.origin+"/admin/api/login")).status()).toBe(404);
  expect((await request.get(drive.origin+"/admin/api/summary")).status()).toBe(404);
  expect((await request.get(drive.origin+"/admin/api/storage")).status()).toBe(404);
});

test("a combined server opens the console at its private hostname and links back to Drive",async({page,request})=>{
  const {drive,key}=instance();
  try {
    const [port]=await loopbackPorts(1);
    drive.origin="http://127.0.0.1:"+port;
    const host="http://localhost:"+port;
    drive.environment.FSYNC_ADMIN_PUBLIC_URL=host;
    await drive.start(true);
    expect((await request.get(drive.origin+"/admin/")).status()).toBe(403);
    expect((await request.get(host+"/link/test")).status()).toBe(403);
    await page.goto(host);
    await expect(page).toHaveURL(host+"/admin/");
    const link=page.getByRole("link",{name:"Open Drive"});
    await expect(link).toHaveAttribute("href",drive.origin);
    await field(page,"Administrator key").fill(key);
    await button(page,"Sign in to admin").click();
    await expect(heading(page,"Overview")).toBeVisible();
    await expect(link).toHaveAttribute("href",drive.origin);
    await button(page,"Sign out").click();
    await link.click();
    await expect(heading(page,"Sign in to Drive")).toBeVisible();
    await expect(page).toHaveURL(drive.origin+"/");
  } finally { await drive.cleanup(); }
});

test("a temporary failure after a reload keeps the operator signed in",async({page})=>{
  const {drive,key}=instance();
  try {
    await drive.start();
    await admin(page,drive,key);
    await page.goto(drive.origin+"/admin/#users");
    await expect(heading(page,"Users")).toBeVisible();
    const unavailable="The administration service is unavailable.";
    await page.route("**/admin/api/summary**",route=>route.fulfill({status:503,json:{error:unavailable}}));
    // The replacement ticket also survives another reload.
    for (let i=0;i<2;i++) {
      await reloadDocument(page);
      await expect(page.getByRole("alert")).toContainText(unavailable);
      await expect(button(page,"Sign out")).toBeVisible();
    }
    await expect(heading(page,"Users")).toHaveCount(0);
    await page.unroute("**/admin/api/summary**");
    await button(page,"Retry").click();
    await expect(heading(page,"Users")).toBeVisible();
    await expect(page.getByRole("alert")).toHaveCount(0);
    // Only the server's refusal ends the session.
    await drive.stop();
    await drive.start(false);
    await reloadDocument(page);
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    await expect(page.getByRole("alert")).toContainText("expired");
    await expect(heading(page,"Users")).toHaveCount(0);
  } finally { await drive.cleanup(); }
});

test("a fresh visit in the same tab leaves admin locked",async({page})=>{
  const {drive,key}=instance();
  try {
    await drive.start();
    await admin(page,drive,key);
    await page.goto(drive.origin+"/admin/?visit=new#users");
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    await reloadDocument(page);
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    await expect(heading(page,"Users")).toHaveCount(0);
  } finally { await drive.cleanup(); }
});

test("operator login is separate, short lived, origin pinned and revocable",async({request,page})=>{
  const {drive,key}=instance();
  try{
    await drive.start();
    const api=drive.origin+"/admin/api";
    for (const path of ["/summary","/storage","/replicas","/users","/invitations","/audit"]) {
      expect((await request.get(api+path)).status()).toBe(401);
      expect((await request.get(api+path,{headers:auth(key)})).status()).toBe(401);
    }
    expect((await request.post(api+"/login",{headers:auth(randomBytes(32).toString("hex"))})).status()).toBe(401);
    expect((await request.post(api+"/login",{headers:{...auth(key),Origin:"https://other.example"}})).status()).toBe(403);
    const token=await session(request,drive,key);
    const headers=auth(token);
    const res=await request.get(api+"/summary",{headers});
    expect(res.headers()["cache-control"]).toBe("no-store");
    const summary:Summary=await res.json();
    expect(summary.totals.people).toBe(0);
    expect(summary.host.backend).toBe("SQLite");
    expect(summary.host.cluster).toBe(false);
    const status=await request.get(api+"/replicas",{headers});
    expect(status.status()).toBe(200);
    const {nodes}=await status.json();
    expect(nodes).toHaveLength(1);
    expect(nodes[0]).toMatchObject({id:0,local:true,ageMs:0,sample:{database:null,connections:0,uploads:{bytes:0,active:0,capacity:2**31,waiting:0,draining:0,declined:0}}});
    expect(JSON.stringify(nodes)).not.toContain(drive.data);
    const storage=await request.get(api+"/storage",{headers});
    expect(storage.headers()["cache-control"]).toBe("no-store");
    const sample:StorageSample=await storage.json();
    expect(sample.database?.kind).toBe("sqlite");
    expect(sample.database?.kind==="sqlite" && sample.database.bytes).toBeGreaterThan(0);
    expect(sample.volume?.available).toBeGreaterThan(0);
    expect(sample.volume!.total).toBeGreaterThanOrEqual(sample.volume!.available);
    expect(JSON.stringify(sample).includes(drive.data)).toBe(false);
    await admin(page,drive,key);
    await page.getByRole("navigation").getByRole("link",{name:"Instance"}).click();
    await expect(page.getByText(/^SQLite 3\./)).toBeVisible();
    const activity=page.getByRole("region",{name:"Server activity"});
    await activity.locator("summary").click();
    await expect(activity.getByText("0 B / 2 GiB")).toBeVisible();
    const bar=page.getByRole("progressbar",{name:"Space available to Drive"});
    await expect(bar).toBeVisible();
    await page.route("**/admin/api/storage",route=>route.fulfill({json:{at:Date.now(),database:null,volume:sample.volume}}),{times:1});
    await button(page,"Refresh data").click();
    await expect(page.getByText(/Database details unavailable/)).toBeVisible();
    await expect(bar).toBeVisible();
    await page.route("**/admin/api/storage",route=>route.fulfill({status:503,json:{error:"Unavailable"}}),{times:1});
    await button(page,"Refresh data").click();
    await expect(page.getByText(/Volume details unavailable/)).toBeVisible();
    await expect(bar).toHaveCount(0);
    await button(page,"Refresh data").click();
    await expect(bar).toBeVisible();
    await expect(page.getByText(/^SQLite 3\./)).toBeVisible();
    const persisted=await page.evaluate(()=>JSON.stringify([localStorage,sessionStorage,document.cookie]));
    expect(persisted.includes(key)).toBe(false);
    await reloadDocument(page);
    await expect(heading(page,"Instance")).toBeVisible();
    await expect(bar).toBeVisible();
    await button(page,"Sign out").click();
    await reloadDocument(page);
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    expect((await request.delete(api+"/session",{headers})).status()).toBe(204);
    expect((await request.get(api+"/users",{headers})).status()).toBe(401);
    const another=await session(request,drive,key);
    await drive.stop();
    await drive.start(true);
    expect((await request.get(api+"/summary",{headers:auth(another)})).status()).toBe(401);
    expect([token,key,another].every(k=>!drive.diagnostics.includes(k))).toBe(true);
  }finally{await drive.cleanup();}
});

test("progress updates of a running move do not keep an unattended console signed in",async({page,browser,request})=>{
  const {drive,key}=instance();
  const owner=await browser.newPage();
  let release!:()=>void;
  const delayed=new Promise<void>(resolve=>{release=resolve;});
  try {
    await drive.start();
    await register(owner,drive.setup,"robin");
    await sync(owner);
    const headers=auth(await session(request,drive,key));
    const users:UserPage=await (await request.get(drive.origin+"/admin/api/users?kind=person",{headers})).json();
    const path="/admin/api/users/"+users.users[0].id+"/storage";
    expect((await request.get(drive.origin+path+"/progress")).status()).toBe(401);
    expect(await (await request.get(drive.origin+path+"/progress",{headers})).json())
      .toEqual(await (await request.get(drive.origin+path,{headers})).json());
    // Refresh data updates the account and the space list separately.
    // Hold the second account response until a later progress check.
    let details=0;
    await page.route(drive.origin+"/admin/api/users/"+users.users[0].id,async route=>{
      if(++details!==2) return route.continue();
      const response=await route.fetch();
      const json:Detail=await response.json();
      await delayed;
      json.user.name="Updated account";
      await route.fulfill({response,json});
    });
    let polls=0;
    let requests=0;
    // Keep the operation in progress for as long as the console watches it.
    await page.route(url=>url.pathname===path || url.pathname===path+"/progress",async route=>{
      const label=route.request().url().includes("/progress") ? "poll-"+(++polls) : "refresh-"+(++requests);
      const response=await route.fetch();
      if(response.status()===401) return route.fulfill({response});
      const json=await response.json();
      // The timer for the next poll starts after this response is shown.
      json.spaces[0].namespace=label;
      // An offline pool exposes a manual status check independent of the
      // in-flight account refresh.
      json.pools=[{name:"archive",medium:"local",available:false}];
      json.spaces[0].operation={revision:"a",stage:"copying",source:null,destination:null,reviewed_bytes:1,reviewed_objects:1,
        inherited_bytes:0,planned_bytes:1,copied_objects:0,copied_bytes:0,updated_ms:Date.now(),problem:null};
      await route.fulfill({response,json});
    });
    await page.clock.install();
    await admin(page,drive,key);
    await page.goto(drive.origin+"/admin/#users/"+users.users[0].id);
    const section=page.getByRole("region",{name:"Space storage"});
    await expect(section).toContainText("Moving");
    const advance=async(minutes:number)=>{
      const before=polls;
      await page.clock.fastForward(minutes*60_000);
      await expect(section).toContainText("poll-"+(before+1));
    };
    await advance(20);
    // Actual use starts another 30 minutes.
    await button(page,"Refresh data").click();
    await expect(button(page,"Refresh data")).toBeEnabled();
    await expect(section).toContainText("refresh-2");
    await expect.poll(()=>details).toBe(2);
    await advance(10);
    await page.getByRole("button",{name:/Manage storage for/}).click();
    await button(page,"Refresh pool status").click();
    await expect(page.getByRole("dialog")).toContainText("refresh-3");
    await button(page,"Close").last().click();
    await advance(10);
    expect(requests).toBe(3);
    release();
    await expect(heading(page,"Updated account")).toBeVisible();
    // The manual check at minute 30 sets the deadline to minute 60.
    // A reply at 40 to the request at 20 must not move it to 50 or 70.
    await advance(11);
    await expect(section).toContainText("Moving");
    await page.clock.fastForward(10*60_000);
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    await expect(page.getByRole("alert")).toContainText("expired");
  } finally {
    release();
    await page.unrouteAll({behavior:"wait"});
    await owner.close();
    await drive.cleanup();
  }
});

test("refreshing an account updates its spaces without closing the storage settings",async({page,browser})=>{
  test.skip(process.platform!=="linux","Named disk stores require Linux");
  const {drive,key}=instance();
  const owner=await browser.newPage();
  const root=mkdtempSync(join(tmpdir(),"space-list-"));
  try {
    const file=join(root,"private.toml");
    const pool=join(root,"studio");
    mkdirSync(pool);
    writeFileSync(file,"[pools.studio]\ndriver = \"filesystem\"\nmount = \"local\"\nroot = "+JSON.stringify(pool)+"\n");
    drive.environment.FSYNC_STORAGE_FILE=file;
    await drive.start();
    await register(owner,drive.setup,"robin");
    await sync(owner);
    await admin(page,drive,key);
    await page.getByRole("navigation",{name:"Administration"}).getByRole("link",{name:"Users"}).click();
    await page.getByRole("link",{name:"Details for robin"}).click();
    const spaces=page.getByRole("region",{name:"Space storage"}).getByRole("button",{name:/Manage storage for/});
    await expect(spaces).toHaveCount(1);
    await newFolder(owner,"Finance");
    await action(owner,"Finance","Service access");
    await field(owner,"Service name").fill("Exporter");
    await button(owner,"Grant access").click();
    await button(owner,"Done").click();
    await sync(owner);
    await button(page,"Refresh data").click();
    await expect(spaces).toHaveCount(2);
    await button(page,"Storage defaults").click();
    const pick=page.getByRole("combobox",{name:"End-to-end encrypted spaces"});
    await pick.selectOption("studio");
    const reloaded=page.waitForResponse(r=>/\/users\/[0-9a-f]{64}\/storage$/.test(r.url()));
    // The dialog covers the toolbar. Refresh as another part of the page would.
    await button(page,"Refresh data").dispatchEvent("click");
    await reloaded;
    await expect(button(page,"Refresh data")).toBeEnabled();
    await expect(pick).toHaveValue("studio");
  } finally {
    await owner.close();
    await drive.cleanup();
    rmSync(root,{recursive:true,force:true});
  }
});

test("admin manages per-user namespaces, quotas, invitations, services and device holds",async ({browser,page,request})=>{
  test.setTimeout(150_000);
  const {drive,key}=instance();
  if (process.env.DRIVE_TEST_ADMIN_URL_FILE) drive.environment.FSYNC_DATABASE_URL_FILE=process.env.DRIVE_TEST_ADMIN_URL_FILE;
  const owner=await browser.newPage();
  const guest=await browser.newPage();
  try{
    await drive.start();
    diagnose(page);
    await register(owner,drive.setup,"robin");
    await add(owner,"Private project.md",randomBytes(850_000));
    await newFolder(owner,"Finance");
    await action(owner,"Finance","Service access");
    await field(owner,"Service name").fill("Invoice exporter");
    await button(owner,"Grant access").click();
    await button(owner,"Done").click();
    await sync(owner);
    await openAdmin(page,drive.origin);
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    await screenshot(page,"admin-login");
    await field(page,"Administrator key").fill(key);
    await button(page,"Sign in to admin").click();
    await expect(heading(page,"Overview")).toBeVisible();
    const headers=auth(await session(request,drive,key));
    const api=drive.origin+"/admin/api";
    const users:UserPage=await (await request.get(api+"/users?kind=person",{headers})).json();
    expect(users.total).toBe(1);
    const id=users.users[0].id;
    const detail:Detail=await (await request.get(api+"/users/"+id,{headers})).json();
    expect(detail.namespaces).toHaveLength(1);
    expect(detail.namespaces[0].name).toBe("org.fsync.drive");
    expect(detail.namespaces[0].owned).toBeGreaterThan(1);
    expect(detail.namespaces[0].used).toBeGreaterThan(800000);
    expect(detail.services[0].name).toBe("Invoice exporter");
    expect(detail.sessions.length).toBeGreaterThan(0);
    const leaked=["Finance","Private project.md","master_blob","session_key","token_hash","$argon2",key,drive.setup];
    expect(leaked.some(s=>JSON.stringify(detail).includes(s))).toBe(false);
    const invalid=await request.patch(api+"/users/"+id,{headers,data:{action:"quota",bytes:0}});
    expect(invalid.status()).toBe(400);
    expect((await request.patch(api+"/users/"+id,{headers,data:{action:"quota"}})).status()).toBe(422);
    await page.getByRole("link",{name:"Invite user",exact:true}).click();
    await field(page,"Invitation label").fill("Design team");
    await button(page,"Create invitation").click();
    const link=await field(page,"Registration link").inputValue();
    await button(page,"Done").click();
    await expect(page.getByText("Design team",{exact:true})).toBeVisible();
    await register(guest,link,"morgan");
    await add(guest,"Reference.png",randomBytes(375000));
    await sync(guest);
    await button(page,"Refresh data").click();
    await expect(page.getByText("Design team",{exact:true})).toHaveCount(0);
    await button(page,"Invite user").click();
    await field(page,"Invitation label").fill("Temporary access");
    await button(page,"Create invitation").click();
    const withdrawn=await field(page,"Registration link").inputValue();
    await button(page,"Done").click();
    await expect(page.getByText("Temporary access")).toBeVisible();
    await button(page,"Revoke").click();
    await button(page,"Revoke link").click();
    await expect(page.getByText("Temporary access")).toHaveCount(0);
    for (const url of [withdrawn,link]) {
      const invite=new URL(url).hash.slice("#setup=".length);
      const r=await request.post(drive.origin+"/drive/login",{data:{username:"unused",credential:"a".repeat(64),invite}});
      expect(r.status()).toBe(403);
    }
    const nav=page.getByRole("navigation",{name:"Administration"});
    await nav.getByRole("link",{name:"Users"}).click();
    await expect(page.getByRole("table",{name:"Users"})).toContainText("morgan");
    await field(page,"Search accounts").fill("rob");
    await expect(page.getByRole("table",{name:"Users"})).not.toContainText("morgan");
    await page.getByRole("link",{name:"Details for robin"}).click();
    await expect(heading(page,"robin")).toBeVisible();
    await button(page,"Edit quota").click();
    await field(page,"Use the plan quota").uncheck();
    await field(page,"Storage limit").fill("2");
    await page.getByRole("combobox",{name:"Unit",exact:true}).selectOption({label:"MiB"});
    await button(page,"Save quota").click();
    await expect(page.getByText(/Custom quota/)).toBeVisible();
    await expect(page.getByRole("table",{name:"Account namespaces"})).toContainText("org.fsync.drive");
    await screenshot(page,"admin-account");
    await nav.getByRole("link",{name:"Namespaces",exact:true}).click();
    await expect(page.getByRole("link",{name:"2 users"})).toBeVisible();
    await page.getByRole("link",{name:"1 service"}).click();
    await expect(page.getByRole("table",{name:"Service accounts"})).toContainText("Invoice exporter");
    await page.getByRole("link",{name:"Details for Invoice exporter"}).click();
    await expect(page.getByRole("table",{name:"Service grants"})).toContainText("reader");
    await screenshot(page,"admin-service");
    await nav.getByRole("link",{name:"Overview"}).click();
    await expect(page.getByText("morgan",{exact:true})).toBeVisible();
    await screenshot(page,"admin-overview");
    await page.setViewportSize({width:390,height:844});
    await screenshot(page,"admin-mobile");
    expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
    await button(page,"Show menu").click();
    await nav.getByRole("link",{name:"Users"}).click();
    await page.getByRole("link",{name:"Details for robin"}).click();
    await expect(heading(page,"robin")).toBeVisible();
    expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
    await page.setViewportSize({width:1440,height:920});
    await button(page,"Block device").click();
    await button(page,"Confirm block").click();
    await expect(button(page,"Allow")).toBeVisible();
    await expect(heading(page,"Active sessions").locator("..")).toContainText("0");
    await button(page,"Allow").click();
    await button(page,"Allow device").click();
    await expect(button(page,"Block device")).toBeVisible();
    await button(page,"Suspend").click();
    await button(page,"Confirm suspension").click();
    await expect(button(page,"Restore access")).toBeVisible();
    const disabled=await browser.newPage();
    await openSetup(disabled,drive.origin);
    await credentials(disabled,"robin",false);
    await expect(disabled.getByRole("alert")).toContainText(/suspended/i);
    await disabled.close();
    await button(page,"Restore access").click();
    await button(page,"Restore account").click();
    await expect(button(page,"Suspend")).toBeVisible();
    await button(page,"Edit quota").click();
    await field(page,"Use the plan quota").check();
    await button(page,"Save quota").click();
    await expect(page.getByText(/Plan quota/)).toBeVisible();
    const entries=await (await request.get(api+"/audit",{headers})).text();
    expect([key,link,withdrawn,"master_blob","session_key"].some(k=>entries.includes(k))).toBe(false);
    await nav.getByRole("link",{name:"Audit log"}).click();
    await expect(page.getByRole("table",{name:"Audit events"})).toContainText("Restored account");
    await screenshot(page,"admin-audit");
    await nav.getByRole("link",{name:"Instance"}).click();
    await expect(page.getByText("Ready",{exact:true})).toBeVisible();
    const postgres=!!process.env.DRIVE_TEST_ADMIN_URL_FILE;
    await expect(page.getByText(postgres?/^PostgreSQL \d+\./:/^SQLite 3\./)).toBeVisible();
    await expect(page.getByRole("progressbar",{name:"Space available to Drive"})).toBeVisible();
    if (postgres) {
      await expect(page.getByText("Writable",{exact:true})).toBeVisible();
      await expect(page.getByText(/open · \d+ idle · \d+ max/)).toBeVisible();
    }
    if (process.env.DRIVE_SCREENSHOTS) await expect(page.locator(".op-toast")).toHaveCount(0);
    await screenshot(page,"admin-instance");
    await page.setViewportSize({width:390,height:844});
    expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
    await screenshot(page,"admin-instance-mobile");
    await page.setViewportSize({width:1440,height:920});
    await button(page,"Sign out").click();
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
  } finally {
    await owner.close();
    await guest.close();
    await drive.cleanup();
  }
});

test("an operator can review and verify a space move and set future assignments",async({browser,page,request})=>{
  test.skip(process.platform!=="linux","Named disk stores require Linux");
  test.setTimeout(120_000);
  const {drive,key}=instance();
  const owner=await browser.newPage();
  const root=mkdtempSync(join(tmpdir(),"space-move-"));
  try{
    const file=join(root,"private.toml");
    const pools=["studio","archive"];
    const storage=pools.map(pool=>{
      const path=join(root,pool);
      mkdirSync(path);
      return "[pools."+pool+"]\ndriver = \"filesystem\"\nmount = \"local\"\nroot = "+JSON.stringify(path)+"\n";
    }).join("\n");
    writeFileSync(file,"[defaults]\ne2ee = {pool=\"studio\"}\nplaintext = {pool=\"studio\"}\n"+storage);
    drive.environment.FSYNC_STORAGE_FILE=file;
    drive.environment.FSYNC_ALLOW_PLAINTEXT="true";
    await drive.start();
    diagnose(page);
    await register(owner,drive.setup,"studio");
    const sample=randomBytes(930_000);
    await add(owner,"Project report.pdf",sample,"application/pdf");
    await sync(owner);
    await admin(page,drive,key);
    const api=drive.origin+"/admin/api";
    const headers=auth(await session(request,drive,key));
    const users:UserPage=await (await request.get(api+"/users?kind=person",{headers})).json();
    const id=users.users[0].id;
    const endpoint=api+"/users/"+id+"/storage";
    expect((await request.get(endpoint)).status()).toBe(401);
    const list=async()=>(await request.get(endpoint,{headers})).json();
    const before=await list();
    expect(JSON.stringify(before)).not.toContain(root);
    expect(JSON.stringify(before)).not.toContain("Project report");
    expect(before.spaces).toHaveLength(1);
    expect(before.spaces[0]).toMatchObject({assignment:{pool:"studio",layout:"managed"},home:true});
    const space=before.spaces[0].id;
    const cmd=endpoint+"/"+space;
    expect((await request.post(cmd,{headers,data:{change:{action:"review",destination:{pool:"arbitrary"}}}})).status()).toBe(400);
    expect((await request.post(cmd,{headers,data:{change:{action:"start"}}})).status()).toBe(409);
    expect((await request.post(cmd,{headers,data:{change:{action:"review",destination:{pool:"archive",confidentiality:"plaintext"}}}})).status()).toBe(422);
    await page.goto(drive.origin+"/admin/#users/"+id);
    const section=page.getByRole("region",{name:"Space storage"});
    await expect(section).toBeVisible();
    await button(page,"Storage defaults").click();
    await page.getByRole("combobox",{name:"Server-readable spaces"}).selectOption("archive");
    await page.getByRole("combobox",{name:"Server-readable layout"}).selectOption("native");
    await screenshot(page,"admin-defaults");
    await button(page,"Save defaults").click();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    const configured=await list();
    expect(configured.overrides.plaintext).toMatchObject({pool:"archive",layout:"native"});
    await button(page,"Storage defaults").click();
    await expect(page.getByRole("combobox",{name:"Server-readable layout"})).toHaveValue("native");
    await button(page,"Save defaults").click();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    expect(configured.spaces[0].assignment.pool).toBe("studio");
    const conflict=await request.patch(endpoint,{headers,data:{previous:before.overrides,next:before.overrides}});
    expect(conflict.status()).toBe(409);
    await section.getByRole("button",{name:/Manage storage for/}).click();
    await button(page,"Measure usage").click();
    await expect(page.getByText("Usage measured",{exact:true})).toBeVisible();
    expect((await list()).spaces[0].operation.reviewed_bytes).toBeGreaterThan(sample.length);
    await page.getByRole("combobox",{name:"Destination pool"}).selectOption("archive");
    await button(page,"Review move").click();
    await expect(button(page,"Start move")).toBeVisible();
    await screenshot(page,"admin-review");
    const preview=(await list()).spaces[0];
    expect(preview.assignment.pool).toBe("studio");
    expect(preview.operation.stage).toBe("ready");
    expect(preview.operation.planned_bytes).toBeGreaterThan(sample.length);
    expect(readdirSync(join(root,"archive"))).toHaveLength(1); // Only its private marker.
    // An outage since the review must leave both the binding and report intact.
    const unplugged=join(root,"offline");
    let starts=0;
    page.on("request",r=>{if(r.url()===cmd&&r.method()==="POST"&&r.postDataJSON().change.action==="start") starts++;});
    renameSync(join(root,"archive"),unplugged);
    try {
      // Two missed checks mark the pool offline. The first request checks the
      // disk without refreshing the dialog. The operator then sees the outage.
      const failed=await request.post(cmd,{headers,data:{change:{action:"start"},revision:preview.operation.revision}});
      expect(failed.status()).toBe(400);
      await button(page,"Start move").click();
      await expect(page.getByRole("dialog").getByRole("alert")).toContainText("destination is offline");
      await expect(button(page,"Refresh pool status")).toBeEnabled();
      await expect(page.getByRole("dialog").getByText(/destination is offline/)).toHaveCount(1);
      await expect(button(page,"Start move")).toBeDisabled();
      const kept=(await list()).spaces[0];
      expect(kept.assignment.pool).toBe("studio");
      expect(kept.operation.revision).toBe(preview.operation.revision);
    } finally { renameSync(unplugged,join(root,"archive")); }
    // Only the server checks the disk. Once it returns, the dialog should
    // allow another attempt, without repeating the failed move.
    await expect(button(page,"Start move")).toBeEnabled({timeout:30_000});
    await expect(page.getByRole("dialog").getByText("archive is back online.",{exact:false})).toBeVisible();
    await expect(button(page,"Refresh pool status")).toHaveCount(0);
    expect(starts).toBe(1);
    expect((await list()).spaces[0].operation.revision).toBe(preview.operation.revision);
    // An unavailable source can instead fail during copying. Return to it
    // once it comes back, without changing the space or its access.
    renameSync(join(root,"studio"),unplugged);
    try {
      await button(page,"Start move").click();
      await expect(button(page,"Move back")).toBeVisible();
      expect((await list()).spaces[0].assignment.pool).toBe("archive");
    } finally { renameSync(unplugged,join(root,"studio")); }
    await expect(button(page,"Move back")).toBeEnabled({timeout:30_000});
    await button(page,"Move back").click();
    const confirm = page.getByRole("dialog");
    await expect(confirm).toContainText("New uploads will go back to studio");
    await expect(confirm.locator(".route span")).toHaveText(["archive · Managed","studio · Managed"]);
    await screenshot(page,"admin-return");
    await button(page,"Cancel").click();
    expect((await list()).spaces[0].assignment.pool).toBe("archive");
    await button(page,"Move back").click();
    await button(page,"Confirm move back").click();
    await expect(page.getByText("Move complete",{exact:true})).toBeVisible();
    expect((await list()).spaces[0]).toMatchObject({id:space,assignment:{pool:"studio",layout:"managed"},operation:{returning:true}});
    await page.getByRole("combobox",{name:"Destination pool"}).selectOption("archive");
    await button(page,"Review move").click();
    await button(page,"Start move").click();
    await expect(page.getByText("Move complete",{exact:true})).toBeVisible();
    await screenshot(page,"admin-moved");
    const moved=(await list()).spaces[0];
    expect(moved.id).toBe(space);
    expect(moved.confidentiality).toBe(before.spaces[0].confidentiality);
    expect(moved.assignment.pool).toBe("archive");
    expect(moved.operation.copied_bytes).toBe(preview.operation.planned_bytes);
    expect(readdirSync(join(root,"archive","spaces",space,"objects")).length).toBeGreaterThan(0);
    await button(page,"Close").click();
    await screenshot(page,"admin-spaces",section);
    // Switch layouts in place without migrating any chunks. Review an
    // explicit disconnect before returning to managed storage.
    await section.getByRole("button",{name:/Manage storage for/}).click();
    const poolSelect=page.getByRole("combobox",{name:"Destination pool"});
    const layoutSelect=page.getByRole("combobox",{name:"Destination layout"});
    await poolSelect.selectOption("archive");
    await expect(button(page,"Review move")).toBeDisabled();
    await layoutSelect.selectOption("native");
    await button(page,"Review move").click();
    await button(page,"Start move").click();
    await expect(page.getByText("Move complete",{exact:true})).toBeVisible();
    const native=(await list()).spaces[0];
    expect(native.id).toBe(space);
    expect(native.assignment).toEqual({pool:"archive",layout:"native"});
    expect(native.operation.copied_bytes).toBe(0);
    await owner.reload();
    const status=owner.locator(".publication button");
    if(native.confidentiality==="plaintext") {
      await expect(status).toContainText("Review access");
      await status.click();
      await button(owner,"Allow external access").click();
    } else {
      await sync(owner);
    }
    await expect(status).toContainText("Published",{timeout:35_000});
    await button(page,"Refresh status").click();
    await expect(page.getByText("Published",{exact:true})).toBeVisible();
    await expect(confirm.getByText("Folder in archive",{exact:true})).toBeVisible();
    await expect(confirm.getByText(`spaces/${space}/files/`,{exact:true})).toBeVisible();
    const ordinary=join(root,"archive","spaces",space,"files");
    const published=readdirSync(ordinary);
    expect(published).toHaveLength(1);
    expect(published[0]).toMatch(native.confidentiality==="plaintext" ? /^Project report\.pdf$/ : /^[0-9a-f]+\.fsync$/);
    await poolSelect.selectOption("archive");
    await layoutSelect.selectOption("managed");
    await button(page,"Review move").click();
    await expect(button(page,"Disconnect and move")).toBeDisabled();
    await screenshot(page,"admin-native");
    await page.getByRole("checkbox",{name:/checked the external files/}).check();
    await button(page,"Disconnect and move").click();
    await expect(page.getByText("Move complete",{exact:true})).toBeVisible();
    expect((await list()).spaces[0].assignment).toEqual({pool:"archive",layout:"managed"});
    expect(readdirSync(ordinary)).toEqual(published);
    await expect(confirm.getByText("Folder in archive",{exact:true})).toHaveCount(0);
    // Returning to this pool must leave the first publication alone and
    // tell the operator which directory the worker actually opened.
    await poolSelect.selectOption("archive");
    await layoutSelect.selectOption("native");
    await button(page,"Review move").click();
    await button(page,"Start move").click();
    await expect(page.getByText("Move complete",{exact:true})).toBeVisible();
    await owner.reload();
    if(native.confidentiality==="plaintext") {
      await expect(status).toContainText("Review access");
      await status.click();
      await button(owner,"Allow external access").click();
    } else {
      await sync(owner);
    }
    await expect(status).toContainText("Published",{timeout:35_000});
    await button(page,"Refresh status").click();
    const folder=confirm.locator(".directory code");
    await expect(folder).toHaveText(new RegExp(`^spaces/${space}/placement-[1-9][0-9]*/files/$`));
    const relative=await folder.innerText();
    expect((await list()).spaces[0].native_directory).toBe(relative);
    expect(readdirSync(join(root,"archive",relative))).toHaveLength(1);
    expect(readdirSync(ordinary)).toEqual(published);
    await expect(button(page,"Copy path")).toBeVisible();
    await screenshot(page,"admin-placement");
    await button(page,"Close").click();
    await page.setViewportSize({width:390,height:844});
    await section.scrollIntoViewIfNeeded();
    await expect(section).toBeVisible();
    expect(await page.evaluate(()=>document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
    const audit=await (await request.get(api+"/audit",{headers})).text();
    expect(audit).toContain("Updated storage defaults");
    expect(audit).toContain("Start move");
    expect(audit).toContain("Reverse move");
    expect(audit).not.toContain(root);
    await drive.stop();
    await drive.start();
    await owner.reload();
    const copy=await bytes(owner,()=>action(owner,"Project report.pdf","Download"));
    expect(copy.data.equals(sample)).toBe(true);
  } finally {
    await owner.close();
    await drive.cleanup();
    rmSync(root,{recursive:true,force:true});
  }
});

test("a pending reset is visible and pauses while access is suspended",async ({browser,page})=>{
  const {drive,key}=instance();
  const owner=await browser.newPage();
  try {
    await drive.start();
    await inspectWorker(owner);
    const created=owner.context().waitForEvent("response",r=>new URL(r.url()).pathname==="/v1/identity/login" && r.request().method()==="POST");
    await register(owner,drive.setup,"autumn");
    const {token}=await (await created).json();
    const started=await owner.request.post(drive.origin+"/v1/me/reset",{data:{id_token:token}});
    expect(started.ok()).toBe(true);
    await admin(page,drive,key);
    await page.getByRole("navigation").getByRole("link",{name:"Users"}).click();
    await page.getByRole("link",{name:"Details for autumn"}).click();
    const message=page.locator(".op-profile .op-warning");
    await expect(message).toContainText("Account reset pending");
    await expect(message).toContainText(/On .+\d.+ the owner/);
    await button(page,"Suspend").click();
    await expect(page.getByRole("dialog")).toContainText("pause the account reset");
    await button(page,"Confirm suspension").click();
    await expect(message).toContainText("Account reset on hold");
    await button(page,"Restore access").click();
    await expect(page.getByRole("dialog")).toContainText(/reset scheduled for .+\d.+at least seven days/);
    await screenshot(page,"admin-reset-hold");
    await button(page,"Restore account").click();
    await expect(message).toContainText("Account reset pending");
    await expect(message).toContainText("cancel the reset");
  } finally {
    await owner.close();
    await drive.cleanup();
  }
});

test("disconnect approval applies only to the reviewed move and file revisions",async({page,browser,request})=>{
  const {drive,key}=instance();
  const owner=await browser.newPage();
  try {
    await drive.start();
    await register(owner,drive.setup,"robin");
    await sync(owner);
    const headers=auth(await session(request,drive,key));
    const api=drive.origin+"/admin/api/users";
    const users:UserPage=await (await request.get(api+"?kind=person",{headers})).json();
    const id=users.users[0].id;
    const path=api+"/"+id+"/storage";
    const status=await (await request.get(path,{headers})).json();
    const space=status.spaces[0];
    status.pools=[{name:"studio",medium:"local",available:true}];
    space.assignment={pool:"studio",layout:"native"};
    space.publication={state:"published",head:2,published:2};
    space.operation={revision:"a",stage:"ready",source:space.assignment,destination:{pool:"studio",layout:"managed"},
      reviewed_bytes:1,reviewed_objects:1,inherited_bytes:0,planned_bytes:0,copied_bytes:0,copied_objects:0,updated_ms:Date.now()};
    let failed=false;
    const offline={status:503,json:{error:"Storage unavailable"}};
    await page.route(path,route=>failed ? route.fulfill(offline) : route.fulfill({json:status}));
    await page.route(path+"/progress",route=>route.fulfill({json:status}));
    await page.route(path+"/"+space.id,route=>{failed=true;return route.fulfill(offline);});
    await admin(page,drive,key);
    await page.goto(drive.origin+"/admin/#users/"+id);
    await page.getByRole("button",{name:/Manage storage for/}).click();
    const dialog=page.getByRole("dialog");
    const approval=dialog.getByRole("checkbox",{name:/checked the external files/});
    const disconnect=button(page,"Disconnect and move");
    for(const change of ["none","move","saved","published"]){
      await approval.check();
      await expect(disconnect).toBeEnabled();
      if(change==="move") space.operation.revision="b";
      if(change==="saved") space.publication.head++;
      if(change==="published"){
        space.publication.published++;
        // A move in another space starts automatic progress checks for this page.
        status.spaces.push({...space,id:"other",namespace:"other",operation:{...space.operation,stage:"copying"}});
      }
      // Wait for the new report even when it should leave approval intact.
      space.namespace="after-"+change;
      await button(page,"Refresh status").click();
      await expect(dialog).toContainText(space.namespace);
      await expect(approval).toBeChecked({checked:change==="none"});
      await expect(disconnect).toBeEnabled({enabled:change==="none"});
    }
    await approval.check();
    status.spaces.pop();
    space.operation.revision="c";
    space.namespace="after-background-refresh";
    await expect(dialog).toContainText(space.namespace);
    await expect(approval).not.toBeChecked();
    await expect(disconnect).toBeDisabled();
    // A failed change and its status refresh can return the same error.
    await approval.check();
    await disconnect.click();
    await expect(dialog.getByRole("alert")).toHaveText(["Storage unavailable"]);
    await expect(button(page,"Refresh status")).toBeEnabled();
    await expect(approval).not.toBeChecked();
  } finally {
    await owner.close();
    await drive.cleanup();
  }
});
