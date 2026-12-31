import { mkdir, writeFile } from "node:fs/promises";
import { randomBytes } from "node:crypto";
import { join } from "node:path";
import { inspectWorker, expect, openLink, openSetup, register, test } from "./fixtures";
import type { Page } from "@playwright/test";
import { action, add, button, bytes, createLink, dialog, edit, field, heading, newFolder, open, screenshot, sync } from "./actions";

declare global { interface Window { previewVersions:(string|undefined)[] } }

test("retrying a nested upload merges folders, skips duplicates and never crosses a mount",async ({drive,page},info) => {
  await register(page,drive.setup,"taylor");
  const folder = info.outputPath("Drafts");
  await mkdir(join(folder,"Notes"),{recursive:true});
  await writeFile(join(folder,"Notes","one.txt"),"first");
  const input = field(page,"Select folder to upload");
  await input.setInputFiles(folder);
  await expect(open(page,"Drafts")).toBeVisible();
  await sync(page);
  await writeFile(join(folder,"Notes","one.txt"),"do not replace");
  await writeFile(join(folder,"Notes","two.txt"),"second");
  await input.setInputFiles(folder);
  await expect(page.getByRole("alert")).toContainText("1 file was skipped");
  await page.locator("summary").filter({hasText:"skipped"}).click();
  await expect(page.getByRole("alert")).toContainText("Drafts/Notes/one.txt");
  await button(page,"Dismiss skipped files").click();
  await open(page,"Drafts").click();
  await open(page,"Notes").click();
  for (const [name,text] of [["one.txt","first"],["two.txt","second"]]) {
    expect((await bytes(page,() => action(page,name,"Download"))).data.toString()).toBe(text);
  }
  await button(page,"My drive").first().click();
  await action(page,"Drafts","Share");
  await button(page,"Create view-only link").click();
  await button(page,"Done").click();
  await writeFile(join(folder,"three.txt"),"private");
  await input.setInputFiles(folder);
  await expect(page.getByRole("alert")).toContainText("3 files were skipped");
  await expect(page.getByRole("alert")).toContainText("Cannot merge into Drafts");
  await open(page,"Drafts").click();
  await expect(heading(page,"Drafts")).toBeVisible();
  await expect(open(page,"three.txt")).toHaveCount(0);
});

test("the editor preserves BOM and CRLF and rejects lossy saves",async ({drive,page}) => {
  await register(page,drive.setup,"avery");
  await add(page,"trip.csv","\ufeffA,B\r\n1,2\r\n","text/csv");
  await edit(page,"trip.csv","A,B\n2,3\n");
  const edited = await bytes(page,() => action(page,"trip.csv","Download"));
  expect(edited.data.equals(Buffer.from("\ufeffA,B\r\n2,3\r\n"))).toBe(true);
  await add(page,"latin1.txt",Buffer.from([0x63,0x61,0x66,0xe9]));
  await open(page,"latin1.txt").click();
  await expect(dialog(page)).toContainText("UTF-8");
  await expect(button(page,"Edit")).toHaveCount(0);
  await button(page,"Close").click();
  await add(page,"mixed.txt","A\r\nB\nC\r");
  await open(page,"mixed.txt").click();
  await expect(dialog(page)).toContainText("mixed line endings");
  await expect(button(page,"Edit")).toHaveCount(0);
  await button(page,"Close").click();
  await add(page,"sample.html","<b>only text</b>","text/html");
  await open(page,"sample.html").click();
  await expect(dialog(page).locator("pre")).toHaveText("<b>only text</b>");
  await expect(dialog(page).locator("pre b")).toHaveCount(0);
});

test("a dirty editor survives Escape and asks before discarding",async ({drive,page}) => {
  await register(page,drive.setup,"jules");
  await add(page,"Notes.txt","Before");
  await open(page,"Notes.txt").click();
  await button(page,"Edit").click();
  const contents = field(page,"Contents");
  await contents.fill("An unfinished draft");
  await page.keyboard.press("Escape");
  await expect(heading(page,"Discard your edits?")).toBeVisible();
  await button(page,"Keep editing").click();
  await expect(contents).toHaveValue("An unfinished draft");
  await page.mouse.click(5,5);
  await button(page,"Discard edits").click();
  await expect(dialog(page)).toHaveCount(0);
  expect((await bytes(page,() => action(page,"Notes.txt","Download"))).data.toString()).toBe("Before");
});

test("a slow upload leaves navigation and pending file export responsive",async ({drive,page,context}) => {
  await inspectWorker(page);
  await register(page,drive.setup,"kai");
  await newFolder(page,"Other folder");
  await sync(page);
  let resume!: () => void;
  const gate = new Promise<void>(done => resume = done);
  let stalled = false;
  await context.route("**/chunks?reservation=*",async route => {
    stalled = true;
    await gate;
    await route.continue();
  });
  try {
    const data = randomBytes(750_000);
    await add(page,"field-work.bin",data,"application/octet-stream");
    await expect.poll(() => stalled).toBe(true);
    await button(page,"Sync now").click();
    await open(page,"Other folder").click();
    await expect(heading(page,"Other folder")).toBeVisible({timeout:3500});
    await button(page,"Sync details").click();
    await expect(button(page,"Export")).toBeEnabled({timeout:3500});
    const activity = dialog(page).getByRole("region",{name:"Sync activity"});
    await expect(activity.getByRole("status")).toHaveText("Uploading");
    await expect(page.locator("#sync-status")).toHaveText("Uploading");
    await expect(activity).toContainText("Measuring…");
    await expect(activity).toContainText("remaining");
    await expect(dialog(page)).not.toContainText("Waiting to sync");
    const saved = await bytes(page,() => button(page,"Export").click());
    expect(saved.name).toBe("field-work.bin");
    expect(saved.data.equals(data)).toBe(true);
    await screenshot(page,"pending");
  } finally { resume(); }
  await expect(dialog(page)).toContainText("No pending changes");
  const activity = dialog(page).getByRole("region",{name:"Sync activity"});
  await expect(activity).toContainText(/KB\/s|MB\/s/);
  await expect(activity).toContainText("Last successful check");
  await expect(activity.getByRole("status")).toHaveText("Synced");
  await screenshot(page,"transfer-complete");
  await expect(activity).not.toContainText(/B\/s/);
  await expect(activity).toContainText(/KB sent/);
  await button(page,"Close").click();
  await expect(button(page,"Sync now")).toBeEnabled();
  await sync(page);
});

test("Back while creating a file or folder cannot redirect the write",async ({drive,page}) => {
  await register(page,drive.setup,"sage");
  await newFolder(page,"Earlier folder");
  for (const note of [true,false]) {
    await open(page,"Earlier folder").click();
    await expect(heading(page,"Earlier folder")).toBeVisible();
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await expect(heading(page,"My drive")).toBeVisible();
    if (note) {
      await button(page,"More upload options").click();
      await page.getByRole("menuitem",{name:"New text file"}).click();
      await field(page,"Name").fill("private.txt");
      await field(page,"Contents").fill("Notes for myself");
    } else {
      await button(page,"New folder").click();
      await field(page,"Folder name").fill("Private");
    }
    await page.goBack();
    await expect(page.locator("main h1")).toHaveText("Earlier folder");
    await expect(dialog(page)).toContainText("My drive");
    await button(page,note ? "Create file" : "Create folder").click();
    await expect(dialog(page)).toHaveCount(0);
    const name = note ? "private.txt" : "Private";
    await sync(page);
    await expect(open(page,name)).toHaveCount(0);
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await expect(open(page,name)).toBeVisible();
  }
});

async function allowWorkerCrash(page:Page) {
  await inspectWorker(page);
  // Simulate a fatal dedicated-worker error after a session opens.
  await page.addInitScript(() => {
    const NativeWorker = window.Worker;
    window.Worker = class extends NativeWorker {
      constructor(...args:ConstructorParameters<typeof Worker>) {
        super(...args);
        window.addEventListener("fail-drive-worker",() => this.dispatchEvent(new Event("error")),{once:true});
      }
    };
  });
}

test("a worker failure lets a viewer retry without putting the shared link back in the URL",async ({drive,page,context}) => {
  await register(page,drive.setup,"inez");
  await add(page,"shared.txt","Trip plans");
  const viewer=await context.newPage();
  await allowWorkerCrash(viewer);
  await openLink(viewer,await createLink(page,"shared.txt"));
  const preview=viewer.getByRole("region",{name:"File preview"});
  await expect(preview).toContainText("Trip plans");
  await viewer.evaluate(()=>window.dispatchEvent(new Event("fail-drive-worker")));
  await expect(heading(viewer,"Link unavailable")).toBeVisible();
  await expect(preview).toHaveCount(0);
  expect(new URL(viewer.url()).hash).toBe("");
  const retry=button(viewer,"Try again");
  await expect(retry).toBeVisible({timeout:3000});
  await retry.click();
  await expect(preview).toContainText("Trip plans");
  expect(new URL(viewer.url()).hash).toBe("");
});

test("a worker failure locks the replica but the current draft can be rescued",async ({drive,page}) => {
  await allowWorkerCrash(page);
  await register(page,drive.setup,"austin");
  await add(page,"memo.txt","old");
  await open(page,"memo.txt").click();
  await button(page,"Edit").click();
  const draft = "An unfinished note about the next trip";
  await field(page,"Contents").fill(draft);
  await page.evaluate(() => window.dispatchEvent(new Event("fail-drive-worker")));
  await expect(heading(page,"Save your draft")).toBeVisible();
  await expect(heading(page,"My drive")).toHaveCount(0);
  const rescued = await bytes(page,() => button(page,"Download draft").click());
  expect(rescued.name).toBe("memo.txt");
  expect(rescued.data.toString()).toBe(draft);
  await screenshot(page,"draft");
  await button(page,"Return to sign in").click();
  await button(page,"Clear draft").click();
  await expect(button(page,"Sign in")).toBeVisible();
});

test("a text preview follows another tab until editing starts",async ({drive,page,context}) => {
  test.skip(!await page.evaluate(()=>typeof SharedWorker==="function"),"Requires shared workers");
  await register(page,drive.setup,"notebook");
  await add(page,"Log.txt","First draft");
  await sync(page);
  const other=await context.newPage();
  await openSetup(other,drive.origin);
  await expect(open(other,"Log.txt")).toBeVisible();
  await open(page,"Log.txt").click();
  await expect(dialog(page).locator("pre")).toHaveText("First draft");
  await edit(other,"Log.txt","Second draft");
  await expect(dialog(page).locator("pre")).toHaveText("Second draft");

  await button(page,"Edit").click();
  const contents=field(page,"Contents");
  await expect(contents).toHaveValue("Second draft");
  await contents.fill("My changes");
  await edit(other,"Log.txt","Third draft");
  // Wait until this tab has also received the newer listing.
  await newFolder(other,"New folder");
  await expect(page.locator('[aria-label="Open New folder"]')).toBeAttached();
  await expect(contents).toHaveValue("My changes");
  await button(page,"Save version").click();
  await expect(dialog(page).getByRole("alert")).toContainText(/reopen|changed/i);
  await expect(contents).toHaveValue("My changes");
  await open(other,"Log.txt").click();
  await expect(dialog(other).locator("pre")).toHaveText("Third draft");
});

test("a text preview reads the version it was listed with",async ({drive,page}) => {
  await page.addInitScript(() => {
    window.previewVersions = [];
    for (const proto of [Worker.prototype,MessagePort.prototype]) {
      proto.postMessage = new Proxy(proto.postMessage,{apply(send,receiver,args) {
        const [message] = args;
        if (message?.request?.op === "read" && message.preview === "previews") window.previewVersions.push(message.request.version);
        return Reflect.apply(send,receiver,args);
      }});
    }
  });
  await register(page,drive.setup,"quill");
  await add(page,"Log.txt","Morning");
  await open(page,"Log.txt").click();
  await expect(dialog(page).locator("pre")).toHaveText("Morning");
  await button(page,"Close").click();
  await edit(page,"Log.txt","Evening");
  await open(page,"Log.txt").click();
  await expect(dialog(page).locator("pre")).toHaveText("Evening");
  const versions = await page.evaluate(() => window.previewVersions);
  expect(versions).not.toContain(undefined);
  expect(new Set(versions).size).toBeGreaterThanOrEqual(2);
});
