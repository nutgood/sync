import type { Page } from "@playwright/test";
import { randomBytes } from "node:crypto";
import { expect, inspectWorker, Instance, openLink, register, test } from "./fixtures";
import { action, add, button, bytes, dialog, field, heading, newFolder, open, pair, screenshot, sync } from "./actions";

const confirm = (page:Page,name="Empty trash") => dialog(page).getByRole("button",{name,exact:true});
const details = (page:Page,name:string) => button(page,"Details for "+name);

async function remove(page:Page,name:string){
  await action(page,name,"Move to trash");
  await button(page,"Move to trash").click();
  await expect(open(page,name)).toHaveCount(0);
}

test("an owner can free space after an upload has already been blocked by quota",async({page})=>{
  const host=new Instance(["--quota","5MiB"]);
  try{
    await host.start();
    await register(page,host.setup);
    const contents=randomBytes(3*1024*1024);
    await add(page,"Old.bin",randomBytes(contents.length),"application/octet-stream");
    await sync(page);
    await add(page,"New.bin",contents,"application/octet-stream");
    await button(page,"Sync details").click();
    await expect(dialog(page)).toContainText("storage is full");
    await button(page,"Close").click();
    await remove(page,"Old.bin");
    await button(page,"Trash").click();
    await button(page,"Empty trash").click();
    await expect(dialog(page)).toContainText("1 item will be deleted forever");
    await confirm(page).click();
    await expect(heading(page,"Trash is empty")).toBeVisible();
    await button(page,"My drive").click();
    await expect(open(page,"New.bin")).toBeVisible();
    const copy=await bytes(page,()=>action(page,"New.bin","Download"));
    expect(copy.data.equals(contents)).toBe(true);
  }finally{await host.cleanup();}
});

test("empty trash counts nested files, respects cancel and survives a refresh and a second device",async({drive,page,browser})=>{
  await register(page,drive.setup,"bay");
  const other=await browser.newPage();
  try {
    await pair(page,other,drive.origin,"bay");
    await add(page,"Keep.txt","same contents");
    await newFolder(page,"Survey notes");
    await open(page,"Survey notes").click();
    await newFolder(page,"December");
    await open(page,"December").click();
    await add(page,"West pier.txt","same contents");
    await add(page,"Tides.csv","Location,Depth\nEstuary,15","text/csv");
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await add(page,"Draft.txt","first draft");
    await remove(page,"Draft.txt");
    await remove(page,"Survey notes");
    await sync(page);
    await button(page,"Trash").click();
    await expect(details(page,"Survey notes")).toBeVisible();
    await button(page,"Empty trash").click();
    await expect(dialog(page)).toContainText("5 items will be deleted forever");
    await button(page,"Cancel").click();
    await expect(details(page,"Draft.txt")).toBeVisible();
    await action(page,"Draft.txt","Delete forever");
    await expect(dialog(page)).toContainText("1 item will be deleted forever");
    await confirm(page,"Delete forever").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(details(page,"Draft.txt")).toHaveCount(0);
    await expect(details(page,"Survey notes")).toBeVisible();
    await button(page,"Empty trash").click();
    await expect(dialog(page)).toContainText("4 items will be deleted forever");
    await confirm(page).click();
    await expect(heading(page,"Trash is empty")).toBeVisible();
    await expect(button(page,"Empty trash")).toHaveCount(0);
    await page.reload();
    for (const tab of [page,other]){
      await expect(open(tab,"Keep.txt")).toBeVisible();
      await sync(tab);
      await button(tab,"Trash").click();
      await expect(heading(tab,"Trash is empty")).toBeVisible();
      await button(tab,"My drive").click();
      const result=await bytes(tab,()=>action(tab,"Keep.txt","Download"));
      expect(result.data.toString()).toBe("same contents");
    }
  } finally { await other.close(); }
});

test("a permanently deleted destination keeps its offline draft without holding up another file", async({drive,page,context,browser})=>{
  await inspectWorker(page);
  await register(page,drive.setup,"harbour");
  const peer = await browser.newPage();
  try {
    await pair(page,peer,drive.origin,"harbour");
    const name = "Survey notes.bin";
    const draft = randomBytes(420_000);
    await add(page,name,"before");
    await sync(page);
    await sync(peer);
    const route = "**/chunks?reservation=*";
    let blocked = 0;
    await context.route(route,request => {
      blocked++;
      return request.abort("failed");
    });
    const choosing = page.waitForEvent("filechooser");
    await action(page,name,"Upload new version");
    await (await choosing).setFiles({name,mimeType:"application/octet-stream",buffer:draft});
    await expect.poll(() => blocked).toBeGreaterThan(0);
    await add(page,"Itinerary.txt","crossing at 11");

    await remove(peer,name);
    await sync(peer);
    await button(peer,"Trash").click();
    await button(peer,"Empty trash").click();
    await confirm(peer).click();
    await expect(heading(peer,"Trash is empty")).toBeVisible();
    await button(peer,"My drive").click();
    await context.unroute(route);
    await button(page,"Sync now").click();
    await expect(button(page,"Sync now")).toBeEnabled();
    await expect(page.getByRole("alert")).toContainText("One change needs review.");
    await sync(peer);
    await expect(open(peer,name)).toHaveCount(0);
    const delivered = await bytes(peer,()=>action(peer,"Itinerary.txt","Download"));
    expect(delivered.data.toString()).toBe("crossing at 11");

    await page.reload();
    await expect(open(page,"Itinerary.txt")).toBeVisible();
    await button(page,"Review changes").click();
    await expect(dialog(page)).toContainText("Save " + name);
    await expect(dialog(page)).toContainText("This file or its folder was permanently deleted");
    await expect(dialog(page)).toContainText("Other changes can still sync.");
    await screenshot(page,"offline-draft-recovery");
    const recovered = await bytes(page,()=>button(page,"Export").click());
    expect(recovered.data.equals(draft)).toBe(true);
    await button(page,"Discard").click();
    await button(page,"Discard change").click();
    await expect(dialog(page)).toContainText("No pending changes");
    await button(page,"Close").click();
    await expect(page.getByRole("alert")).toHaveCount(0);
  } finally {
    await peer.close();
  }
});

for (const stayOpen of [false, true]) test("a blocked upload survives a second device's tree upgrade" +
  (stayOpen ? " while the original tab keeps writing" : " after a reload"), async({drive,page,context,browser})=>{
  const previous = process.env.DRIVE_TEST_ROLLBACK_WEB ?? process.env.DRIVE_TEST_PREVIOUS_WEB;
  if(previous){
    await drive.stop();
    await drive.start(false,previous);
  }
  const user = "horizon";
  let logins = 0;
  context.on("request", request => {
    if (new URL(request.url()).pathname === "/v1/identity/login") logins++;
  });
  await inspectWorker(page);
  await register(page,previous ? drive.invite() : drive.setup,user);
  const peer = await browser.newPage();
  try {
    await pair(page,peer,drive.origin,user);
    const original = randomBytes(750_000);
    const name = "Pending survey.bin";
    // The worker can keep a connection even when the tab reports
    // offline. Block the actual ciphertext request and observe it.
    const route = "**/chunks?reservation=*";
    let blocked = 0;
    await context.route(route,request => {
      blocked++;
      return request.abort("failed");
    });
    await add(page,name,original,"application/octet-stream");
    await expect.poll(() => blocked).toBeGreaterThan(0);

    // Update the peer first, retaining both profiles and the same origin.
    // Emptying Trash signs the new minimum tree version for this space.
    await drive.stop();
    await drive.start(false);
    await peer.reload();
    await expect(heading(peer,"My drive")).toBeVisible();
    await add(peer,"Obsolete.txt","temporary");
    await remove(peer,"Obsolete.txt");
    await sync(peer);
    await button(peer,"Trash").click();
    await button(peer,"Empty trash").click();
    await confirm(peer).click();
    await expect(heading(peer,"Trash is empty")).toBeVisible();
    await button(peer,"My drive").click();
    await sync(peer);
    await expect(open(peer,name)).toHaveCount(0);

    const later = "Survey appendix.bin";
    const appendix = randomBytes(360_000);
    if (stayOpen) {
      // The previous build can publish a file but cannot verify the new
      // engine's log. Keep its tab alive while the first POST completes,
      // then reload with a second local write still in the queue.
      let accepted = 0;
      context.on("response", response => {
        if (response.ok() && response.request().method() === "POST"
          && new URL(response.url()).pathname.endsWith("/log")) accepted++;
      });
      await context.unroute(route);
      await add(page,later,appendix,"application/octet-stream");
      await button(page,"Sync now").click();
      await expect.poll(() => accepted, {timeout: 30_000}).toBeGreaterThan(0);
      if (previous) {
        await button(page,"Sync details").click();
        await expect(dialog(page).getByRole("button",{name:"Export",exact:true})).toHaveCount(2);
      }
    }
    await page.reload();
    await expect(open(page,name)).toBeVisible();
    if (!stayOpen) await context.unroute(route);
    await sync(page);
    await sync(peer);
    await button(page,"Sync details").click();
    await expect(dialog(page)).toContainText("No pending changes");
    await button(page,"Close").click();
    const files = new Map([[name,original]]);
    if (stayOpen) files.set(later,appendix);
    for (const [file,contents] of files) {
      await expect(open(peer,file)).toHaveCount(1);
      const copy = await bytes(peer,()=>action(peer,file,"Download"));
      expect(copy.data.equals(contents)).toBe(true);
      await action(peer,file,"Version history");
      await expect(dialog(peer)).toContainText("Current version");
      await expect(dialog(peer).locator(".activity-row")).toHaveCount(1);
      await button(peer,"Close").click();
    }
    await button(page,"Trash").click();
    await expect(heading(page,"Trash is empty")).toBeVisible();
    expect(logins).toBe(1);
  } finally {
    await peer.close();
  }
});

test("emptying trash keeps a shared space reachable and its link revocable",async({drive,page,browser})=>{
  await register(page,drive.setup,"harbor");
  await newFolder(page,"December survey");
  await open(page,"December survey").click();
  await add(page,"Private notes.txt","draft report");
  await add(page,"Readings.csv","Site,Depth\nPier,19","text/csv");
  await add(page,"Public update.txt","The tide is out.");
  await action(page,"Public update.txt","Share");
  await button(page,"Create view-only link").click();
  const link=await field(page,"View-only link").inputValue();
  await button(page,"Done").click();
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  await remove(page,"December survey");
  await button(page,"Trash").click();
  await expect(details(page,"Public update.txt")).toBeVisible();
  await button(page,"Empty trash").click();
  await expect(dialog(page)).toContainText("3 items will be deleted forever");
  await expect(dialog(page)).toContainText("1 shared shortcut");
  await screenshot(page,"trash-confirmation");
  await page.setViewportSize({width:360,height:760});
  await expect(confirm(page)).toBeInViewport();
  await screenshot(page,"trash-confirmation-mobile");
  await confirm(page).click();
  await expect(heading(page,"Trash is empty")).toBeVisible();
  await page.setViewportSize({width:1240,height:850});
  await button(page,"Shared").click();
  await expect(details(page,"Public update.txt")).toBeVisible();
  const viewer=await browser.newPage();
  try{
    await openLink(viewer,link);
    await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("The tide is out.");
    await expect(button(viewer,"Empty trash")).toHaveCount(0);
    await action(page,"Public update.txt","Manage access");
    await button(page,"Revoke link").click();
    await button(page,"Confirm removal").click();
    await expect(button(page,"Revoke link")).toHaveCount(0);
    await viewer.goto(link);
    await expect(heading(viewer,"Link unavailable")).toBeVisible();
  } finally { await viewer.close(); }
});

test("empty trash waits for a recent move, stays cancellable and always requires confirmation",async({drive,page,context})=>{
  await inspectWorker(page);
  await register(page,drive.setup,"cabin");
  await add(page,"Sample.txt","Keep me until confirmed");
  await sync(page);
  await context.setOffline(true);
  try {
    await remove(page,"Sample.txt");
    await button(page,"Trash").click();
    await button(page,"Empty trash").click();
    const waiting=dialog(page).getByText("Waiting for recent changes to sync…");
    await expect(waiting).toBeVisible();
    await expect(confirm(page)).toBeDisabled();
    await button(page,"Cancel").click();
    await expect(dialog(page)).toHaveCount(0);
    await button(page,"Empty trash").click();
    await expect(waiting).toBeVisible();
    await expect(confirm(page)).toBeDisabled();
    await expect(dialog(page).getByRole("alert")).toContainText("haven’t finished syncing");
    await expect(confirm(page)).toHaveCount(0);
    await button(page,"Check again").click();
    await expect(waiting).toBeVisible();
  } finally {await context.setOffline(false);}
  await page.evaluate(()=>window.dispatchEvent(new Event("online")));
  await expect(dialog(page)).toContainText("1 item will be deleted forever");
  await expect(confirm(page)).toBeEnabled();
  await button(page,"Cancel").click();
  await expect(details(page,"Sample.txt")).toBeVisible();
  await action(page,"Sample.txt","Restore");
  await button(page,"My drive").click();
  expect((await bytes(page,()=>action(page,"Sample.txt","Download"))).data.toString()).toBe("Keep me until confirmed");
});

test("an outdated trash confirmation cannot remove a restored file",async({drive,page,browser})=>{
  await register(page,drive.setup,"inlet");
  const other=await browser.newPage();
  try{
    await pair(page,other,drive.origin,"inlet");
    await add(page,"Keep.txt","restored copy");
    await remove(page,"Keep.txt");
    await sync(page);
    await button(page,"Trash").click();
    await button(page,"Empty trash").click();
    await expect(confirm(page)).toBeEnabled();
    await sync(other);
    await button(other,"Trash").click();
    await action(other,"Keep.txt","Restore");
    await expect(heading(other,"Trash is empty")).toBeVisible();
    await sync(other);
    await confirm(page).click();
    await expect(dialog(page).getByRole("alert")).toContainText("Trash changed");
    await button(page,"Close dialog").click();
    await button(page,"My drive").click();
    await sync(page);
    expect((await bytes(page,()=>action(page,"Keep.txt","Download"))).data.toString()).toBe("restored copy");
  }finally{await other.close();}
});
