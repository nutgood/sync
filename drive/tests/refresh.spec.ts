import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { add, button, bytes, createLink, field, heading, open, reloadDocument, signOut, sync } from "./actions";
import { readableHome, inspectWorker, expect, Instance, openAdmin, openSetup, password, openLink, register, test } from "./fixtures";

const fallback=process.env.DRIVE_TEST_ROLLBACK_WEB;
const legacy=process.env.DRIVE_TEST_PREVIOUS_WEB;
const deployed=process.env.DRIVE_TEST_DEPLOYED_WEB;
const cases=[
  {name:"a refresh resumes a pending upload without issuing new login credentials",from:legacy,to:undefined,format:legacy || readableHome ? 1 : 2},
  ...(deployed ? [{name:"an upgrade resumes an offline upload from the deployed v2 browser store",from:deployed,to:undefined,format:2}] : []),
  ...(fallback ? [{name:"a rollback can finish this build's encrypted offline upload",from:undefined,to:fallback,format:2}] : []),
];
for (const {name,from:previous,to,format} of cases) test(name,async ({ page, context, drive, browser }) => {
  // Stage a real offline file and replace the UI at the same origin,
  // preserving the browser device, its IndexedDB and the open session.
  if(previous){
    await drive.stop();
    await drive.start(false,previous);
  }
  const data=randomBytes(700_000);
  const marker="This text must never be readable in a stored chunk.";
  data.write(marker,0);
  let logins=0;
  let blocked=0;
  context.on("request",req=>{
    if (new URL(req.url()).pathname==="/v1/identity/login") logins++;
  });
  await inspectWorker(page);
  await register(page,previous?drive.invite():drive.setup);
  await context.route("**/chunks?reservation=*",route=>{
    blocked++;
    return route.abort("failed");
  });
  await add(page,"Pending.bin",data,"application/octet-stream");
  await expect.poll(()=>blocked).toBeGreaterThan(0);
  const storage=await page.evaluate(async marker=>{
    const name=(await indexedDB.databases()).find(db=>db.name?.startsWith("drive-v1-"))?.name;
    if(!name) throw Error("Missing browser replica");
    const result=<T>(request:IDBRequest<T>)=>new Promise<T>((resolve,reject)=>{
      request.onsuccess=()=>resolve(request.result);
      request.onerror=()=>reject(request.error);
    });
    const db=await result(indexedDB.open(name));
    try {
      const records=await result(db.transaction("blobs").objectStore("blobs")
        .getAll(IDBKeyRange.bound("2:","2;",false,true)));
      return records.map(record=>{
        const legacy=record instanceof Uint8Array;
        const bytes=legacy?record:record.ciphertext;
        if(!(bytes instanceof Uint8Array) || !bytes.length || new TextDecoder().decode(bytes).includes(marker))
          throw Error("Expected a sealed pending container");
        return legacy?1:record.version;
      });
    } finally {db.close();}
  },marker);
  expect([...new Set(storage)]).toEqual([format]);
  if(previous || to){
    await drive.stop();
    await drive.start(false,to);
  }
  await page.reload();
  await expect(open(page,"Pending.bin")).toBeVisible();
  await context.unroute("**/chunks?reservation=*");
  await sync(page);
  const link=await createLink(page,"Pending.bin");
  const guest=await browser.newPage();
  try {
    await openLink(guest,link);
    const result=await bytes(guest,()=>button(guest,"Download").click());
    expect(result.data.equals(data)).toBe(true);
  } finally { await guest.close(); }
  expect(logins).toBe(1);
  await signOut(page);
  await page.reload();
  await expect(button(page,"Sign in")).toBeVisible();
  await expect(open(page,"Pending.bin")).toHaveCount(0);
});

test("a shared worker can reopen a file staged while the server was stopped",async({drive,page,context,browser})=>{
  const previous = process.env.DRIVE_TEST_ROLLBACK_WEB ?? process.env.DRIVE_TEST_PREVIOUS_WEB;
  test.skip(!await page.evaluate(()=>"SharedWorker" in window),"Requires a shared writer");
  if(previous){
    await drive.stop();
    await drive.start(false,previous);
  }
  await register(page,previous ? drive.invite() : drive.setup,"sierra");
  const second = await context.newPage();
  await openSetup(second, drive.origin);
  await expect(heading(second,"My drive")).toBeVisible();

  // Stop the actual server. Browser offline emulation may leave a
  // shared worker online. Keep the second tab open to see the change.
  const name = "Rainfall.bin";
  const data = randomBytes(900_000);
  await drive.stop();
  await add(page,name,data,"application/octet-stream");
  await expect(open(second,name)).toBeVisible();
  await page.close();
  await drive.start(false);
  await second.reload();
  await expect(heading(second,"My drive")).toBeVisible();
  await expect(button(second,"Sign in")).toHaveCount(0);
  await expect(open(second,name)).toBeVisible();
  await sync(second);
  const link = await createLink(second,name);
  const guest = await browser.newPage();
  try {
    await openLink(guest,link);
    const result = await bytes(guest,()=>button(guest,"Download").click());
    expect(result.data.equals(data)).toBe(true);
  } finally { await guest.close(); }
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
    await openAdmin(page, host.origin, "users");
    await field(page,"Administrator key").fill(key);
    const response=page.waitForResponse(host.origin+"/admin/api/login");
    await button(page,"Sign in to admin").click();
    const {session}=await (await response).json();
    await expect(heading(page,"Users")).toBeVisible();
    await reloadDocument(page);
    await expect(heading(page,"Users")).toBeVisible();
    const end=await request.delete(host.origin+"/admin/api/session",{headers:{Authorization:"Bearer "+session}});
    expect(end.status()).toBe(204);
    await reloadDocument(page);
    await expect(heading(page,"Administrator sign-in")).toBeVisible();
    await expect(heading(page,"Users")).toHaveCount(0);
  } finally { await host.cleanup(); }
});
