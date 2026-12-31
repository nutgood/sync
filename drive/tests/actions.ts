import { readFile } from "node:fs/promises";
import type { Dialog, Locator, Page } from "@playwright/test";
import { acknowledgeStorage, credentials, expect, openSetup } from "./fixtures";

export const button = (page: Page,name: string) => page.getByRole("button",{name,exact:true});
export const dialog = (page: Page) => page.getByRole("dialog");
export const field = (page: Page,name: string) => page.getByLabel(name,{exact:true});
export const open = (page: Page,name: string) => button(page,"Open " + name);
export const heading = (page: Page,name: string) => page.getByRole("heading",{name,exact:true});
export const choose = (page: Page,name: string) => page.getByRole("menuitem",{name,exact:true}).click();

// Firefox automation can turn page.reload() on a hash route into a fresh
// navigation. The app intentionally handles these two visits differently.
export async function reloadDocument(page: Page) {
  await Promise.all([page.waitForEvent("load"),page.evaluate(()=>location.reload())]);
  const type = await page.evaluate(()=>
    (performance.getEntriesByType("navigation")[0] as PerformanceNavigationTiming).type);
  expect(type).toBe("reload");
}

// Keep listening through the navigation. Without a listener Playwright
// automatically accepts a second, native beforeunload prompt.
export async function answerReload(control: Locator, choice: "cancel" | "reload", beforeAccept?: () => Promise<void>) {
  const page = control.page();
  const prompts: string[] = [];
  const record = (prompt: Dialog) => {
    prompts.push(prompt.type());
    // Let the navigation finish so the assertion reports both prompts.
    if (prompts.length > 1) void prompt.accept().catch(() => {});
  };
  page.on("dialog", record);
  try {
    await Promise.all([
      page.waitForEvent("dialog").then(async prompt => {
        expect(prompt.type()).toBe("confirm");
        expect(prompt.message()).toContain("may lose changes");
        if (choice === "cancel") return prompt.dismiss();
        await beforeAccept?.();
        await Promise.all([page.waitForEvent("load"), prompt.accept()]);
      }),
      control.click(),
    ]);
    expect(prompts).toEqual(["confirm"]);
  } finally {
    page.off("dialog", record);
  }
}

export async function action(page: Page, name: string, option: string) {
  await button(page,"More actions for " + name).click();
  await choose(page,option);
}
export async function screenshot(page: Page, name: string, region?:Locator) {
  if (!process.env.DRIVE_SCREENSHOTS) return;
  if (region) await region.scrollIntoViewIfNeeded();
  await page.mouse.move(1,1);
  await page.evaluate(() => document.fonts.ready);
  await page.screenshot({path:process.env.DRIVE_SCREENSHOTS + "/" + name + ".png",animations:"disabled"});
}
export async function add(page: Page, name: string, body: string | Buffer, type = "text/plain") {
  await expect(button(page,"Upload")).toBeEnabled();
  await field(page,"Select files to upload").setInputFiles({name,mimeType:type,buffer:Buffer.from(body)});
  await expect(page.locator(".transfer")).toHaveCount(0);
  await expect(open(page,name)).toBeVisible();
}
export async function newFolder(page: Page, name: string) {
  await button(page,"New folder").click();
  await field(page,"Folder name").fill(name);
  await button(page,"Create folder").click();
  await expect(open(page,name)).toBeVisible();
}
export async function edit(page: Page, name: string, body: string) {
  await open(page,name).click();
  await button(page,"Edit").click();
  if(/\.[ct]sv$/i.test(name)) await button(page,"Edit as text").click();
  await page.getByRole("textbox",{name:"Contents",exact:true}).fill(body);
  await button(page,"Save version").click();
  await expect(dialog(page)).toHaveCount(0);
}
export async function bytes(page: Page, start: () => Promise<unknown>, timeout = 20_000) {
  const [result] = await Promise.all([
    page.waitForEvent("download", {timeout}).catch(async error => {
      // A failed read can finish with an in-app error and no download event.
      const message = await page.getByRole("alert").allTextContents();
      if (message.length) throw new Error("Drive could not download the file. " + message.join(" "));
      throw error;
    }),
    start(),
  ]);
  return { name:result.suggestedFilename(), data:await readFile(await result.path()) };
}
export async function sync(page: Page) {
  await button(page,"Sync now").click();
  await expect(button(page,"Sync now")).toBeEnabled();
  await expect(page.getByRole("alert")).toHaveCount(0);
}
export async function signOut(page: Page) {
  await page.getByRole("button",{name:/Account menu for/}).click();
  await choose(page,"Sign out");
  await expect(button(page,"Sign in")).toBeVisible();
}

export async function pair(owner: Page, next: Page, host: string, user = "robin", label = "Second browser") {
  await openSetup(next,host);
  await credentials(next,user,false,label);
  await approvePair(owner,next);
}

export async function approvePair(owner: Page, next: Page) {
  await acknowledgeStorage(next);
  await button(next,"Pair with another device").click();
  await expect(heading(next,"Approve this browser")).toBeVisible();
  const shown = next.locator(".pair-values strong");
  await button(owner,"Devices").click();
  const received = dialog(owner).locator(".pair-values strong");
  await expect(received).toHaveCount(2);
  for (const i of [0,1]) {
    const expected = await shown.nth(i).innerText();
    expect(expected.length > 0 && expected === await received.nth(i).innerText()).toBe(true);
  }
  await expect(button(owner,"Approve device")).toBeDisabled();
  await field(owner,"Both values match my other device").check();
  await button(owner,"Approve device").click();
  await expect(heading(next,"My drive")).toBeVisible();
  await button(owner,"Close").click();
}

export async function createLink(page: Page, name: string) {
  await action(page,name,"Share");
  await button(page,"Create view-only link").click();
  const input = field(page,"View-only link");
  await expect(input).toBeVisible();
  const link = await input.inputValue();
  expect(new URL(link).hash.length).toBeGreaterThan(12);
  await button(page,"Done").click();
  return link;
}

// With the worker locked and gone, drop only the ordinary LRU. Count protected
// objects independently of the UI and check they contain no plaintext marker.
export async function clearCache(page: Page, marker: string) {
  return page.evaluate(async marker => {
    const name = (await indexedDB.databases()).find(item => item.name?.startsWith("drive-v1-"))?.name;
    if (!name) throw new Error("Missing browser replica");
    const db = await new Promise<IDBDatabase>((resolve,reject) => {
      const r = indexedDB.open(name);
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => reject(r.error);
    });
    try {
      return await new Promise<number>((resolve,reject) => {
        const tx = db.transaction("blobs","readwrite");
        const cursor = tx.objectStore("blobs").openCursor();
        let copies = 0;
        cursor.onsuccess = () => {
          const row = cursor.result;
          if (!row) return;
          if (String(row.key).startsWith("1:")) row.delete();
          if (String(row.key).startsWith("4:")) {
            const bytes=row.value instanceof Uint8Array ? row.value : row.value?.ciphertext;
            if (!(bytes instanceof Uint8Array) || new TextDecoder().decode(bytes).includes(marker)) {
              reject(new Error("An offline blob contains the test marker in plaintext"));
              return;
            }
            copies++;
          }
          row.continue();
        };
        tx.oncomplete = () => resolve(copies);
        tx.onabort = () => reject(tx.error);
      });
    } finally { db.close(); }
  },marker);
}

// Exercise the browser drop handlers with a mix of readable and missing files.
export async function dropItems(page: Page, files: boolean, defer=false) {
  return page.evaluate(({files,defer}) => {
    const data = new DataTransfer();
    if (files) {
      for (const name of ["Coast.txt","Lost.txt"]) data.items.add(new File([name],name));
      Object.defineProperty(DataTransferItem.prototype,"webkitGetAsEntry",{configurable:true,value(this:DataTransferItem) {
        const file = this.getAsFile()!;
        return {name:file.name,isDirectory:false,file:(done:(file:File)=>void, fail:(err:Error)=>void) =>
          file.name==="Lost.txt" ? fail(new DOMException("Missing","NotFoundError")) :
            defer ? window.addEventListener("release-drop",()=>done(file),{once:true}) : done(file)};
      }});
    } else data.setData("text/plain","A paragraph from another window");
    window.dispatchEvent(new DragEvent("drop",{dataTransfer:data,bubbles:true,cancelable:true}));
  },{files,defer});
}
