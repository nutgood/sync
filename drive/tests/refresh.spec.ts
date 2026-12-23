import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { add, button, bytes, createLink, field, heading, open, signOut, sync } from "./actions";
import { inspectWorker, expect, Instance, password, register, test } from "./fixtures";

test("a refresh resumes a pending upload without issuing new login credentials", async ({ page, context, drive, browser }) => {
  const data=randomBytes(700_000);
  let logins=0;
  let blocked=0;
  context.on("request",req=>{
    if (new URL(req.url()).pathname==="/v1/identity/login") logins++;
  });
  await inspectWorker(page);
  await register(page,drive.setup);
  await context.route("**/chunks?reservation=*",route=>{
    blocked++;
    return route.abort("failed");
  });
  await add(page,"Pending.bin",data,"application/octet-stream");
  await expect.poll(()=>blocked).toBeGreaterThan(0);
  await page.reload();
  await expect(open(page,"Pending.bin")).toBeVisible();
  await context.unroute("**/chunks?reservation=*");
  await sync(page);
  const link=await createLink(page,"Pending.bin");
  const guest=await browser.newPage();
  try {
    await guest.goto(link);
    const result=await bytes(guest,()=>button(guest,"Download").click());
    expect(result.data.equals(data)).toBe(true);
  } finally { await guest.close(); }
  expect(logins).toBe(1);
  await signOut(page);
  await page.reload();
  await expect(button(page,"Sign in")).toBeVisible();
  await expect(open(page,"Pending.bin")).toHaveCount(0);
});

test("a consumed reload handoff cannot reopen a Drive twice", async ({ page, drive })=>{
  await page.addInitScript(()=>{
    const saved=sessionStorage.getItem("sync.reload.drive");
    if (saved) Object.defineProperty(window,"testHandoff",{value:saved});
  });
  const username="juniper";
  const recovery=await register(page,drive.setup,username);
  await page.reload();
  await expect(heading(page,"My drive")).toBeVisible();
  const opaque=await page.evaluate(({user,secret,backup})=>{
    const saved=(window as Window & {testHandoff?:string}).testHandoff;
    if (!saved || [user,secret,backup].some(s=>saved.includes(s))) return false;
    // Replay the old ciphertext after the application saves its fresh one.
    addEventListener("pagehide",()=>sessionStorage.setItem("sync.reload.drive",saved));
    return !sessionStorage.length && !localStorage.length;
  },{user:username,secret:password,backup:recovery});
  expect(opaque).toBe(true);
  await page.reload();
  await expect(button(page,"Sign in")).toBeVisible();
  await expect(heading(page,"My drive")).toHaveCount(0);
});

test("an admin refresh rechecks server-side revocation before showing account data",async({page,request})=>{
  const host=new Instance();
  const key=randomBytes(32).toString("hex");
  const path=join(host.data,"operator");
  writeFileSync(path,key+"\n",{mode:0o600});
  host.environment.FSYNC_ADMIN_TOKEN_FILE=path;
  try {
    await host.start();
    await page.goto(host.origin+"/admin/#users");
    await field(page,"Administrator key").fill(key);
    const response=page.waitForResponse(host.origin+"/admin/api/login");
    await button(page,"Sign in to admin").click();
    const {session}=await (await response).json();
    await expect(heading(page,"Users")).toBeVisible();
    await page.reload();
    await expect(heading(page,"Users")).toBeVisible();
    const end=await request.delete(host.origin+"/admin/api/session",{headers:{Authorization:"Bearer "+session}});
    expect(end.status()).toBe(204);
    await page.reload();
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    await expect(heading(page,"Users")).toHaveCount(0);
  } finally { await host.cleanup(); }
});
