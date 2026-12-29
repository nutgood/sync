import type { Page } from "@playwright/test";
import { expect } from "../fixtures";
import { action } from "../actions";
import { benchmarkSave } from "./save";
import { fingerprints, verifySaved } from "./verify";

// Exercise the download manager on both sides when requested. Otherwise
// replace only the OS save dialog and stream to a real OPFS file. Report
// which one ran. Only a client saving the same way does comparable work.
export async function receive(page:Page, name:string, size:number, expected:string[], timeout:number, downloadManager=false) {
  if (downloadManager) await page.evaluate(() => {
    Object.defineProperty(window, "showSaveFilePicker", {configurable: true, value: undefined});
  });
  const streaming = size > 64 * 1024 * 1024 && await page.evaluate(() =>
    typeof Reflect.get(window,"showSaveFilePicker") === "function");
  if (streaming) await page.evaluate(() => {
    Object.defineProperty(window,"showSaveFilePicker",{configurable:true,value:async ({suggestedName}:{suggestedName:string}) =>
      (await navigator.storage.getDirectory()).getFileHandle(suggestedName,{create:true})});
  });
  // Position the file before starting the menu-to-disk timer. A long run
  // eventually needs to scroll the list to reveal the next file.
  await page.getByRole("button",{name:"More actions for " + name,exact:true}).scrollIntoViewIfNeeded();
  await page.evaluate(() => new Promise<void>(done => requestAnimationFrame(() => requestAnimationFrame(() => done()))));
  const start = performance.now();
  if (!streaming) {
    const d = await benchmarkSave(page,()=>action(page,name,"Download"),timeout);
    const path = await d.path();
    const ms = performance.now() - start;
    expect(await fingerprints(path,size)).toEqual(expected);
    await d.delete();
    return {ms, save: "download"};
  }
  await action(page,name,"Download");
  await page.evaluate(async ({name,size}) => {
    const dir = await navigator.storage.getDirectory();
    for (;;) {
      const handle = await dir.getFileHandle(name).catch(() => null);
      if (handle && (await handle.getFile()).size === size) break;
      const error=document.querySelector(".notice.error");
      if (error) throw new Error("Save failed. "+error.textContent?.trim().slice(0,240));
      await new Promise(resolve=>setTimeout(resolve,30));
    }
  },{name,size});
  const ms = performance.now() - start;
  await expect(page.getByRole("alert")).toHaveCount(0);
  await verifySaved(page, name, expected);
  return {ms, save: "opfs"};
}
