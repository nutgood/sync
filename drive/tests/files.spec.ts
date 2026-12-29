import { randomBytes } from "node:crypto";
import { unzipSync } from "fflate";
import { diagnose, expect, register, test } from "./fixtures";
import { action, add, button, bytes, choose, dialog, edit, field, heading, newFolder, open, pair, screenshot, signOut, sync } from "./actions";
import { fromDrop } from "../src/model";

test("empty drive, real sample files, grid, list, mobile and folder download",async ({drive,page}) => {
  diagnose(page);
  await register(page,drive.setup);
  await expect(button(page,"Add sample files")).toBeVisible();
  await expect(page.getByRole("progressbar",{name:"Storage used"})).toBeVisible();
  await screenshot(page,"empty");
  await button(page,"Add sample files").click();
  await expect(open(page,"Travel plans")).toBeVisible();
  await expect(page.locator(".thumb img")).toHaveCount(2);
  await expect(page.locator(".sheet-mini")).toContainText("Estimated");
  await expect(page.locator(".toast")).toHaveCount(0);
  await expect(page.locator(".transfer")).toHaveCount(0);
  await expect(page.getByRole("alert")).toHaveCount(0);
  await screenshot(page,"library");
  await button(page,"List view").click();
  await expect(page.locator(".list .entry")).toHaveCount(8);
  await screenshot(page,"list");
  await button(page,"Grid view").click();
  const zip = await bytes(page,() => action(page,"Travel plans","Download ZIP"));
  const files = unzipSync(zip.data);
  expect(Buffer.from(files["Travel plans/Packing list.txt"]).toString()).toContain("Hiking boots");
  await open(page,"First light.jpg").click();
  await expect(dialog(page).getByRole("img")).toBeVisible();
  await screenshot(page,"preview");
  await button(page,"Close").click();
  await open(page,"Trip budget.csv").click();
  await expect(dialog(page).getByRole("cell",{name:"Rowboat"})).toBeVisible();
  await screenshot(page,"budget");
  await page.setViewportSize({width:390,height:844});
  await screenshot(page,"budget-mobile");
  await button(page,"Close").click();
  await screenshot(page,"mobile");
  for (const width of [390,320,768]) {
    await page.setViewportSize({width,height:844});
    expect(await page.locator(".scroller").evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    expect(await page.locator(".topbar").evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  }
  await page.setViewportSize({width:390,height:844});
  await open(page,"Travel plans").click();
  await expect(open(page,"Packing list.txt")).toBeVisible();
  await page.goBack();
  await expect(heading(page,"My drive")).toBeVisible();
  await button(page,"Open navigation").click();
  await button(page,"Starred").click();
  await expect(heading(page,"No starred items")).toBeVisible();
});

test("create, edit, version restore, rename, move, star, search and trash",async ({drive,page}) => {
  diagnose(page);
  await register(page,drive.setup);
  await newFolder(page,"Work");
  await button(page,"More upload options").click();
  await choose(page,"New text file");
  await field(page,"Name").fill("draft.txt");
  await page.getByRole("textbox",{name:"Contents",exact:true}).fill("First draft");
  await button(page,"Create file").click();
  await expect(open(page,"draft.txt")).toBeVisible();
  await sync(page);
  await edit(page,"draft.txt","Second draft");
  await sync(page);
  await action(page,"draft.txt","Version history");
  await expect(dialog(page).locator(".activity-row")).toHaveCount(2);
  await expect(dialog(page)).toContainText("Current version");
  await screenshot(page,"versions");
  await button(page,"Restore").click();
  await button(page,"Confirm restore").click();
  await expect(dialog(page)).toHaveCount(0);
  await sync(page);
  await open(page,"draft.txt").click();
  await expect(dialog(page).locator("pre")).toHaveText("First draft");
  await button(page,"Close").click();
  await action(page,"draft.txt","Rename");
  await field(page,"Name").fill("plan.txt");
  await button(page,"Rename").click();
  await action(page,"plan.txt","Add star");
  await expect(page.locator(".entry .starred")).toHaveCount(1);
  await action(page,"plan.txt","Move");
  await button(page,"Work").click();
  await button(page,"Move here").click();
  await expect(open(page,"plan.txt")).toHaveCount(0);
  await button(page,"Starred").click();
  await expect(open(page,"plan.txt")).toBeVisible();
  await field(page,"Search files and folders").fill("PLAN");
  await expect(heading(page,"Search results")).toBeVisible();
  await action(page,"plan.txt","Move to trash");
  await button(page,"Move to trash").click();
  await expect(open(page,"plan.txt")).toHaveCount(0);
  await button(page,"Trash").click();
  await action(page,"plan.txt","Restore");
  await expect(heading(page,"Trash is empty")).toBeVisible();
  await button(page,"My drive").click();
  await open(page,"Work").click();
  const file = await bytes(page,() => action(page,"plan.txt","Download"));
  expect(file.name).toBe("plan.txt");
  expect(file.data.toString()).toBe("First draft");
  await sync(page);
  await signOut(page);
  await expect(page.getByRole("alert")).toHaveCount(0);
});

test("empty and multi-chunk files, duplicate protection, selection and replacement",async ({drive,page}) => {
  diagnose(page);
  await register(page,drive.setup);
  const binary = randomBytes(9 * 1024 * 1024 + 117);
  const name = "テスト 🗂.bin";
  await add(page,name,binary,"application/octet-stream");
  await add(page,"zero.txt","");
  const result = await bytes(page,() => action(page,name,"Download"));
  expect(result.data.equals(binary)).toBe(true);
  expect((await bytes(page,() => action(page,"zero.txt","Download"))).data.length).toBe(0);
  await field(page,"Select files to upload").setInputFiles({name,mimeType:"text/plain",buffer:Buffer.from("duplicate")});
  await expect(page.getByRole("alert")).toBeVisible();
  await button(page,"Dismiss error").click();
  const replaced = randomBytes(22);
  const choosing = page.waitForEvent("filechooser");
  await action(page,name,"Upload new version");
  await (await choosing).setFiles({name:"else.bin",mimeType:"application/octet-stream",buffer:replaced});
  await expect(page.locator(".transfer")).toHaveCount(0);
  await sync(page);
  await field(page,"Select " + name).click();
  await field(page,"Select zero.txt").click();
  const zip = await bytes(page,() => button(page,"Download selected").click());
  const contents = unzipSync(zip.data);
  expect(Buffer.from(contents[name]).equals(replaced)).toBe(true);
  expect(contents["zero.txt"].length).toBe(0);
});

test("renaming or moving an item keeps a change another device made while the dialog was open",async ({drive,page,browser}) => {
  await register(page,drive.setup);
  await newFolder(page,"Archive");
  await add(page,"Itinerary.txt","Ferry at nine");
  await sync(page);
  const peer = await browser.newPage();
  try {
    await pair(page,peer,drive.origin);
    await action(page,"Itinerary.txt","Rename");
    await field(page,"Name").fill("Route.txt");
    await action(peer,"Itinerary.txt","Move");
    await button(peer,"Archive").click();
    await button(peer,"Move here").click();
    await sync(peer);
    // The listing behind the dialog follows the move.
    await expect(page.getByText("Itinerary.txt",{exact:true})).toHaveCount(0);
    await button(page,"Rename").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(open(page,"Route.txt")).toHaveCount(0);
    await open(page,"Archive").click();
    await expect(open(page,"Route.txt")).toBeVisible();
    await sync(page);

    await open(peer,"Archive").click();
    await expect(open(peer,"Route.txt")).toBeVisible();
    await action(page,"Route.txt","Move");
    await action(peer,"Route.txt","Rename");
    await field(peer,"Name").fill("Ferry route.txt");
    await button(peer,"Rename").click();
    await sync(peer);
    await expect(page.getByText("Route.txt",{exact:true})).toHaveCount(0);
    await button(page,"Move here").click();
    await expect(dialog(page)).toHaveCount(0);
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await expect(open(page,"Ferry route.txt")).toBeVisible();
  } finally { await peer.close(); }
});

const entry = (name:string, children?:unknown[]) => ({
  name, isDirectory:!!children,
  file:(done:(file:File)=>void, fail:(err:Error)=>void) =>
    name.startsWith("Lost") ? fail(new Error("NotFoundError")) : done(new File([name],name)),
  createReader:() => {
    const pages = [children!,[]];
    return {readEntries:(done:(page:unknown[])=>void, fail:(err:Error)=>void) =>
      name.startsWith("Locked") ? fail(new Error("NotReadableError")) : done(pages.shift()!)};
  },
});

test("one unreadable entry is reported without discarding a dropped folder",async () => {
  const folder = entry("Trip",[entry("One.txt"),entry("Lost.txt"),entry("Locked",[]),entry("Notes",[entry("Two.txt")])]);
  const data = {items:[{webkitGetAsEntry:() => folder}]} as unknown as DataTransfer;
  const skipped:string[] = [];
  const files = await fromDrop(data,skipped);
  expect(files.map(f => [...f.path,f.file.name].join("/"))).toEqual(["Trip/One.txt","Trip/Notes/Two.txt"]);
  expect(skipped.map(line => line.split(" — ")[0])).toEqual(["Trip/Lost.txt","Trip/Locked"]);
  // Callers without a list still hear about the failure.
  await expect(fromDrop(data)).rejects.toThrow("NotFoundError");
});

test("a drop uploads readable files, lists the rest and ignores dragged text",async ({drive,page}) => {
  await register(page,drive.setup);
  const drop = (files:boolean) => page.evaluate(files => {
    const data = new DataTransfer();
    if (files) {
      for (const name of ["Coast.txt","Lost.txt"]) data.items.add(new File([name],name));
      Object.defineProperty(DataTransferItem.prototype,"webkitGetAsEntry",{configurable:true,value(this:DataTransferItem) {
        const file = this.getAsFile()!;
        return {name:file.name,isDirectory:false,file:(done:(file:File)=>void, fail:(err:Error)=>void) =>
          file.name==="Lost.txt" ? fail(new DOMException("Missing","NotFoundError")) : done(file)};
      }});
    } else data.setData("text/plain","A paragraph from another window");
    window.dispatchEvent(new DragEvent("drop",{dataTransfer:data,bubbles:true,cancelable:true}));
  },files);
  await drop(false);
  await newFolder(page,"After text");
  await expect(page.getByRole("alert")).toHaveCount(0);
  await drop(true);
  await expect(open(page,"Coast.txt")).toBeVisible();
  await page.getByText("1 file was skipped").click();
  await expect(page.locator(".skipped")).toContainText("Lost.txt — Could not read this item");
});
