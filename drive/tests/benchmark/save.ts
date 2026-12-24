import type { Page } from "@playwright/test";

export function outputMode(value: string | undefined, sizes: number[]) {
  if (!value) return undefined;
  if (value === "download" && sizes.some(mb => mb * 1e6 > 128 * 1024 * 1024))
    throw Error("Use a streaming destination above 128 MiB.");
  if (value === "opfs" || value === "indexeddb" || value === "download") return value;
  throw Error("Set DRIVE_BENCH_OUTPUT to opfs, indexeddb or download.");
}

// A failed read never creates a browser download. Report it immediately
// instead of waiting out an entire shaped-link timeout. Cancel the losing
// observer so a later transfer cannot satisfy an earlier trial.
export async function benchmarkSave(page:Page, start:()=>Promise<unknown>, timeout:number) {
  const controller=new AbortController();
  const options={timeout,signal:controller.signal};
  const error=page.locator(".notice.error").first();
  try {
    const [download]=await Promise.all([
      Promise.race([
        page.waitForEvent("download",options),
        error.waitFor({...options,state:"visible"}).then(async()=>{
          const text=await error.textContent(options);
          throw new Error("Save failed. "+text?.trim().slice(0,240));
        }),
      ]),
      start(),
    ]);
    return download;
  } finally {
    controller.abort();
  }
}
