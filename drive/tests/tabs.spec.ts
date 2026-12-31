import { randomBytes } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { expect, register, test, credentials, openSetup } from "./fixtures";
import { action, add, button, bytes, field, heading, newFolder, open, pair, screenshot, signOut, sync } from "./actions";
import type { BrowserContext, Page } from "@playwright/test";

async function join(context:BrowserContext, origin:string) {
  const tab = await context.newPage();
  await openSetup(tab,origin);
  await expect(heading(tab,"My drive")).toBeVisible();
  await expect(button(tab,"Upload")).toBeEnabled();
  return tab;
}

async function writers(page:Page) {
  return page.evaluate(async()=>{
    const {held}=await navigator.locks.query();
    return held?.filter(lock=>lock.name?.startsWith("drive-v1-")).length;
  });
}

test("concurrent tabs share a writer, preserve navigation and keep offline writes after the original closes",async({drive,page,context})=>{
  await register(page,drive.setup);
  await newFolder(page,"Fieldwork");
  await sync(page);
  const second=await join(context,drive.origin);
  await expect(open(second,"Fieldwork")).toBeVisible();
  expect(await writers(page)).toBe(1);
  await open(page,"Fieldwork").click();
  await expect(heading(page,"Fieldwork")).toBeVisible();
  await expect(heading(second,"My drive")).toBeVisible();
  await Promise.all([
    add(page,"Weather.md","Fog rolling in"),
    add(second,"Route.md","Start at the lighthouse"),
  ]);
  await expect(open(page,"Route.md")).toHaveCount(0);
  await expect(open(second,"Weather.md")).toHaveCount(0);
  await open(second,"Fieldwork").click();
  await expect(open(second,"Weather.md")).toBeVisible();
  await sync(page);
  await drive.stop();
  try {
    await Promise.all([newFolder(page,"Monday"),newFolder(second,"Tuesday")]);
    await expect(open(page,"Tuesday")).toBeVisible();
    await expect(open(second,"Monday")).toBeVisible();
    await page.close();
    await newFolder(second,"Wednesday");
    expect(await writers(second)).toBe(1);
  } finally {await drive.start(false);}
  await sync(second);
  const third=await join(context,drive.origin);
  await expect(open(third,"Route.md")).toBeVisible();
  await open(third,"Fieldwork").click();
  await expect(open(third,"Wednesday")).toBeVisible();
  await second.reload();
  await expect(open(second,"Route.md")).toBeVisible();
  await expect(heading(third,"Fieldwork")).toBeVisible();
  await screenshot(second,"tabs-root");
  await screenshot(third,"tabs-folder");
  await signOut(third);
  await expect(button(second,"Sign in")).toBeVisible();
  await second.reload();
  await expect(button(second,"Sign in")).toBeVisible();
  await expect.poll(()=>writers(second)).toBe(0);
  await credentials(second,"robin",false);
  await open(second,"Fieldwork").click();
  for (const file of ["Monday","Tuesday","Wednesday","Weather.md"]) await expect(open(second,file)).toBeVisible();
});

test("new tabs get independent responses, draft rescue on sign-out and simultaneous refresh",async({drive,page,context})=>{
  await register(page,drive.setup);
  const [a,b]=await Promise.all([join(context,drive.origin),join(context,drive.origin)]);
  await Promise.all([add(a,"North.txt","North"),add(b,"South.txt","South")]);
  await expect(open(a,"South.txt")).toBeVisible();
  await expect(open(b,"North.txt")).toBeVisible();
  await sync(page);
  await Promise.all([page.reload(),a.reload(),b.reload()]);
  for (const tab of [a,b,page]) await expect(open(tab,"South.txt")).toBeVisible();
  expect(await writers(page)).toBe(1);
  const [north,south]=await Promise.all([
    bytes(a,()=>action(a,"North.txt","Download")),
    bytes(b,()=>action(b,"South.txt","Download")),
  ]);
  expect(north.data.toString()).toBe("North");
  expect(south.data.toString()).toBe("South");
  await open(a,"South.txt").click();
  await button(a,"Edit").click();
  await field(a,"Contents").fill("Unsent local draft");
  await signOut(b);
  await expect(heading(a,"Save your draft")).toBeVisible();
  await expect(a.getByLabel("Unsaved text")).toHaveValue("Unsent local draft");
  await expect(button(page,"Sign in")).toBeVisible();
  await expect(heading(page,"Save your draft")).toHaveCount(0);
});

test("closing the source tab during encryption keeps the selection and peer transfer intact",async({drive,page,context,browser},info)=>{
  const name="Field archive.bin";
  const file=info.outputPath(name);
  const payload=randomBytes(48*1024*1024+117);
  await writeFile(file,payload);
  await register(page,drive.setup);
  const next=await join(context,drive.origin);
  const peer=await browser.newPage();
  try {
    await pair(page,peer,drive.origin);
    const index=info.outputPath("Index.txt");
    const indexText="Keep this file in the same batch";
    await writeFile(index,indexText);
    await field(page,"Select files to upload").setInputFiles([file,index]);
    await expect(next.locator(".transfer")).toContainText(name);
    await page.close();
    await expect(open(next,name)).toBeVisible({timeout:45_000});
    await expect(open(peer,name)).toBeVisible({timeout:45_000});
    await expect(open(peer,"Index.txt")).toBeVisible();
    const fileCopy=await bytes(peer,()=>action(peer,name,"Download"));
    expect(fileCopy.data.equals(payload)).toBe(true);
    const indexCopy=await bytes(peer,()=>action(peer,"Index.txt","Download"));
    expect(indexCopy.data.toString()).toBe(indexText);
    expect(await writers(next)).toBe(1);
  } finally { await peer.close(); }
});

test("idle tabs join on sign-in while different accounts and sign-outs stay isolated",async({drive,page,context})=>{
  const idle=await context.newPage();
  await openSetup(idle,drive.origin);
  await expect(button(idle,"Sign in")).toBeVisible();
  await register(page,drive.setup,"river");
  await expect(heading(idle,"My drive")).toBeVisible();
  await newFolder(page,"River files");
  await expect(open(idle,"River files")).toBeVisible();
  await sync(page);

  const other=await context.newPage();
  await register(other,drive.invite(),"willow");
  await newFolder(other,"Willow files");
  await sync(other);
  await expect(open(other,"River files")).toHaveCount(0);
  await expect(open(page,"Willow files")).toHaveCount(0);
  expect(await writers(page)).toBe(2);
  const choice=await context.newPage();
  await openSetup(choice,drive.origin);
  await expect(heading(choice,"Choose a drive")).toBeVisible();
  await screenshot(choice,"choose-drive");
  await choice.getByRole("button",{name:/willow/}).click();
  await expect(open(choice,"Willow files")).toBeVisible();
  await expect(open(choice,"River files")).toHaveCount(0);
  await page.reload();
  await expect(open(page,"River files")).toBeVisible();
  await signOut(choice);
  await expect(button(other,"Sign in")).toBeVisible();
  await expect(open(idle,"River files")).toBeVisible();
  await expect.poll(()=>writers(page)).toBe(1);
  await signOut(page);
  await expect(button(idle,"Sign in")).toBeVisible();
  await credentials(page,"river",false);
  await expect(open(idle,"River files")).toBeVisible();
  await expect(button(other,"Sign in")).toBeVisible();
  await expect(button(choice,"Sign in")).toBeVisible();
  await credentials(other,"willow",false);
  await expect(open(choice,"Willow files")).toBeVisible();
  await expect(open(page,"Willow files")).toHaveCount(0);
});

test("a dedicated worker and a newer shared worker cannot race the same replica",async({drive,page,context})=>{
  await page.addInitScript(()=>Object.defineProperty(window,"SharedWorker",{value:undefined}));
  await register(page,drive.setup);
  await newFolder(page,"Protected");
  await sync(page);
  const other=await context.newPage();
  await openSetup(other,drive.origin);
  await credentials(other,"robin",false);
  await expect(other.getByRole("alert")).toContainText("Another Drive session");
  expect(await writers(page)).toBe(1);
  await page.close();
  await credentials(other,"robin",false);
  await expect(open(other,"Protected")).toBeVisible();
});

test("concurrent downloads report progress only in the requesting tab",async({drive,page,context})=>{
  await context.addInitScript(()=>{
    const Base=window.SharedWorker;
    window.SharedWorker=class extends Base {
      constructor(...args:ConstructorParameters<typeof SharedWorker>){
        super(...args);
        this.port.addEventListener("message",({data})=>{
          const change=data.event;
          if(change?.type==="downloadProgress" && change.done===change.total){
            const log=document.documentElement.dataset;
            log.completed=(log.completed??"")+change.total+",";
          }
        });
      }
    };
  });
  await register(page,drive.setup);
  const left=randomBytes(810_000);
  const right=randomBytes(970_000);
  await add(page,"North.bin",left,"application/octet-stream");
  await add(page,"South.bin",right,"application/octet-stream");
  await sync(page);
  const [a,b]=await Promise.all([join(context,drive.origin),join(context,drive.origin)]);
  const [north,south]=await Promise.all([
    bytes(a,()=>action(a,"North.bin","Download")),
    bytes(b,()=>action(b,"South.bin","Download")),
  ]);
  expect(north.data.equals(left)).toBe(true);
  expect(south.data.equals(right)).toBe(true);
  const completed=(tab:Page)=>tab.locator("html").getAttribute("data-completed");
  expect(await completed(a)).toBe(left.length+",");
  expect(await completed(b)).toBe(right.length+",");
  expect(await completed(page)).toBeNull();
  const fresh=await join(context,drive.origin);
  expect(await completed(fresh)).toBeNull();
});
