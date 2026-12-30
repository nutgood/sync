import type { Page } from "@playwright/test";
import { expect, test } from "./modules";

async function showStatus(page: Page, affected: string, expected: string) {
  // Replace the unbundled icon index. Mount the actual dialog with the
  // same status payload and space map a worker sends after a failed replay.
  const icons = "ArrowDown ArrowUp Check CloudOff CircleAlert RefreshCw Radio RotateCw ShieldCheck LoaderCircle X";
  await page.route("**/@lucide/svelte/dist/lucide-svelte.js*", route => route.fulfill({
    contentType: "text/javascript", body: icons.split(" ").map(name => "export const " + name + "=()=>{};").join("\n"),
  }));
  await page.evaluate(async ({affected,expected}) => {
    const load = (path: string) => import(path);
    const [{mount}, {default: Dialog}, {emptyTransfers, syncSummary}] = await Promise.all([
      load("/@id/svelte"), load("/src/SyncDialog.svelte"), load("/src/transfers.ts"),
    ]);
    const space = { id: "here", root: {name: "Home"}, role: "writer", seq: 17, keyring: 3 };
    const paused = expected === "Paused";
    const update = expected === "Update required";
    if (update) {
      const {warnBeforeLeaving} = await load("/src/release.ts");
      window.addEventListener("beforeunload", warnBeforeLeaving);
    }
    const status = {online:expected !== "Offline", storageFull:expected === "Storage full", realtime:true, pending:update ? 1 : 0, bytes:0, blocked:0, faults:0,
      updateRequired:update ? [affected] : [], historyIncomplete:update ? [] : [affected]};
    const traffic = emptyTransfers();
    mount(Dialog, { target: document.body, props: {
      bridge: {
        call: async () => [], on: () => () => {},
        tabs: {subscribe: (f: (count: number) => void) => {f(1); return () => {};}},
      },
      status, space, spaces: new Map([[space.id,space]]), traffic, paused,
      summary: syncSummary(status, paused, traffic), close() {}, changed() {}, success() {},
    } });
  }, {affected,expected});
}

for (const [affected,expected] of [
  ["here","History incomplete"], ["elsewhere","History incomplete"],
  ["here","Offline"], ["here","Paused"], ["here","Storage full"],
] as const) {
  test("incomplete history " + affected + " keeps the right status and checkpoint controls – " + expected, async ({sources: page}) => {
    await showStatus(page,affected,expected);
    await expect(page.getByRole("status").filter({hasText:expected})).toHaveText(expected);
    const warning = page.getByRole("alert").filter({hasText:"save unsent changes"});
    await expect(warning).toContainText(affected === "here" ? "in this space" : "in another space");
    await expect(warning).toContainText("does not block file transfers");
    await expect(warning).not.toContainText("Files still sync");
    const create = page.getByRole("button", {name:"Create checkpoint"});
    if (affected === "here") await expect(create).toBeDisabled();
    else await expect(create).toBeEnabled();
  });
}

test("canceling a reload in Sync details leaves the next reload available",async({sources:page})=>{
  await showStatus(page,"here","Update required");
  const reload=page.getByRole("button",{name:"Reload Drive"});
  for(const proceed of [false,true]) {
    const asked=page.waitForEvent("dialog");
    const click=reload.click();
    const prompt=await asked;
    const type=prompt.type();
    if(proceed) await Promise.all([page.waitForEvent("load"),prompt.accept()]);
    else await prompt.dismiss();
    await click;
    expect(type).toBe("confirm");
    if(!proceed) await expect(reload).toBeVisible();
    else await expect(reload).toHaveCount(0);
  }
});
