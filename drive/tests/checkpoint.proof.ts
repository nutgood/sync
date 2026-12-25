import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { readdirSync } from "node:fs";
import { join } from "node:path";
import type { Page, Request } from "@playwright/test";
import { test as base, expect, credentials, inspectWorker, register } from "./fixtures";
import { action, add, button, bytes, dialog, field, heading, open, pair, screenshot, signOut, sync } from "./actions";

interface Proof {
  setup: string;
  send(command:string,prefix:string): Promise<string>;
}

// Commands on stdin are available only on this disposable test host.
const test = base.extend<{ proof: Proof }>({proof: async ({},use) => {
  const executable = process.env.DRIVE_PROOF_HOST;
  if (!executable) throw new Error("Run ./drive.sh proof-web from the repository root.");
  const host = spawn(executable,["--exact","browser_proof::checkpoint_host","--ignored","--nocapture"],{
    stdio:["pipe","pipe","inherit"],
    env:Object.fromEntries(Object.entries(process.env).filter(([name]) => !/^(DRIVE_|FSYNC_)/.test(name)))
  });
  const exited = once(host,"exit");
  const lines = createInterface({input:host.stdout})[Symbol.asyncIterator]();
  async function send(command:string, prefix:string) {
    host.stdin.write(command+"\n");
    while (true) {
      const {value,done} = await lines.next();
      if (done) throw new Error("The checkpoint test host closed before "+prefix);
      if (value.startsWith(prefix)) return value.slice(prefix.length);
    }
  }
  try {
    const setup = await send("start","PROOF_SETUP ");
    await use({setup,send});
  } finally {
    host.stdin.end();
    const [code] = await exited;
    expect(code).toBe(0);
  }
}});

// The test executable has no access to the operator's data directory. The
// first browser closes and the server verifies that the log table is empty
// before a fresh context receives any credentials.
test("a cold browser recovers a compact checkpoint after full log truncation",async ({browser,page,proof:{setup,send}}) => {
  const origin = new URL(setup).origin;
  const key = await register(page,setup,"robin");
  await button(page,"Add sample files").click();
  await expect(open(page,"Travel plans")).toBeVisible();
  await expect(page.locator(".transfer")).toHaveCount(0);
  const file = "Expedition.bin";
  const original = randomBytes(1024*1024);
  await add(page,file,original,"application/octet-stream");
  await sync(page);
  await button(page,"Sync details").click();
  await button(page,"Create checkpoint").click();
  const revision = dialog(page).locator(".activity-row strong").filter({hasText:/^Revision /});
  await expect(revision).toBeVisible();
  const seq = Number((await revision.innerText()).slice("Revision ".length));
  expect(seq).toBeGreaterThan(1);
  await screenshot(page,"retention");
  await button(page,"Close").click();
  await signOut(page);
  await page.close();

  const trimmed = Number(await send("truncate","PROOF_TRUNCATED "));
  expect(trimmed).toBe(seq);
  console.log("After 91 test days the original log is empty. Signed revision",seq,"is retained.");

  const cold = await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await cold.goto(origin);
    await credentials(cold,"robin",false,"New profile");
    await button(cold,"Use recovery key").click();
    await field(cold,"Recovery key").fill(key);
    await button(cold,"Recover access").click();
    await expect(open(cold,file)).toBeVisible();
    expect(Number(await send("reads","PROOF_READS "))).toBeGreaterThan(0);
    const restored = await bytes(cold,() => action(cold,file,"Download"));
    expect(restored.data.equals(original)).toBe(true);
    console.log("A fresh browser fetched the checkpoint and verified all",original.length,"file bytes.");
    if (process.env.DRIVE_SCREENSHOTS) {
      await expect(cold.locator(".thumb img")).toHaveCount(2);
      await screenshot(cold,"recovered-archive");
    }
    await open(cold,"Travel plans").click();
    await expect(open(cold,"Packing list.txt")).toBeVisible();
    await add(cold,"Later.txt","Written after recovery.");
    await sync(cold);
    await signOut(cold);
    await cold.reload();
    await credentials(cold,"robin",false);
    await open(cold,"Travel plans").click();
    const later = await bytes(cold,() => action(cold,"Later.txt","Download"));
    expect(later.data.toString()).toBe("Written after recovery.");
    await expect(open(cold,"Packing list.txt")).toBeVisible();
    await button(cold,"Sync details").click();
    await expect(dialog(cold).getByText("Revision "+seq,{exact:true})).toBeVisible();
    const activity = dialog(cold).getByRole("region",{name:"Sync activity"});
    await expect(activity.getByRole("status")).toHaveText("Synced");
    await expect(dialog(cold)).toContainText("Last verified revision "+(seq+1)+" ·");
    await screenshot(cold,"recovered-tail");
    console.log("Reopened the recovered profile and verified the original folder and a later write.");
  } finally { await cold.close(); }
});

// Keep the real server and this origin's IndexedDB. Switch only the static
// Drive files to the pinned pre-upgrade release for one browser session.
async function usePreviousUI(page:Page,origin:string,folder:string) {
  const assets = new Map(readdirSync(join(folder,"assets")).map(name=>
    [origin+"/assets/"+name,join(folder,"assets",name)]));
  assets.set(origin+"/",join(folder,"index.html"));
  let scripts = 0;
  await page.route(url => assets.has(url.href),async route=>{
    const url = route.request().url();
    if (url.endsWith(".js")) scripts++;
    await route.fulfill({path:assets.get(url)});
  });
  return () => expect(scripts).toBeGreaterThan(0);
}

test("a lost reply after retention keeps the draft across retry and rollback",async ({browser,page,context,proof:{setup,send}})=>{
  const origin = new URL(setup).origin;
  const user = "horizon";
  const file = "Observations.bin";
  const original = randomBytes(420_000);
  const peer = await browser.newPage();
  await inspectWorker(page);
  await register(page,setup,user);
  try {
    await pair(page,peer,origin,user);
    // Delay the one outbound append until its tab has closed. Deliver
    // the actual browser request once, without any path back to the tab
    // for a reply, a websocket notification or a successful log pull.
    await sync(page);
    let append: Request | undefined;
    await page.route(url => url.pathname.endsWith("/log"),async route=>{
      if (route.request().method() !== "POST") return route.continue();
      append ??= route.request();
      await route.abort("failed");
    });
    await add(page,file,original,"application/octet-stream");
    await expect.poll(()=>!!append).toBe(true);
    await button(page,"Sync details").click();
    await expect(button(page,"Export")).toBeVisible();
    await page.close();
    if (!append) throw Error("Missing outbound write");
    const delivery = await context.request.fetch(append);
    expect(delivery.status()).toBe(200);

    await sync(peer);
    const received = await bytes(peer,()=>action(peer,file,"Download"));
    expect(received.data.equals(original)).toBe(true);
    // A second write separates the unconfirmed batch from the signed
    // checkpoint head, so the first device cannot prove its position.
    await add(peer,"Location.bin",randomBytes(32),"application/octet-stream");
    await sync(peer);
    await button(peer,"Sync details").click();
    await button(peer,"Create checkpoint").click();
    await expect(dialog(peer).getByText(/^Revision \d+$/)).toBeVisible();
  } finally { await peer.close(); }
  const head = Number(await send("truncate","PROOF_TRUNCATED "));
  expect(head).toBeGreaterThan(1);
  const revision = async()=>Number(await send("revision","PROOF_REVISION "));
  const verifyDraft = async(tab:Page)=>{
    await expect(button(tab,"Export")).toBeVisible();
    await button(tab,"Retry sync").click();
    await expect(button(tab,"Retry sync")).toBeEnabled();
    const recovered = await bytes(tab,()=>button(tab,"Export").click());
    expect(recovered.data.equals(original)).toBe(true);
    expect(await revision()).toBe(head);
  };
  // Explicit sign-in after the old session expired on the test clock.
  const tab = await context.newPage();
  await inspectWorker(tab);
  await tab.goto(origin);
  await credentials(tab,user,false);
  await button(tab,"Review changes").click();
  await expect(dialog(tab)).toContainText("Older sync history expired");
  await verifyDraft(tab);
  await screenshot(tab,"history-expired");
  await tab.close();

  const back = await context.newPage();
  await inspectWorker(back);
  const previous = process.env.DRIVE_TEST_ROLLBACK_WEB;
  const verifyBundle = previous && await usePreviousUI(back,origin,previous);
  await back.goto(origin);
  await credentials(back,user,false);
  await button(back,"Sync details").click();
  if (verifyBundle) {
    verifyBundle();
    await expect(dialog(back)).toContainText("This change could not be applied");
  }
  await verifyDraft(back);
  await button(back,"Close").click();
  await add(back,"Later.bin",randomBytes(256),"application/octet-stream");
  await sync(back);
  expect(await revision()).toBe(head+1);
  await button(back,"Sync details").click();
  await button(back,"Discard").click();
  await button(back,"Discard change").click();
  await expect(dialog(back)).toContainText("No pending changes");
  await back.close();

  const latest = await context.newPage();
  await latest.goto(origin);
  await credentials(latest,user,false);
  await sync(latest);
  await expect(open(latest,"Later.bin")).toBeVisible();
  await button(latest,"Sync details").click();
  await expect(dialog(latest)).toContainText("No pending changes");
  await button(latest,"Close").click();
  const saved = await bytes(latest,()=>action(latest,file,"Download"));
  expect(saved.data.equals(original)).toBe(true);
  expect(await revision()).toBe(head+1);
});

for (const keepLocal of [false,true]) test(
  "two offline saves with an expired first attempt let you keep the " + (keepLocal ? "local copy" : "current version"),
  async ({browser,page,context,proof:{setup,send}})=>{
  const origin = new URL(setup).origin;
  const user = "river";
  const name = "Soundings.bin";
  const type = "application/octet-stream";
  const [first,middle,last] = [150_000,260_000,370_000].map(n=>randomBytes(n));
  await inspectWorker(page);
  await register(page,setup,user);
  const peer = await browser.newPage();
  try {
    await pair(page,peer,origin,user);
    await add(page,name,first,type);
    await sync(page);
    await sync(peer);
    let held = 0;
    await page.route(url => url.pathname.endsWith("/log"),async route=>{
      if (route.request().method() !== "POST") return route.continue();
      held++;
      await route.abort("failed");
    });
    for (const [i,buffer] of [middle,last].entries()) {
      const choosing = page.waitForEvent("filechooser");
      await action(page,name,"Upload new version");
      await (await choosing).setFiles({name,mimeType:type,buffer});
      await expect.poll(()=>held).toBeGreaterThan(0);
      await button(page,"Sync details").click();
      await expect(button(page,"Export")).toHaveCount(i+1);
      await button(page,"Close").click();
    }
    await page.close();
    for (const label of ["West.bin","East.bin"]) await add(peer,label,randomBytes(32),type);
    await sync(peer);
    await button(peer,"Sync details").click();
    await button(peer,"Create checkpoint").click();
    await expect(dialog(peer).getByText(/^Revision \d+$/)).toBeVisible();
  } finally { await peer.close(); }
  const head = Number(await send("truncate","PROOF_TRUNCATED "));
  const tab = await context.newPage();
  await tab.goto(origin);
  await credentials(tab,user,false);
  await button(tab,"Review changes").click();
  await button(tab,"Retry sync").click();
  await expect(button(tab,"Retry sync")).toBeEnabled();
  await expect(button(tab,"Export")).toHaveCount(1);
  const saved = await bytes(tab,()=>button(tab,"Export").click());
  expect(saved.data.equals(middle)).toBe(true);
  expect(Number(await send("revision","PROOF_REVISION "))).toBe(head+1);
  await button(tab,"Close").click();

  // No record of the middle save survived on the server. The later
  // version must not silently overwrite the other branch.
  await action(tab,name,"Version history");
  const row = (title:string)=>dialog(tab).locator(".activity-row").filter({hasText:title});
  const current = row("Current version");
  const older = row("Conflicting version");
  const local = row("Local copy");
  await expect(older).toHaveCount(1);
  for (const [version,expected] of [[current,last],[older,first],[local,middle]] as const) {
    const result = await bytes(tab,()=>version.getByRole("button",{name:"Download"}).click());
    expect(result.data.equals(expected)).toBe(true);
  }
  if (keepLocal) await tab.setViewportSize({width:360,height:640});
  await (keepLocal ? local : current).getByRole("button",{name:"Keep"}).click();
  if (keepLocal) {
    await expect(dialog(tab)).toContainText("Drive will sync a new copy");
    await expect(button(tab,"Confirm restore")).toBeInViewport();
    await screenshot(tab,"retained-versions-mobile");
    await tab.setViewportSize({width:1440,height:920});
    await screenshot(tab,"retained-versions");
  }
  await button(tab,"Confirm restore").click();
  await expect(dialog(tab)).toHaveCount(0);
  await sync(tab);
  expect(Number(await send("revision","PROOF_REVISION "))).toBe(head+2);
  await tab.reload();
  await action(tab,name,"Version history");
  await expect(current).toHaveCount(1);
  await expect(older).toHaveCount(0);
  await button(tab,"Close").click();
  const kept = await bytes(tab,()=>action(tab,name,"Download"));
  const selected = keepLocal ? middle : last;
  expect(kept.data.equals(selected)).toBe(true);
  const fresh = await browser.newPage();
  try {
    await pair(tab,fresh,origin,user,"After recovery");
    const verified = await bytes(fresh,()=>action(fresh,name,"Download"));
    expect(verified.data.equals(selected)).toBe(true);
  } finally { await fresh.close(); }
});
