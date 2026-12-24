import { randomBytes } from "node:crypto";
import { copyFile, mkdir, mkdtemp, readFile, rename, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import type { Page } from "@playwright/test";
import { diagnose, expect, inspectWorker, type Instance, register, test } from "./fixtures";
import { action, button, bytes, dialog, field, heading, open, screenshot } from "./actions";

test.skip(process.platform!=="linux","Native host libraries require Linux.");

async function configure(page:Page,drive:Instance,base:string,history="full"){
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
    "scan_seconds=5","history="+JSON.stringify(history),
    "",
  ].join("\n"));
  drive.environment.FSYNC_FILESYSTEM_SPACES_FILE=path;
  await drive.start(false);
  await page.reload();
  await button(page,"Field archive").click();
  await expect(heading(page,"Field archive")).toBeVisible();
  await expect(open(page,"Sailing notes.md")).toBeVisible();
  return root;
}

test("native folder, browser edits, outside changes and copy on conflict",async({page,drive})=>{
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
    await expect(page.getByText("End-to-end encrypted",{exact:true})).toBeVisible();
    await expect(open(page,"Guide.md")).toHaveCount(0);
    await page.goBack();
    await expect(open(page,"Guide.md")).toBeVisible();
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

test("interrupted native upload verifies the saved prefix before resuming on refresh",async({page,drive,context})=>{
  const base=await mkdtemp(join(tmpdir(),"drive-library-"));
  try{
    await inspectWorker(page);
    const root=await configure(page,drive,base);
    const size=4*1024*1024;
    const payload=randomBytes(2*size+155);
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
    await expect(pending).toBeVisible({timeout:10_000});
    expect(offsets).toEqual([0]);
    await expect(open(page,name)).toHaveCount(0);
    await page.reload();
    await button(page,"Field archive").click();
    await expect(pending).toContainText(name);
    await screenshot(page,"native-resume");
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
    expect(offsets).toEqual([0,size,2*size]);
    expect((await readFile(join(root,name))).equals(payload)).toBe(true);
    await writeFile(join(root,"~$journal.xlsx"),"temporary");
    await button(page,"My drive").click();
    await button(page,"Field archive").click();
    await page.getByText("Skipped 1 entry",{exact:true}).click();
    await expect(page.getByText("~$journal.xlsx")).toBeVisible();
    await expect(open(page,"~$journal.xlsx")).toHaveCount(0);
  }finally{await drive.stop();await rm(base,{recursive:true,force:true});}
});
