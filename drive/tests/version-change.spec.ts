import { expect, credentials, openSetup, register, test } from "./fixtures";
import { action, add, answerReload, button, bytes, dialog, heading, open, pair, reloadDocument, screenshot, sync } from "./actions";
import { emptyTransfers, needsAttention, syncSummary, writeStage } from "../src/transfers";
import type { Pending, SyncStatus } from "../src/types";

test("an idle queue cannot hide a paused space or mislabel uploads to other spaces",()=>{
  const status:SyncStatus={online:true,realtime:true,pending:0,bytes:0,faults:0,blocked:0,updateRequired:["older"]};
  const traffic=emptyTransfers();
  expect(syncSummary(status,false,traffic)).toBe("Update Drive");
  const write:Pending={space:"older",intent:1,label:"Save",state:"uploading",bytes:16,
    staged:1,blocked:null,recoveryOnly:false};
  status.pending=2;
  traffic.uploading=1;
  expect(writeStage(write,undefined,status,false,traffic)).toContain("update Drive");
  expect(writeStage({...write,space:"current"},undefined,status,false,traffic)).toBe("Uploading encrypted data");
  status.updateRequired=[];
  status.waitingForMemory=["older"];
  expect(syncSummary(status,false,traffic)).toBe("Low memory");
  expect(writeStage(write,undefined,status,false,traffic)).toContain("waiting for memory");
  expect(writeStage({...write,space:"current"},undefined,status,false,traffic)).toBe("Uploading encrypted data");
  status.waitingForMemory=[];
  status.documentErrors=["older"];
  expect(syncSummary(status,false,traffic)).toBe("Document error");
  expect(writeStage(write,undefined,status,false,traffic)).toContain("waiting for a document");
  expect(writeStage({...write,space:"current"},undefined,status,false,traffic)).toBe("Uploading encrypted data");
  status.documentErrors=[];
  status.storageFull=true;
  expect(syncSummary(status,false,traffic)).toBe("Storage full");
  expect(writeStage(write,undefined,status,false,traffic)).toContain("waiting for free storage");
  status.storageFull=false;
  status.historyIncomplete=["older"];
  expect(needsAttention(status)).toBe(true);
  expect(syncSummary(status,false,traffic)).toBe("Uploading");
  expect(writeStage(write,undefined,status,false,traffic)).toBe("Uploading encrypted data");
  traffic.uploading=0;
  status.pending=0;
  expect(syncSummary(status,false,traffic)).toBe("History incomplete");
  status.historyIncomplete=[];
  expect(needsAttention(status)).toBe(false);
  expect(syncSummary(status,false,traffic)).toBe("Synced");
});

test("a policy change pauses old tabs and keeps a queued file through the update",async({drive,page,browser})=>{
  const previous=process.env.DRIVE_TEST_OLDER_READER;
  test.skip(!previous,"Set DRIVE_TEST_OLDER_READER to the compatibility build described in drive-verification.md.");
  await register(page,drive.setup);
  await add(page,"Sample.txt","check the update");
  await sync(page);
  const waiting=await browser.newContext();
  const idle=await browser.newContext();
  const name="Survey notes.txt";
  const text="We reached the north ridge shortly before sunrise.";
  try {
    await drive.stop();
    await drive.start(false,previous);
    // The paired readers use an older engine. Leave the owner's current
    // tab open at the same origin throughout the release change.
    const older=await idle.newPage();
    await pair(page,older,drive.origin);
    const tab=await idle.newPage();
    await openSetup(tab,drive.origin);
    const writer=await waiting.newPage();
    await pair(page,writer,drive.origin,"robin","Field laptop");
    for(const client of [older,tab,writer]) await expect(open(client,"Sample.txt")).toBeVisible();
    // Close the writer before restarting the host so the upgraded policy
    // is already signed when the writer reconnects.
    await drive.stop();
    await add(writer,name,text);
    await button(writer,"Sync details").click();
    await expect(dialog(writer)).toContainText(name);
    await writer.close();
    await drive.start(false,previous);
    await sync(page);
    await action(page,"Sample.txt","Move to trash");
    await button(page,"Move to trash").click();
    await expect(open(page,"Sample.txt")).toHaveCount(0);
    await button(page,"Trash").click();
    await button(page,"Empty trash").click();
    await expect(dialog(page)).toContainText("1 item will be deleted forever");
    await dialog(page).getByRole("button",{name:"Empty trash",exact:true}).click();
    await expect(heading(page,"Trash is empty")).toBeVisible();
    await sync(page);
    await button(page,"My drive").click();
    for(const client of [older,tab]) {
      await expect(client.locator("#sync-status")).toHaveText("Update Drive",{timeout:30000});
      await button(client,"Review update").click();
      await expect(dialog(client)).toContainText("This space needs a newer version");
      await expect(dialog(client)).toContainText("No pending changes");
      await expect(dialog(client)).toContainText("close the other Drive tab");
      await expect(button(client,"Retry sync")).toHaveCount(0);
      await button(client,"Close").click();
    }
    const restored=await waiting.newPage();
    await openSetup(restored,drive.origin);
    await credentials(restored,"robin",false);
    await expect(restored.locator("#sync-status")).toHaveText("Update Drive");
    await button(restored,"Sync details").click();
    await expect(dialog(restored)).toContainText(name);
    await expect(dialog(restored)).toContainText("Saved on this device");
    const draft=await bytes(restored,()=>button(restored,"Export").click());
    expect(draft.data.toString()).toBe(text);
    await screenshot(restored,"update-draft");
    await restored.setViewportSize({width:390,height:844});
    await screenshot(restored,"update-draft-mobile");
    await drive.stop();
    await drive.start(false);
    await older.close();
    await reloadDocument(tab);
    // This tab still has a local draft. Declining the warning must leave
    // it available, and a second click must still be able to reload.
    const reload=button(restored,"Reload Drive");
    await answerReload(reload,"cancel");
    await expect(dialog(restored)).toContainText(name);
    const kept=await bytes(restored,()=>button(restored,"Export").click());
    expect(kept.data.toString()).toBe(text);
    await answerReload(reload,"reload");
    for(const current of [tab,restored,page]){
      await expect(open(current,name)).toBeVisible({timeout:30000});
      await expect(current.locator("#sync-status")).toHaveText("Synced");
      await expect(open(current,"Sample.txt")).toHaveCount(0);
    }
    const result=await bytes(page,()=>action(page,name,"Download"));
    expect(result.data.toString()).toBe(text);
  } finally {
    await idle.close();
    await waiting.close();
  }
});
