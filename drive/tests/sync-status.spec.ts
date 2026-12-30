import { expect, test } from "./modules";

for (const affected of ["here", "elsewhere"]) {
  test("incomplete history " + affected + " limits checkpoint creation only in the affected space", async ({sources: page}) => {
    // Replace the unbundled icon index. Mount the actual dialog with the
    // same status payload and space map a worker sends after a failed replay.
    const icons = "ArrowDown ArrowUp Check CloudOff CircleAlert RefreshCw Radio RotateCw ShieldCheck LoaderCircle X";
    await page.route("**/@lucide/svelte/dist/lucide-svelte.js*", route => route.fulfill({
      contentType: "text/javascript", body: icons.split(" ").map(name => "export const " + name + "=()=>{};").join("\n"),
    }));
    await page.evaluate(async affected => {
      const load = (path: string) => import(path);
      const [{mount}, {default: Dialog}, {emptyTransfers, syncSummary}] = await Promise.all([
        load("/@id/svelte"), load("/src/SyncDialog.svelte"), load("/src/transfers.ts"),
      ]);
      const space = { id: "here", root: {name: "Home"}, role: "writer", seq: 17, keyring: 3 };
      const status = {online:true, realtime:true, pending:0, bytes:0, blocked:0, faults:0,
        updateRequired:[], historyIncomplete:[affected]};
      const traffic = emptyTransfers();
      mount(Dialog, { target: document.body, props: {
        bridge: {
          call: async () => [], on: () => () => {},
          tabs: {subscribe: (f: (count: number) => void) => {f(1); return () => {};}},
        },
        status, space, spaces: new Map([[space.id,space]]), traffic, paused: false,
        summary: syncSummary(status, false, traffic), close() {}, changed() {}, success() {},
      } });
    }, affected);
    await expect(page.getByText("History incomplete", {exact:true})).toBeVisible();
    const warning = page.getByRole("alert").filter({hasText:"save unsent changes"});
    await expect(warning).toContainText(affected === "here" ? "in this space" : "in another space");
    const create = page.getByRole("button", {name:"Create checkpoint"});
    if (affected === "here") await expect(create).toBeDisabled();
    else await expect(create).toBeEnabled();
  });
}
