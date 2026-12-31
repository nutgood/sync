import { unzipSync } from "fflate";
import { blank } from "../src/office/new";
import { randomBytes } from "node:crypto";
import { holdListings, observe, play } from "./preview-reads";
import { writeDocument } from "./pdf-fixture";
import { copyFile, mkdir, mkdtemp, readFile, rename, rm, stat, symlink, truncate, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import type { Page } from "@playwright/test";
import { diagnose, expect, inspectWorker, Instance, readableHome, openAdmin, openSetup, register, test } from "./fixtures";
import { action, button, bytes, choose, dialog, dropItems, field, heading, newFolder, open, screenshot } from "./actions";
import { relay } from "./benchmark/link";
import { receive } from "./benchmark/download";
import { fingerprints } from "./benchmark/verify";

test.skip(process.platform!=="linux","Native host libraries require Linux.");

async function configure(page:Page,drive:Instance,base:string,history="full",backend=drive.origin,scanSeconds=5){
  diagnose(page);
  await register(page,drive.setup,"freya");
  await expect(heading(page,"My drive")).toBeVisible();
  await expect(button(page,"Field archive")).toHaveCount(0);
  await button(page,"Devices").click();
  const id=(await dialog(page).locator("code.verify-code").innerText()).trim();
  expect(id).toMatch(/^[\da-f]{64}$/i);
  await button(page,"Close").click();
  await drive.stop();
  const root=join(base,"files");
  await mkdir(root);
  await mkdir(join(root,"Itineraries"));
  await mkdir(join(root,"Photo selects"));
  await writeFile(join(root,"Sailing notes.md"),"# Sailing notes\n\nLaunch before the afternoon wind.\n");
  await writeFile(join(root,"Provisions.csv"),"Item,Count,Unit\nOranges,8,each\nWater,12,litres\n");
  await copyFile(resolve("src/art/rowboat.jpg"),join(root,"Morning at the lake.jpg"));
  await copyFile(resolve("src/art/flight.webp"),join(root,"From the ridge.webp"));
  const path=join(base,"libraries.toml");
  await writeFile(path,[
    "index_directory="+JSON.stringify(join(base,"index")),
    "[[space]]",'id="field"','name="Field archive"',
    "owner="+JSON.stringify(id),"root="+JSON.stringify(root),"state="+JSON.stringify(join(base,"private")),
    "scan_seconds="+scanSeconds,"history="+JSON.stringify(history),
    "",
  ].join("\n"));
  drive.environment.FSYNC_FILESYSTEM_SPACES_FILE=path;
  drive.origin=backend;
  await drive.start(false);
  await page.reload();
  await button(page,"Field archive").click();
  await expect(heading(page,"Field archive")).toBeVisible();
  await expect(open(page,"Sailing notes.md")).toBeVisible();
  return root;
}

test("a drop keeps its original library folder while the browser reads the selection",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try {
    const root=await configure(page,drive,base);
    await dropItems(page,true,true);
    const warns=()=>page.evaluate(()=>!window.dispatchEvent(new Event("beforeunload",{cancelable:true})));
    const guarded=await warns();
    await open(page,"Itineraries").click();
    await expect(heading(page,"Itineraries")).toBeVisible();
    const reading=await page.getByText("Reading selection…").isVisible();
    await page.evaluate(()=>window.dispatchEvent(new Event("release-drop")));
    await expect.poll(()=>readFile(join(root,"Coast.txt"),"utf8").catch(()=>""),{timeout:5000}).toBe("Coast.txt");
    await expect(stat(join(root,"Itineraries","Coast.txt"))).rejects.toMatchObject({code:"ENOENT"});
    await expect(heading(page,"Itineraries")).toBeVisible();
    await page.getByText("1 file was skipped").click();
    await expect(page.locator(".skipped")).toContainText("Lost.txt");
    expect(guarded).toBe(true);
    expect(reading).toBe(true);
    await expect.poll(warns).toBe(false);
  } finally {await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("canceling a selection or leaving the library stops a delayed drop",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try {
    const root=await configure(page,drive,base);
    await dropItems(page,true,true);
    await button(page,"Cancel selection").click();
    await expect(page.getByText("Upload canceled. No files were sent.")).toBeVisible();
    await expect(button(page,"Upload")).toBeEnabled();
    // Start another read. A late callback must not start the old upload.
    await dropItems(page,true,true);
    await expect(button(page,"Cancel selection")).toBeVisible();
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await expect(heading(page,"My drive")).toBeVisible();
    await page.evaluate(()=>window.dispatchEvent(new Event("release-drop")));
    await button(page,"Field archive").click();
    await expect(open(page,"Sailing notes.md")).toBeVisible();
    await expect(open(page,"Coast.txt")).toHaveCount(0);
    await expect(stat(join(root,"Coast.txt"))).rejects.toMatchObject({code:"ENOENT"});
  } finally {await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a server library reports unreadable drops and uploads the other files",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    const root=await configure(page,drive,base);
    await dropItems(page,true);
    await expect(open(page,"Coast.txt")).toBeVisible();
    expect(await readFile(join(root,"Coast.txt"),"utf8")).toBe("Coast.txt");
    await page.getByText("1 file was skipped").click();
    await expect(page.locator(".skipped")).toContainText("Lost.txt — Could not read this item");
    await button(page,"Dismiss skipped files").click();
    await expect(page.getByText("1 file was skipped")).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("native folder, browser edits, outside changes and copy on conflict", {tag:"@home-profile"}, async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    const root=await configure(page,drive,base);
    await expect(page.getByText("End-to-end encrypted",{exact:true})).toHaveCount(0);
    await expect(button(page,"Unencrypted on server")).toBeVisible();
    await screenshot(page,"native-library");
    await page.setViewportSize({width:390,height:844});
    await expect(button(page,"Unencrypted on server")).toBeVisible();
    await screenshot(page,"native-mobile");
    await expect(page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).resolves.toBe(true);
    await page.setViewportSize({width:1360,height:880});
    await open(page,"Sailing notes.md").click();
    await expect(dialog(page).getByText("Launch before the afternoon wind.")).toBeVisible();
    await button(page,"Edit").click();
    await field(page,"File contents").fill("# Sailing notes\n\nFrom Drive");
    const original=join(root,"Sailing notes.md");
    await writeFile(original,"From another app");
    await button(page,"Save").click();
    await expect(heading(page,"Keep both files?")).toBeVisible();
    await screenshot(page,"native-conflict");
    await button(page,"Save a copy").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(open(page,"Sailing notes (copy).md")).toBeVisible();
    expect(await readFile(original,"utf8")).toBe("From another app");
    expect(await readFile(join(root,"Sailing notes (copy).md"),"utf8")).toContain("From Drive");
    await action(page,"Sailing notes.md","Version history");
    await expect(button(page,"Restore")).toBeVisible();
    await screenshot(page,"native-history");
    await button(page,"Restore").click();
    await button(page,"Restore version").click();
    await expect(dialog(page)).toHaveCount(0);
    expect(await readFile(original,"utf8")).toContain("Launch before");
    await rename(original,join(root,"Guide.md"));
    await expect(open(page,"Guide.md")).toBeVisible({timeout:18_000});
    await open(page,"Provisions.csv").click();
    await expect(dialog(page).getByText("Oranges")).toBeVisible();
    await button(page,"Close").click();
    await open(page,"Morning at the lake.jpg").click();
    await expect(dialog(page).locator("img")).toBeVisible();
    await button(page,"Close").click();
    await button(page,"My drive").click();
    await expect(heading(page,"My drive")).toBeVisible();
    const privacy = page.locator(".privacy");
    await expect(privacy).toBeVisible();
    await expect(privacy).toHaveText(readableHome ? "Server-readable" : "End-to-end encrypted");
    await expect(open(page,"Guide.md")).toHaveCount(0);
    await page.goBack();
    await expect(open(page,"Guide.md")).toBeVisible();
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("opening a small file protects its history before the background scan reaches it",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    const root=await configure(page,drive,base,"full",drive.origin,86400);
    // The directory's foreground capture pass is deliberately bounded.
    // Add the files together after the initial background scan.
    for(let i=0;i<24;i++)await writeFile(join(root,"Inbox-"+i+".txt"),"Sample");
    const name="West channel.md";
    const path=join(root,name);
    const original="Beacon before the storm.";
    await writeFile(path,original);
    await button(page,"Refresh library").click();
    await open(page,name).click();
    await expect(dialog(page).getByText(original)).toBeVisible();
    await button(page,"Close").click();
    await writeFile(path,"Updated by another application");
    await page.reload();
    await button(page,"Field archive").click();
    await open(page,name).click();
    await expect(dialog(page).getByText("Updated by another application")).toBeVisible();
    await button(page,"Close").click();
    await action(page,name,"Version history");
    await expect(button(page,"Restore")).toBeVisible();
    await button(page,"Restore").click();
    await button(page,"Restore version").click();
    await expect(dialog(page)).toHaveCount(0);
    expect(await readFile(path,"utf8")).toBe(original);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("native multipart upload, download, move, replace, restore and permanently discard",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    const root=await configure(page,drive,base,"managed");
    const payload=randomBytes(9*1024*1024+5);
    const name="Survey.bin";
    await field(page,"Upload library files").setInputFiles({name,mimeType:"application/octet-stream",buffer:payload});
    await expect(open(page,name)).toBeVisible();
    expect(payload.equals(await readFile(join(root,name)))).toBe(true);
    const saved=await bytes(page,()=>action(page,name,"Download"));
    expect(saved.data.equals(payload)).toBe(true);
    await button(page,"New folder").click();
    await field(page,"Folder name").fill("Measurements");
    await button(page,"Create folder").click();
    await expect(dialog(page)).toHaveCount(0);
    await action(page,name,"Move");
    await dialog(page).getByRole("button",{name:"Measurements"}).click();
    await button(page,"Move here").click();
    await expect(dialog(page)).toHaveCount(0);
    await open(page,"Measurements").click();
    await action(page,name,"Rename");
    await dialog(page).getByLabel("Name",{exact:true}).fill("Archive.bin");
    await button(page,"Rename").click();
    await expect(dialog(page)).toHaveCount(0);
    const path=join(root,"Measurements","Archive.bin");
    expect((await readFile(path)).equals(payload)).toBe(true);
    const choosing=page.waitForEvent("filechooser");
    await action(page,"Archive.bin","Upload new version");
    await (await choosing).setFiles({name:"update.bin",mimeType:"application/octet-stream",buffer:Buffer.from("revised")});
    await expect.poll(async()=> (await readFile(path)).length).toBe(7);
    await action(page,"Archive.bin","Version history");
    const before=await bytes(page,()=>button(page,"Download previous version").click());
    expect(before.data.equals(payload)).toBe(true);
    await button(page,"Done").click();
    await action(page,"Archive.bin","Move to trash");
    await button(page,"Move to trash").click();
    await expect(open(page,"Archive.bin")).toHaveCount(0);
    await button(page,"Library trash").click();
    await action(page,"Archive.bin","Restore");
    await button(page,"Restore").click();
    await expect(dialog(page)).toHaveCount(0);
    expect(await readFile(path,"utf8")).toBe("revised");
    await button(page,"Back to files").click();
    await action(page,"Measurements","Move to trash");
    await button(page,"Move to trash").click();
    await expect(open(page,"Measurements")).toHaveCount(0);
    await button(page,"Library trash").click();
    await button(page,"Empty trash").click();
    await button(page,"Delete permanently").click();
    await expect(heading(page,"Library trash is empty")).toBeVisible();
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a native download commits to disk only after every range of one revision arrives",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  let release!:()=>void;
  const gate=new Promise<void>(resolve=>release=resolve);
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base,"managed");
    test.skip(!await page.evaluate(()=>"showSaveFilePicker" in window),"Requires a streaming save picker");
    const name="Depth map.bin",path=join(root,name);
    const size=68*1024*1024+17;
    const payload=randomBytes(size);
    await writeFile(path,payload);
    await button(page,"Refresh library").click();
    await expect(open(page,name)).toBeVisible();
    const saved=await page.evaluateHandle(async name=>{
      const file=await (await navigator.storage.getDirectory()).getFileHandle(name,{create:true});
      const writer=await file.createWritable();
      await writer.write("Previous contents");
      await writer.close();
      Object.defineProperty(window,"showSaveFilePicker",{configurable:true,value:async()=>file});
      return file;
    },name);
    const original=async()=>expect(await saved.evaluate(async handle=>(await handle.getFile()).text())).toBe("Previous contents");
    let held=0,paused=true;
    let replace:Promise<void>|undefined;
    await context.route("**/v1/filesystem/field/read",async route=>{
      if(route.request().postDataJSON().offset===0)return route.continue();
      if(paused){
        held++;
        await gate;
        return route.abort().catch(()=>{});
      }
      // Change the host file between the first SDK part and the rest.
      await (replace??=writeFile(path,"A new revision"));
      return route.continue();
    });
    await action(page,name,"Download");
    await expect.poll(()=>held).toBeGreaterThan(0);
    await button(page,"Cancel transfer").click();
    await expect(button(page,"Cancel transfer")).toHaveCount(0);
    await original();
    paused=false;
    release();
    await action(page,name,"Download");
    await expect(page.getByRole("alert")).toContainText(/changed|no longer available/);
    await original();
    // Another range can still be in the handler when the first one fails.
    // Let it finish before removing the route and restoring the host file.
    await context.unrouteAll({behavior:"wait"});
    await writeFile(path,payload);
    // Refresh clears the conflict immediately. If the server is busy, the
    // old row stays visible until a later listing picks up the new revision.
    await Promise.all([
      page.waitForResponse(r=>r.url().endsWith("/v1/filesystem/field") && r.ok() &&
        r.request().postDataJSON()?.op==="list",{timeout:20_000}),
      button(page,"Refresh").click(),
    ]);
    await expect(page.getByText("Checking folder…")).toHaveCount(0);
    await expect(page.getByRole("alert")).toHaveCount(0);
    await receive(page,name,size,await fingerprints(path,size),30_000);
  }finally{release();await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a slow disk save in one tab does not hold up short downloads in another",async({page,context,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    const root=await configure(page,drive,base,"managed");
    test.skip(!await page.evaluate(()=>"SharedWorker" in window && "showSaveFilePicker" in window),"Requires shared workers and a save picker");
    const name="Long voyage.bin";
    await writeFile(join(root,name),"Sparse file");
    await truncate(join(root,name),72*1024*1024);
    await button(page,"Refresh library").click();
    const second=await context.newPage();
    await openSetup(second,drive.origin);
    await button(second,"Field archive").click();
    await expect(open(second,"Sailing notes.md")).toBeVisible();
    await page.evaluate(()=>{
      Object.defineProperty(window,"showSaveFilePicker",{configurable:true,value:async()=>({
        createWritable:async()=>new WritableStream({
          async write(){
            document.documentElement.dataset.writing="yes";
            await new Promise<void>(resolve=>window.addEventListener("resumeOutput",()=>resolve(),{once:true}));
          }
        }),
      })});
    });
    await action(page,name,"Download");
    await expect(page.locator("html")).toHaveAttribute("data-writing","yes");
    const small=await bytes(second,()=>action(second,"Sailing notes.md","Download"));
    expect(small.data.toString()).toContain("Launch before the afternoon wind.");
    await button(page,"Cancel transfer").click();
    await page.evaluate(()=>window.dispatchEvent(new Event("resumeOutput")));
    await expect(button(page,"Cancel transfer")).toHaveCount(0);
    await expect(page.getByRole("alert")).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a slow native upload leaves other edits responsive and active and queued transfers cancellable", async({context,page})=>{
  test.skip(!await page.evaluate(()=>"SharedWorker" in window),"Requires a shared writer");
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  const link=await relay();
  const server=new Instance([],{DRIVE_PUBLIC_URL:link.origin});
  try{
    server.origin=link.backend;
    await server.start(true);
    const root=await configure(page,server,base,"managed",link.backend);
    const second=await context.newPage();
    await second.addInitScript(()=>{
      const send=MessagePort.prototype.postMessage;
      MessagePort.prototype.postMessage=function(value:unknown,...args:unknown[]){
        if((value as {request?:{op:string}})?.request?.op==="filesystemPart")
          document.documentElement.dataset.staging="yes";
        Reflect.apply(send,this,[value,...args]);
      };
    });
    await openSetup(second,link.origin);
    await expect(heading(second,"My drive")).toBeVisible();
    const name="Large survey.bin";
    const file=join(base,name);
    await writeFile(file,randomBytes(64*1024*1024));
    const before=link.up.bytes;
    link.up.mbps=12;
    await field(page,"Upload library files").setInputFiles(file);
    await expect.poll(()=>link.up.bytes-before).toBeGreaterThan(750000);
    await newFolder(second,"While uploading");
    await expect(open(second,"While uploading")).toBeVisible();
    await button(second,"Field archive").click();
    await expect(open(second,"Sailing notes.md")).toBeVisible();
    const queued="Queued survey.bin";
    await field(second,"Upload library files").setInputFiles({
      name:queued,mimeType:"application/octet-stream",buffer:randomBytes(5*1024*1024)
    });
    await expect(second.locator("html")).toHaveAttribute("data-staging","yes");
    await button(second,"Cancel transfer").click();
    await expect(button(second,"Cancel transfer")).toHaveCount(0);
    await field(second,"Upload library files").setInputFiles({
      name:"Quick note.txt",mimeType:"text/plain",buffer:Buffer.from("Tide at noon")
    });
    await expect(open(second,"Quick note.txt")).toBeVisible({timeout:20_000});
    expect(await readFile(join(root,"Quick note.txt"),"utf8")).toBe("Tide at noon");
    await expect(button(page,"Cancel transfer")).toBeVisible();
    await button(page,"Cancel transfer").click();
    link.profile("local");
    await expect(button(page,"Cancel transfer")).toHaveCount(0);
    await page.reload();
    await button(page,"Field archive").click();
    await expect(open(page,"Sailing notes.md")).toBeVisible();
    await expect(page.getByRole("region",{name:"Unfinished uploads"})).toHaveCount(0);
    await expect(open(page,name)).toHaveCount(0);
    await expect(stat(join(root,queued))).rejects.toMatchObject({code:"ENOENT"});
    await expect(stat(join(root,name))).rejects.toMatchObject({code:"ENOENT"});
  }finally{link.close();await server.cleanup();await rm(base,{recursive:true,force:true});}
});

test("native transfers outlive a mid-flight bandwidth collapse in both directions",async({page})=>{
  test.skip(process.env.DRIVE_TEST_HANDOVER!=="1","Real HTTP deadlines take over two minutes");
  test.setTimeout(360_000);
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  const link=await relay();
  const server=new Instance([],{DRIVE_PUBLIC_URL:link.origin});
  const transfer=async(lane:typeof link.up,send:()=>Promise<void>)=>{
    link.profile("fiber");
    // Apply backpressure promptly when the line rate falls. Queuing a
    // whole 4 MiB body per socket would also stall the session probes.
    lane.maxQueued=128*1024;
    const start=lane.bytes;
    let slow=0,back=0;
    let restore:NodeJS.Timeout|undefined;
    const watch=setInterval(()=>{
      if(lane.bytes-start<6_000_000)return;
      clearInterval(watch);
      slow=lane.bytes-start;
      lane.mbps=0.75;
      restore=setTimeout(()=>{
        back=lane.bytes-start;
        link.profile("fiber");
      },72_000);
    },5);
    try{
      await send();
      expect(slow).toBeGreaterThanOrEqual(6_000_000);
      expect(back).toBeGreaterThan(slow);
      console.log({direction:lane===link.up?"upload":"download",slow,back,received:lane.bytes-start});
    }finally{
      clearInterval(watch);
      clearTimeout(restore);
      link.profile("local");
    }
  };
  try{
    server.origin=link.backend;
    await server.start(true);
    const root=await configure(page,server,base,"managed",link.backend);
    const name="Long crossing.bin", file=join(base,name);
    const size=80_000_000;
    const hashes=await fingerprints(file,size,true);
    await transfer(link.up,async()=>{
      await field(page,"Upload library files").setInputFiles(file);
      await expect(open(page,name)).toBeVisible({timeout:160_000});
    });
    expect(await fingerprints(join(root,name),size)).toEqual(hashes);
    await transfer(link.down,async()=>{await receive(page,name,size,hashes,160_000);});
    await expect(page.getByRole("alert")).toHaveCount(0);
  }finally{link.close();await server.cleanup();await rm(base,{recursive:true,force:true});}
});

test("a lost publication reply recovers its receipt even when cancel arrives late",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  let release!:()=>void;
  const gate=new Promise<void>(resolve=>release=resolve);
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    let replies=0,cancels=0;
    await context.route("**/v1/filesystem/field",async route=>{
      const op=route.request().postDataJSON()?.op;
      if(op==="cancel")cancels++;
      if(op!=="finish" || replies>=2)return route.continue();
      const response=await route.fetch();
      expect(response.ok()).toBe(true);
      replies++;
      await gate;
      return route.abort("failed");
    });
    const name="Tides.txt";
    await field(page,"Upload library files").setInputFiles({
      name,mimeType:"text/plain",buffer:Buffer.from("Afternoon")
    });
    await expect.poll(()=>replies).toBe(1);
    await button(page,"Cancel transfer").click();
    release();
    await expect(open(page,name)).toBeVisible();
    await expect(page.getByRole("alert")).toHaveCount(0);
    expect(replies).toBe(2);
    expect(cancels).toBe(0);
    expect(await readFile(join(root,name),"utf8")).toBe("Afternoon");
  }finally{release();await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("interrupted native upload verifies the saved prefix before resuming on refresh",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    const size=1024*1024;
    const payload=randomBytes(10*size+155);
    const name="Lake survey.dat";
    const file={name,mimeType:"application/octet-stream",buffer:payload};
    const offsets:number[]=[];
    let interrupt=true;
    await context.route("**/v1/filesystem/field/uploads/**",async route=>{
      const req=route.request();
      if(req.method()==="PUT"){
        const offset=Number(req.url().split("/").at(-1));
        if(interrupt && offset>=size)return route.abort("failed");
        offsets.push(offset);
      }
      return route.continue();
    });
    await field(page,"Upload library files").setInputFiles(file);
    const pending=page.getByRole("region",{name:"Unfinished uploads"});
    await expect(pending).toBeVisible({timeout:35_000});
    expect(offsets).toEqual([0]);
    await expect(open(page,name)).toHaveCount(0);
    await screenshot(page,"native-resume");
    // Simulate a listing which left the server before the first part
    // became durable. Resume must obtain a fresh position and verify it.
    let stale=0;
    await context.route("**/v1/filesystem/field",async route=>{
      if(route.request().postDataJSON()?.op!=="uploads")return route.continue();
      const response=await route.fetch();
      const json=await response.json();
      for(const row of json.uploads){
        if(row.name===name && row.offset===size){
          row.offset=0;
          stale++;
        }
      }
      return route.fulfill({response,json});
    });
    await page.reload();
    await button(page,"Field archive").click();
    await expect(pending).toContainText(name);
    expect(stale).toBeGreaterThan(0);
    await button(page,"Library storage").click();
    await expect(dialog(page).getByText("Reserved for uploads")).toBeVisible();
    await screenshot(page,"native-storage");
    await button(page,"Done").click();
    interrupt=false;
    const wrong=Buffer.from(payload);
    wrong[32770]^=1;
    const select=async(buffer:Buffer)=>{
      const chooser=page.waitForEvent("filechooser");
      await pending.getByRole("button",{name:"Resume"}).click();
      await (await chooser).setFiles({...file,buffer});
    };
    await select(wrong);
    await expect(pending.getByRole("alert")).toContainText("differs from the saved upload");
    expect(offsets).toEqual([0]);
    await expect(open(page,name)).toHaveCount(0);
    await select(payload);
    await expect(open(page,name)).toBeVisible();
    await expect(pending).toHaveCount(0);
    // Parts can vary in size and arrive out of order. No request should
    // resend a verified prefix or repeat a successful part.
    const boundaries=[...offsets].sort((a,b)=>a-b).concat(payload.length);
    expect(boundaries[1]).toBe(size);
    for(let i=1;i<boundaries.length;i++){
      const length=boundaries[i]-boundaries[i-1];
      expect(length).toBeGreaterThan(0);
      expect(length).toBeLessThanOrEqual(4*size);
    }
    expect((await readFile(join(root,name))).equals(payload)).toBe(true);
    await writeFile(join(root,"~$journal.xlsx"),"temporary");
    await button(page,"My drive").click();
    await button(page,"Field archive").click();
    await page.getByText("Skipped 1 entry",{exact:true}).click();
    await expect(page.getByText("~$journal.xlsx")).toBeVisible();
    await expect(open(page,"~$journal.xlsx")).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

async function createNativeOffice(page:Page,kind:string,name:string){
  await button(page,"More library actions").click();
  await choose(page,"New Office file");
  await page.getByRole("button",{name:new RegExp("^"+kind)}).click();
  await field(page,"Name").fill(name);
  await expect(dialog(page).getByText(/Anyone with access to the server storage can read this new OpenDocument file/)).toBeVisible();
  await button(page,"Create and edit").click();
}
function nativeXml(data:Buffer){
  return new TextDecoder().decode(unzipSync(data)["content.xml"]);
}

test("native Office uses the actual server folder for all three editors and preserves outside saves",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    drive.environment.DRIVE_OFFICE="ask";
    const root=await configure(page,drive,base);
    for(const [kind,name,fieldName,value] of [
      ["Document","Field report.odt","Paragraph 1","Morning readings at the estuary"],
      ["Spreadsheet","Readings.ods","A1","Oxygen"],
      ["Presentation","Expedition.odp","Text 1","A field guide to the lake"],
    ]){
      await createNativeOffice(page,kind,name);
      await expect(button(page,"Save")).toBeEnabled();
      await expect(dialog(page).getByText("Unencrypted on server",{exact:true})).toBeVisible();
      await expect(dialog(page).getByText("End-to-end encrypted")).toHaveCount(0);
      await expect(button(page,"Share file")).toHaveCount(0);
      await field(page,fieldName).fill(value);
      await button(page,"Save").click();
      await expect(dialog(page).getByText("Saved",{exact:true})).toBeVisible();
      expect(nativeXml(await readFile(join(root,name)))).toContain(value);
      await button(page,"Close file").click();
      await open(page,name).click();
      await expect(dialog(page).getByText(value,{exact:true})).toBeVisible();
      if(kind==="Document"){
        await button(page,"Version history").click();
        await expect(dialog(page)).toHaveAccessibleName("Version history");
        await button(page,"Done").click();
      }else await button(page,"Close file").click();
    }
    const name="Field report.odt";
    await open(page,name).click();
    await button(page,"Edit").click();
    const outside=Buffer.from(await blank("odt").arrayBuffer());
    await writeFile(join(root,name),outside);
    await field(page,"Paragraph 1").fill("From an open tab");
    await button(page,"Save").click();
    await expect(dialog(page).getByRole("alert")).toContainText("changed on the server");
    await screenshot(page,"native-office-conflict");
    await button(page,"Save a copy").click();
    await expect(dialog(page).getByText("Saved",{exact:true})).toBeVisible();
    expect((await readFile(join(root,name))).equals(outside)).toBe(true);
    const copy="Field report (copy).odt";
    expect(nativeXml(await readFile(join(root,copy)))).toContain("From an open tab");
    await field(page,"Paragraph 1").fill("Only the copy changes");
    await button(page,"Close file").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(open(page,copy)).toBeVisible();
    expect(nativeXml(await readFile(join(root,copy)))).toContain("Only the copy changes");
    expect((await readFile(join(root,name))).equals(outside)).toBe(true);
    await open(page,copy).click();
    await button(page,"Edit").click();
    await writeFile(join(root,copy),outside);
    await field(page,"Paragraph 1").fill("Discard me");
    await button(page,"Save").click();
    await button(page,"Discard edits").click();
    await button(page,"Discard changes").click();
    await expect(dialog(page)).toHaveCount(0);
    expect((await readFile(join(root,copy))).equals(outside)).toBe(true);
    await button(page,"My drive").click();
    await expect(heading(page,"My drive")).toBeVisible();
    await expect(open(page,name)).toHaveCount(0);
    await expect(open(page,copy)).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a native save whose reply was lost is confirmed before the next one",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  let lose=false,finished=0,cancels=0;
  try{
    await inspectWorker(page);
    drive.environment.DRIVE_OFFICE="ask";
    const root=await configure(page,drive,base);
    await context.route("**/v1/filesystem/field",async route=>{
      const op=route.request().postDataJSON()?.op;
      if(op==="cancel")cancels++;
      if(op!=="finish" || !lose)return route.continue();
      expect((await route.fetch()).ok()).toBe(true);
      finished++;
      return route.abort("failed");
    });
    const name="Lock log.odt";
    await createNativeOffice(page,"Document",name);
    await expect(button(page,"Save")).toBeEnabled();
    const listedSize=page.locator('.line:has([aria-label="Open Lock log.odt"]) .size');
    await expect(listedSize).toBeAttached();
    const initialSize=await listedSize.textContent();
    lose=true;
    // Make the first version large enough to change the rounded size in the list.
    await field(page,"Paragraph 1").fill("First reading "+Array.from({length:800},(_,i)=>i).join(" "));
    await button(page,"Save").click();
    const alert=dialog(page).getByRole("alert");
    await expect(alert).toContainText("Couldn’t confirm the save");
    // The server has the file, but this tab can't know that yet.
    expect(nativeXml(await readFile(join(root,name)))).toContain("First reading");
    expect(finished).toBeGreaterThanOrEqual(3);
    // Let the listing learn about the unconfirmed save. The editor still
    // has the original version, and the next listing may arrive much later.
    await page.evaluate(()=>document.dispatchEvent(new Event("visibilitychange")));
    await expect.poll(()=>listedSize.textContent()).not.toBe(initialSize);
    const resume=await holdListings(page);
    try{
      lose=false;
      await field(page,"Paragraph 1").fill("Second reading");
      await button(page,"Save").click();
      await expect(dialog(page).getByText("Saved",{exact:true})).toBeVisible();
      await expect(alert).toHaveCount(0);
      expect(nativeXml(await readFile(join(root,name)))).toContain("Second reading");
      expect(cancels).toBe(0);
      await expect(page.locator("html")).toHaveAttribute("data-listing","waiting");
      await button(page,"Close file").click();
      await open(page,name).click();
      await expect(dialog(page).getByText("Second reading",{exact:true})).toBeVisible();
    }finally{await resume();}
    await button(page,"Edit").click();
    // A change by someone else after a lost reply is still a conflict.
    lose=true;
    await field(page,"Paragraph 1").fill("Third reading");
    await button(page,"Save").click();
    await expect(alert).toContainText("Couldn’t confirm");
    const outside=Buffer.from(await blank("odt").arrayBuffer());
    await writeFile(join(root,name),outside);
    lose=false;
    await field(page,"Paragraph 1").fill("Fourth reading");
    await button(page,"Save").click();
    await expect(alert).toContainText("changed on the server");
    expect((await readFile(join(root,name))).equals(outside)).toBe(true);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("an interrupted native save after a lost reply still replaces the same file, and discarding drops its upload",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  let lose:"reply"|"upload"|"request"|undefined,interrupted=0;
  try{
    await inspectWorker(page);
    drive.environment.DRIVE_OFFICE="ask";
    const root=await configure(page,drive,base);
    await context.route("**/v1/filesystem/field",async route=>{
      const op=route.request().postDataJSON()?.op;
      if(op==="cancel" && lose==="upload"){interrupted++;return route.abort("failed");}
      if(op!=="finish" || !lose || lose==="upload")return route.continue();
      if(lose==="reply")expect((await route.fetch()).ok()).toBe(true);
      return route.abort("failed");
    });
    await context.route("**/v1/filesystem/field/uploads/**",route=>lose==="upload"?route.abort("failed"):route.continue());
    const name="Lock log.odt",path=join(root,name);
    const alert=dialog(page).getByRole("alert"),paragraph=field(page,"Paragraph 1");
    await createNativeOffice(page,"Document",name);
    await expect(button(page,"Save")).toBeEnabled();
    lose="reply";
    await paragraph.fill("First reading");
    await button(page,"Save").click();
    await expect(alert).toContainText("Couldn’t confirm");
    expect(nativeXml(await readFile(path))).toContain("First reading");
    lose="upload";
    await paragraph.fill("Second reading");
    await button(page,"Save").click();
    await expect.poll(()=>interrupted,{timeout:40_000}).toBeGreaterThan(0);
    await expect(alert).toContainText("Drive keeps trying");
    lose=undefined;
    // It saves itself, with nothing left behind.
    await expect(dialog(page).getByText("Saved",{exact:true})).toBeVisible({timeout:40_000});
    await expect(alert).toHaveCount(0);
    expect(nativeXml(await readFile(path))).toContain("Second reading");
    lose="request";
    await paragraph.fill("Never mind");
    await button(page,"Save").click();
    await expect(alert).toContainText("Couldn’t confirm");
    await button(page,"Discard edits").click();
    lose=undefined;
    const cancelled=page.waitForResponse(r=>r.request().postData()?.includes('"cancel"')===true);
    await button(page,"Discard changes").click();
    expect((await cancelled).ok()).toBe(true);
    await expect(open(page,name)).toBeVisible();
    await expect(page.getByRole("region",{name:"Unfinished uploads"})).toHaveCount(0);
    await expect(open(page,"Lock log (copy).odt")).toHaveCount(0);
    expect(nativeXml(await readFile(path))).toContain("Second reading");
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("retrying the same text after a lost save reply creates one version",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    let lose=true,parts=0;
    await context.route("**/v1/filesystem/field",async route=>{
      if(!lose||route.request().postDataJSON()?.op!=="finish")return route.continue();
      expect((await route.fetch()).ok()).toBe(true);
      return route.abort("failed");
    });
    await context.route("**/v1/filesystem/field/uploads/**",route=>{
      parts++;
      return route.continue();
    });
    await open(page,"Sailing notes.md").click();
    await button(page,"Edit").click();
    await field(page,"File contents").fill("The same draft");
    await button(page,"Save").click();
    await expect(dialog(page).getByRole("alert")).toContainText("Couldn’t confirm the save");
    expect(await readFile(join(root,"Sailing notes.md"),"utf8")).toBe("The same draft");
    lose=false;
    await button(page,"Save").click();
    await expect(dialog(page)).toHaveCount(0);
    expect(parts).toBe(1);
    await action(page,"Sailing notes.md","Version history");
    await expect(button(page,"Download previous version")).toHaveCount(1);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("text saves whose reply was lost are confirmed before the next one",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  // Drop a reply after the server acts on it, or the request before that.
  let lose:"reply"|"request"|"parts"|"session"|undefined,finishes=0;
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    await context.route("**/v1/filesystem/field",async route=>{
      const op=route.request().postDataJSON()?.op;
      if(!lose || (op!=="finish" && op!=="cancel"))return route.continue();
      if(op==="finish" && lose==="session" && finishes++)
        return route.fulfill({status:401,contentType:"application/problem+json",json:{
          type:"urn:fsync:error:unauthorized",code:"unauthorized",status:401,title:"Unauthorized",
        }});
      if(op==="finish" && lose!=="request")expect((await route.fetch()).ok()).toBe(true);
      return route.abort("failed");
    });
    await context.route("**/v1/filesystem/field/uploads/**",route=>lose==="parts"?route.abort("failed"):route.continue());
    const alert=dialog(page).getByRole("alert");
    const text=field(page,"File contents"),unfinished=page.getByRole("region",{name:"Unfinished uploads"});
    const saved=async()=>{
      await expect(dialog(page)).toHaveCount(0);
      await expect(unfinished).toHaveCount(0);
      // Saving also reloads the listing.
      await expect(page.getByText("Checking folder…")).toHaveCount(0);
    };
    const read=(name:string)=>readFile(join(root,name),"utf8");

    for(const fault of ["reply","request","parts","session"] as const){
      await open(page,"Sailing notes.md").click();
      await button(page,"Edit").click();
      await text.fill("First "+fault);
      lose=fault;
      await button(page,"Save").click();
      await expect(alert).toContainText("Couldn’t confirm the save",{timeout:40_000});
      if(fault==="session")await expect(alert).toContainText("Sign in again");
      expect(await read("Sailing notes.md")==="First "+fault).toBe(fault==="reply" || fault==="session");
      lose=undefined;
      await text.fill("Second "+fault);
      await button(page,"Save").click();
      await saved();
      expect(await read("Sailing notes.md")).toBe("Second "+fault);
    }

    // A new file keeps one copy, also when its name changes in between.
    for(const [first,second] of [["Log.md","Log.md"],["Draft.md","Harbour log.md"]]){
      await button(page,"More library actions").click();
      await choose(page,"New text file");
      await field(page,"File name").fill(first);
      await field(page,"Text").fill("Departed");
      lose="reply";
      await button(page,"Save file").click();
      await expect(alert).toContainText("Couldn’t confirm the save");
      expect(await read(first)).toBe("Departed");
      lose=undefined;
      await field(page,"File name").fill(second);
      await field(page,"Text").fill("Arrived");
      await button(page,"Save file").click();
      await saved();
      await expect(open(page,second)).toBeVisible();
      expect(await read(second)).toBe("Arrived");
    }
    await expect(open(page,"Draft.md")).toHaveCount(0);

    // Discarding the text also drops an upload that was never published.
    await open(page,"Sailing notes.md").click();
    await button(page,"Edit").click();
    await text.fill("Never mind");
    lose="request";
    await button(page,"Save").click();
    await expect(alert).toContainText("Couldn’t confirm the save");
    lose=undefined;
    await button(page,"Cancel").click();
    const cancelled=page.waitForResponse(r=>r.request().postData()?.includes('"cancel"')===true);
    await button(page,"Discard changes").click();
    expect((await cancelled).ok()).toBe(true);
    await saved();
    expect(await read("Sailing notes.md")).toBe("Second session");

    // Someone else's change after a lost reply is still a conflict.
    await open(page,"Sailing notes.md").click();
    await button(page,"Edit").click();
    await text.fill("Mine");
    lose="reply";
    await button(page,"Save").click();
    await expect(alert).toContainText("Couldn’t confirm the save");
    lose=undefined;
    await writeFile(join(root,"Sailing notes.md"),"Theirs");
    await button(page,"Save").click();
    await expect(heading(page,"Keep both files?")).toBeVisible();
    await button(page,"Save a copy").click();
    await saved();
    expect(await read("Sailing notes.md")).toBe("Theirs");
    expect(await read("Sailing notes (copy).md")).toBe("Mine");
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("an interrupted text save after a lost reply still replaces the same file",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  let lose:"reply"|"upload"|undefined,interrupted=0;
  try{
    await inspectWorker(page);
    const path=join(await configure(page,drive,base),"Sailing notes.md");
    await context.route("**/v1/filesystem/field",async route=>{
      const op=route.request().postDataJSON()?.op;
      if(op==="cancel" && lose==="upload"){interrupted++;return route.abort("failed");}
      if(op!=="finish" || lose!=="reply")return route.continue();
      expect((await route.fetch()).ok()).toBe(true);
      return route.abort("failed");
    });
    await context.route("**/v1/filesystem/field/uploads/**",route=>lose==="upload"?route.abort("failed"):route.continue());
    const alert=dialog(page).getByRole("alert"),text=field(page,"File contents");
    await open(page,"Sailing notes.md").click();
    await button(page,"Edit").click();
    lose="reply";
    await text.fill("First");
    await button(page,"Save").click();
    await expect(alert).toContainText("Couldn’t confirm the save");
    expect(await readFile(path,"utf8")).toBe("First");
    // The first save is confirmed before this upload breaks off.
    lose="upload";
    await text.fill("Second");
    await button(page,"Save").click();
    await expect.poll(()=>interrupted,{timeout:40_000}).toBeGreaterThan(0);
    await expect(alert).toContainText("Couldn’t confirm the save");
    lose=undefined;
    await text.fill("Third");
    await button(page,"Save").click();
    await expect(dialog(page)).toHaveCount(0);
    expect(await readFile(path,"utf8")).toBe("Third");
    await expect(open(page,"Sailing notes (copy).md")).toHaveCount(0);
    await expect(page.getByRole("region",{name:"Unfinished uploads"})).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a briefly busy server does not stop a folder upload",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    const source=join(base,"Voyage");
    await mkdir(join(source,"Charts"),{recursive:true});
    for(const name of ["1.txt","2.txt","3.txt","Charts/4.txt","Charts/5.txt"])await writeFile(join(source,name),name);
    const seen:Record<string,number[]>={begin:[],mkdir:[]};
    await context.route("**/v1/filesystem/field",async route=>{
      const calls=seen[route.request().postDataJSON()?.op];
      if(!calls)return route.continue();
      calls.push(performance.now());
      if(calls.length!==(calls===seen.begin?3:2))return route.continue();
      return route.fulfill({status:503,headers:{"retry-after":"2"}});
    });
    await field(page,"Upload library folder").setInputFiles(source);
    await expect(page.getByText("5 files saved to Field archive",{exact:true})).toBeVisible({timeout:30_000});
    await expect(page.getByRole("alert")).toHaveCount(0);
    for(const name of ["1.txt","2.txt","3.txt","Charts/4.txt","Charts/5.txt"])
      expect(await readFile(join(root,"Voyage",name),"utf8")).toBe(name);
    expect(seen.begin).toHaveLength(6);
    expect(seen.mkdir).toHaveLength(3);
    // The server asked for two seconds.
    expect(seen.begin[3]-seen.begin[2]).toBeGreaterThan(1900);
    expect(seen.mkdir[2]-seen.mkdir[1]).toBeGreaterThan(1900);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("reconnecting keeps the listing while the library is busy",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    await configure(page,drive,base);
    await action(page,"Sailing notes.md","Move");
    await button(page,"Itineraries").click();
    await expect(dialog(page).getByText("No subfolders")).toBeVisible();
    let busy=true;
    await context.route("**/v1/filesystem/field",route=>busy && route.request().postDataJSON()?.op==="list"
      ?route.fulfill({status:503}):route.continue());
    const discovered=page.waitForResponse(r=>r.url().endsWith("/v1/filesystem"));
    await page.evaluate(()=>window.dispatchEvent(new Event("online")));
    await (await discovered).finished();
    await expect(page.locator(".notice.banner.error")).toContainText("Can’t reach this library");
    await expect(open(page,"Sailing notes.md")).toBeVisible();
    // The destination chosen before the interruption is still selected.
    await expect(dialog(page).getByText("No subfolders")).toBeVisible();
    await button(page,"Cancel").click();
    await expect(open(page,"Sailing notes.md")).toBeVisible();
    busy=false;
    await expect(page.getByRole("alert")).toHaveCount(0,{timeout:20_000});
    await expect(open(page,"Sailing notes.md")).toBeVisible();
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("retrying a folder deletion after a lost reply reuses its receipt",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    let lose=true;
    const keys:string[]=[];
    await context.route("**/v1/filesystem/field",async route=>{
      if(route.request().postDataJSON()?.op!=="delete")return route.continue();
      keys.push(route.request().headers()["idempotency-key"]);
      if(!lose)return route.continue();
      expect((await route.fetch()).ok()).toBe(true);
      return route.abort("failed");
    });
    await action(page,"Itineraries","Move to trash");
    await button(page,"Move to trash").click();
    await expect(dialog(page).getByRole("alert")).toContainText("may still be moving");
    lose=false;
    await button(page,"Move to trash").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(stat(join(root,"Itineraries"))).rejects.toMatchObject({code:"ENOENT"});
    expect(keys.length).toBeGreaterThan(1);
    expect(keys[0]).toBeTruthy();
    expect(new Set(keys).size).toBe(1);
    await button(page,"Library trash").click();
    await action(page,"Itineraries","Restore");
    await button(page,"Restore").click();
    await expect(dialog(page)).toHaveCount(0);
    expect((await stat(join(root,"Itineraries"))).isDirectory()).toBe(true);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("restoring again after a lost reply waits for the first restore",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    const original=await readFile(join(root,"Sailing notes.md"),"utf8");
    await open(page,"Sailing notes.md").click();
    await button(page,"Edit").click();
    await field(page,"File contents").fill("Changed");
    await button(page,"Save").click();
    await expect(dialog(page)).toHaveCount(0);
    let lose=true;
    const keys=new Set<string>();
    await context.route("**/v1/filesystem/field",async route=>{
      if(route.request().postDataJSON()?.op!=="restore")return route.continue();
      keys.add(route.request().headers()["idempotency-key"]);
      if(!lose)return route.continue();
      expect((await route.fetch()).ok()).toBe(true);
      return route.abort("failed");
    });
    await action(page,"Sailing notes.md","Version history");
    await button(page,"Restore").click();
    await button(page,"Restore version").click();
    const alert=dialog(page).getByRole("alert");
    await expect(alert).toContainText("may still be restoring");
    lose=false;
    await button(page,"Restore version").click();
    await expect(dialog(page)).toHaveCount(0);
    expect(await readFile(join(root,"Sailing notes.md"),"utf8")).toBe(original);
    expect(keys.size).toBe(1);
    // One restore adds one version to the original and the edit.
    await action(page,"Sailing notes.md","Version history");
    await expect(button(page,"Download previous version")).toHaveCount(2);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a native document saves itself once the connection returns",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  let down=false,refused=0;
  try{
    await inspectWorker(page);
    drive.environment.DRIVE_OFFICE="ask";
    const root=await configure(page,drive,base);
    await context.route("**/v1/filesystem/**",route=>{
      if(!down)return route.continue();
      refused++;
      return route.abort("internetdisconnected");
    });
    const name="Lock log.odt";
    await createNativeOffice(page,"Document",name);
    await expect(button(page,"Save")).toBeEnabled();
    down=true;
    await field(page,"Paragraph 1").fill("Last reading of the day");
    await expect(dialog(page).getByRole("alert")).toContainText("Drive keeps trying",{timeout:30_000});
    expect(refused).toBeGreaterThan(0);
    // Not even a repeated save may publish while the user is deciding.
    const before=await readFile(join(root,name));
    await button(page,"Discard edits").click();
    await expect(page.getByText("The file on the server will stay as it is.")).toBeVisible();
    down=false;
    await page.evaluate(()=>window.dispatchEvent(new Event("online")));
    await page.waitForTimeout(6_000);
    expect((await readFile(join(root,name))).equals(before)).toBe(true);
    await button(page,"Keep editing").click();
    await expect(dialog(page).getByText("Saved",{exact:true})).toBeVisible();
    await expect(dialog(page).getByRole("alert")).toHaveCount(0);
    expect(nativeXml(await readFile(join(root,name)))).toContain("Last reading of the day");
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("native documents move from Quick edit into full Writer and back to the same file",async({page,drive,context,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror||browserName!=="chromium","Uses the verified Office mirror with worker WebGL");
  const base=await mkdtemp(join(tmpdir(),"drive-library-writer-"));
  let release!:()=>void;
  const held=new Promise<void>(resolve=>{release=resolve;});
  try{
    drive.environment.DRIVE_OFFICE=mirror!;
    await context.route("**/office/v1/assets/soffice.data",async route=>{await held;await route.continue();});
    const root=await configure(page,drive,base);
    await createNativeOffice(page,"Document","Lake log");
    await field(page,"Paragraph 1").fill("Survey of the estuary");
    release();
    await expect(button(page,"Open in Writer")).toBeEnabled({timeout:60_000});
    await button(page,"Open in Writer").click();
    const frame=page.frameLocator('iframe[title="Office editor"]');
    await expect(frame.locator("canvas")).toBeFocused({timeout:45_000});
    await page.keyboard.type("Spring ");
    await button(page,"Save").click();
    await expect(dialog(page).getByText("Saved",{exact:true})).toBeVisible();
    await screenshot(page,"native-writer");
    await button(page,"Close file").click();
    await expect(dialog(page)).toHaveCount(0);
    const name="Lake log.odt";
    expect(nativeXml(await readFile(join(root,name))).replace(/<[^>]+>/g,"")).toContain("Spring Survey of the estuary");
    await open(page,name).click();
    await expect(page.locator("dialog[open] canvas").first()).toBeVisible({timeout:30_000});
    await button(page,"File options").click();
    const pdf=await bytes(page,()=>button(page,"Export PDF").click());
    expect(pdf.data.subarray(0,5).toString()).toBe("%PDF-");
    await button(page,"Close file").click();
  }finally{release();await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a native document can be downloaded after Writer crashes",async({page,drive,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror||browserName!=="chromium","Uses the verified Office mirror with worker WebGL");
  const base=await mkdtemp(join(tmpdir(),"drive-library-crash-"));
  try{
    drive.environment.DRIVE_OFFICE=mirror!;
    await page.addInitScript(()=>{
      MessagePort.prototype.postMessage=new Proxy(MessagePort.prototype.postMessage,{
        apply(send,port,args){
          // Report a crash the way the engine frame does.
          if(args[0]?.op==="activate") Object.assign(window,{crash:()=>port.onmessage({data:{type:"failed"}})});
          return Reflect.apply(send,port,args);
        },
      });
    });
    const root=await configure(page,drive,base);
    await createNativeOffice(page,"Document","Lake log");
    const canvas=page.frameLocator('iframe[title="Office editor"]').locator("canvas");
    await expect(canvas).toBeFocused({timeout:60_000});
    // An outside change keeps the latest draft in this tab alone.
    const outside=Buffer.from(await blank("odt").arrayBuffer());
    const path=join(root,"Lake log.odt");
    await writeFile(path,outside);
    await page.keyboard.type("Water level");
    await button(page,"Save").click();
    const alert=dialog(page).getByRole("alert");
    await expect(alert).toContainText("changed on the server");
    await page.evaluate(()=>(window as unknown as {crash:()=>void}).crash());
    await expect(alert).toContainText("Download your latest changes before closing.");
    await expect(button(page,"Save a copy")).toHaveCount(0);
    const copy=await bytes(page,()=>button(page,"Download changes").click());
    expect(nativeXml(copy.data)).toContain("Water level");
    expect((await readFile(path)).equals(outside)).toBe(true);
    await button(page,"Close file").click();
    await button(page,"Discard changes").click();
    await expect(dialog(page)).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("admin shows configured library access without disclosing mounted paths or file names",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-admin-library-"));
  try{
    const key=randomBytes(32).toString("hex");
    const path=join(base,"operator");
    await writeFile(path,key+"\n",{mode:0o600});
    drive.environment.FSYNC_ADMIN_TOKEN_FILE=path;
    const root=await configure(page,drive,base,"managed");
    await openAdmin(page,drive.origin);
    await field(page,"Administrator key").fill(key);
    await button(page,"Sign in to admin").click();
    await expect(heading(page,"Overview")).toBeVisible();
    await page.getByRole("navigation",{name:"Administration"}).getByRole("link",{name:"Users"}).click();
    const account=page.waitForResponse(r=>/\/admin\/api\/users\/[0-9a-f]{64}$/.test(r.url()));
    await page.getByRole("link",{name:"Details for freya"}).click();
    const profile=await (await account).json();
    expect(profile.libraries).toEqual([{id:"field",name:"Field archive",history:"managed",access:"owner",keep:5}]);
    expect(JSON.stringify(profile)).not.toContain(root);
    expect(JSON.stringify(profile)).not.toContain("Sailing notes.md");
    const grants=page.getByRole("table",{name:"Filesystem libraries"});
    await expect(grants).toContainText("Field archive");
    await expect(grants).toContainText("Owner");
    await expect(grants).toContainText("Sync replacements");
    await expect(grants).toContainText("Until emptied");
    await expect(page.getByRole("table",{name:"Account namespaces"})).toContainText("org.fsync.drive");
    await expect(page.getByText("Unencrypted on server",{exact:true})).toBeVisible();
    await grants.evaluate(node=>node.scrollIntoView({block:"center"}));
    await screenshot(page,"native-admin");
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("native PDFs load by range and source files with old template suffixes remain editable",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-native-preview-"));
  try{
    await observe(page);
    const root=await configure(page,drive,base,"managed");
    writeDocument(join(root,"Survey.pdf"));
    await writeFile(join(root,"Flow.dot"),"digraph G { Oak -> Lake }");
    await writeFile(join(root,"Labels.pot"),'msgid "English"\nmsgstr ""\n');
    await button(page,"Refresh library").click();
    await open(page,"Survey.pdf").click();
    await expect(page.locator('canvas[aria-label="Page 1"]')).toBeVisible();
    const search=field(page,"Find in PDF");
    await search.fill("highest tide");
    await search.press("Enter");
    await expect(page.locator("article mark")).toHaveText("highest tide");
    await expect(field(page,"Go to page")).toHaveValue("3");
    const reads=await page.evaluate(()=>window.requestedRanges);
    expect(reads.length).toBeGreaterThan(1);
    expect(reads.every(r=>r && r[1]-r[0]<=4*1024*1024)).toBe(true);
    const bytes=reads.reduce((n,r)=>n+(r?r[1]-r[0]:0),0);
    expect(bytes).toBeLessThan(8*1024*1024);
    console.log(JSON.stringify({nativePdf:bytes,requests:reads.length}));
    await button(page,"Close file").click();
    for(const name of ["Flow.dot","Labels.pot"]){
      await open(page,name).click();
      await button(page,"Edit").click();
      const input=field(page,"File contents");
      const updated=(await input.inputValue())+"\n";
      await input.fill(updated);
      await button(page,"Save").click();
      await expect(dialog(page)).toHaveCount(0);
      expect(await readFile(join(root,name),"utf8")).toBe(updated);
    }
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("native video starts and seeks without downloading the entire file",async({page,drive})=>{
  const path=process.env.DRIVE_TEST_WEBM;
  test.skip(!path,"Set DRIVE_TEST_WEBM to a large seekable video");
  const base=await mkdtemp(join(tmpdir(),"drive-native-media-"));
  try{
    await observe(page);
    const root=await configure(page,drive,base,"managed");
    const size=(await stat(path!)).size;
    await copyFile(path!,join(root,"Waves.webm"));
    await button(page,"Refresh library").click();
    await open(page,"Waves.webm").click();
    await play(page,size);
    await screenshot(page,"native-video");
    await button(page,"Close").click();
    await expect(page.locator("video")).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("library migration reports ignored files before the owner disconnects",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-review-"));
  try {
    // Isolate the ignored entry. A full-history library can also block
    // migration while its first background snapshots are in progress.
    const root=await configure(page,drive,base,"managed");
    const ignored=join(root,".DS_Store");
    await writeFile(ignored,"private metadata");
    await button(page,"Library storage").click();
    await expect(dialog(page).getByText("Version history")).toBeVisible();
    await button(page,"Check migration").click();
    const check=page.getByRole("region",{name:"Migration check"});
    await expect(check).toContainText("Keep this library connected");
    await expect(check).toContainText("Ignored files or folders · 1");
    await expect(check).not.toContainText(".DS_Store");
    await expect(check).not.toContainText(root);
    expect(await readFile(ignored,"utf8")).toBe("private metadata");
    await screenshot(page,"library-review");
    await rm(ignored);
    await button(page,"Check migration again").click();
    await expect(check).toContainText("No migration blockers found");
    await button(page,"Back to storage").click();
    await button(page,"Done").click();
    await expect(open(page,"Sailing notes.md")).toBeVisible();
  } finally { await rm(base,{force:true,recursive:true}); }
});

test("a busy library keeps its listing and recovers without input",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    let busy=0,refused=0;
    await context.route("**/v1/filesystem/field",async route=>{
      if(route.request().postDataJSON()?.op!=="list" || !busy)return route.continue();
      busy--;
      refused++;
      return route.fulfill({status:503,headers:{"retry-after":"1"}});
    });
    busy=1;
    await writeFile(join(root,"Tides.txt"),"Afternoon");
    await expect(page.getByRole("alert")).toContainText("Can’t reach this library",{timeout:18_000});
    await expect(open(page,"Sailing notes.md")).toBeVisible();
    await expect(open(page,"Tides.txt")).toHaveCount(0);
    await expect(open(page,"Tides.txt")).toBeVisible({timeout:10_000});
    await expect(page.getByRole("alert")).toHaveCount(0);
    expect(refused).toBe(1);
    // A folder which never loaded has no listing to poll from.
    busy=2;
    await open(page,"Itineraries").click();
    await expect(page.getByRole("alert")).toBeVisible();
    await expect(heading(page,"This folder is empty")).toBeVisible({timeout:25_000});
    await expect(page.getByRole("alert")).toHaveCount(0);
    expect(refused).toBe(3);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a large folder opens while other folders change",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base,"managed");
    await Promise.all(Array.from({length:600},(_,i)=>writeFile(join(root,"Itineraries","Day "+i+".txt"),"Sail")));
    let lists=0,legacy=false;
    await context.route("**/v1/filesystem/field",async route=>{
      const body=route.request().postDataJSON();
      if(body?.op!=="list" || !body.parent)return route.continue();
      const response=await route.fetch(),reply=await response.json();
      // The server indexes something else between every two pages.
      lists++;
      if(body.after)reply.revision+=lists;
      if(legacy)delete reply.scope;
      return route.fulfill({response,json:reply});
    });
    const count=page.getByText("600 items",{exact:true});
    await open(page,"Itineraries").click();
    await expect(count).toBeVisible();
    expect(lists).toBe(3);
    // An older server cannot tell which folder changed. Show it anyway.
    await page.goBack();
    await expect(open(page,"Itineraries")).toBeVisible();
    lists=0;
    legacy=true;
    await open(page,"Itineraries").click();
    await expect(count).toBeVisible();
    expect(lists).toBe(7);
    // An import elsewhere does not reload this folder.
    const changes=()=>page.waitForResponse(r=>r.url().endsWith("/v1/filesystem/field") && r.request().postDataJSON()?.op==="changes",{timeout:20_000});
    await writeFile(join(root,"Photo selects","New.txt"),"Imported");
    for(let seen=0;!seen;)seen=(await (await changes()).json()).changes.length;
    await changes();
    expect(lists).toBe(7);
    await writeFile(join(root,"Itineraries","Extra.txt"),"Sail");
    await expect(page.getByText("601 items",{exact:true})).toBeVisible({timeout:20_000});
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("Back asks before it discards unsaved text in a library",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    const root=await configure(page,drive,base);
    const path=join(root,"Itineraries","Route.md");
    await writeFile(path,"Original");
    await open(page,"Itineraries").click();
    await open(page,"Route.md").click();
    // Without a change there is nothing to ask about.
    await button(page,"Edit").click();
    await page.goBack();
    await expect(dialog(page)).toHaveCount(0);
    await expect(heading(page,"Field archive")).toBeVisible();
    await page.goForward();
    await open(page,"Route.md").click();
    await button(page,"Edit").click();
    const text=field(page,"File contents");
    await text.fill("Past the lighthouse");
    for(let i=0;i<2;i++){
      await page.goBack();
      await expect(heading(page,"Discard your changes?")).toBeVisible();
      await button(page,"Keep editing").click();
      await expect(text).toHaveValue("Past the lighthouse");
    }
    await button(page,"Save").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(heading(page,"Itineraries")).toBeVisible();
    expect(await readFile(path,"utf8")).toBe("Past the lighthouse");
    await open(page,"Route.md").click();
    await button(page,"Edit").click();
    await text.fill("Never mind");
    await page.goBack();
    await button(page,"Discard changes").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(heading(page,"Field archive")).toBeVisible();
    // The history is intact in both directions.
    await page.goForward();
    await expect(heading(page,"Itineraries")).toBeVisible();
    await button(page,"More library actions").click();
    await choose(page,"New text file");
    await field(page,"Text").fill("A new note");
    await page.goBack();
    await button(page,"Keep editing").click();
    await button(page,"Save file").click();
    await expect(open(page,"Untitled.md")).toBeVisible();
    expect(await readFile(join(root,"Itineraries","Untitled.md"),"utf8")).toBe("A new note");
    expect(await readFile(path,"utf8")).toBe("Past the lighthouse");
    await page.goBack();
    await expect(heading(page,"Field archive")).toBeVisible();
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a refused library change says what to fix",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    await symlink(base,join(root,"Itineraries","Shortcut"));
    await action(page,"Itineraries","Move to trash");
    await button(page,"Move to trash").click();
    const alert=dialog(page).getByRole("alert");
    await expect(alert).toContainText("contains links");
    expect((await stat(join(root,"Itineraries"))).isDirectory()).toBe(true);
    await button(page,"Cancel").click();
    await button(page,"New folder").click();
    await field(page,"Folder name").fill(".DS_Store");
    await button(page,"Create folder").click();
    await expect(alert).toContainText("settings exclude that name");
    await button(page,"Cancel").click();
    // Another owner needs a second system account, and other limits need
    // very large folders. Use the server's replies.
    const kinds:Record<string,string>={begin:"file_owner",move:"folder_in_itself"};
    await context.route("**/v1/filesystem/field",async route=>{
      const kind=kinds[route.request().postDataJSON()?.op];
      if(!kind)return route.continue();
      return route.fulfill({status:400,contentType:"application/problem+json",json:{
        type:"urn:fsync:error:invalid_request:"+kind,code:"invalid_request",status:400,title:"Invalid request",
      }});
    });
    for(const [kind,text] of [["folder_in_itself","into itself"],["too_deep","nested too deeply"]]){
      kinds.move=kind;
      await action(page,"Itineraries","Rename");
      await field(page,"Name").fill("Routes");
      await button(page,"Rename").click();
      await expect(alert).toContainText(text);
      await button(page,"Cancel").click();
    }
    await open(page,"Sailing notes.md").click();
    await button(page,"Edit").click();
    await field(page,"File contents").fill("Changed");
    await button(page,"Save").click();
    await expect(alert).toContainText("keep this file’s owner");
    await expect(field(page,"File contents")).toHaveValue("Changed");
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a long migration check reports its progress until it completes",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-review-"));
  let release!:()=>void;
  const gate=new Promise<void>(resolve=>release=resolve);
  try{
    await inspectWorker(page);
    await configure(page,drive,base,"managed");
    let requests=0;
    await context.route("**/v1/filesystem/field",async route=>{
      if(route.request().postDataJSON()?.op!=="reviewMigration")return route.continue();
      const response=await route.fetch(),reply=await response.json();
      if(++requests===1)return route.fulfill({response,json:{...reply,running:true,blocked:true}});
      await gate;
      return route.fulfill({response,json:reply});
    });
    await button(page,"Library storage").click();
    await button(page,"Check migration").click();
    const check=page.getByRole("region",{name:"Migration check"});
    await expect(check).toContainText("checked so far");
    await expect(check).not.toContainText("Keep this library connected");
    await expect(button(page,"Check migration again")).toHaveCount(0);
    release();
    await expect(check).toContainText("No migration blockers found");
    expect(requests).toBe(2);
  }finally{release();await drive.stop();await rm(base,{recursive:true,force:true});}
});

test("a saved Office file reopens while the native folder is still refreshing",async({page,drive})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try {
    drive.environment.DRIVE_OFFICE="ask";
    const root=await configure(page,drive,base);
    const name="Routes.odp";
    await createNativeOffice(page,"Presentation",name);
    await expect(button(page,"Save")).toBeEnabled();
    await expect(page.locator('[aria-label="Open Routes.odp"]')).toBeAttached();
    const resume=await holdListings(page);
    try {
      await field(page,"Text 1").fill("Follow the river");
      await button(page,"Save").click();
      await expect(dialog(page).getByText("Saved",{exact:true})).toBeVisible();
      await expect(page.locator("html")).toHaveAttribute("data-listing","waiting");
      expect(nativeXml(await readFile(join(root,name)))).toContain("Follow the river");
      await button(page,"Close file").click();
      await open(page,name).click();
      await expect(dialog(page).getByText("Follow the river",{exact:true})).toBeVisible();
    } finally {await resume();}
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});
