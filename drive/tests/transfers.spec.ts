import { randomBytes } from "node:crypto";
import { action, add, button, bytes, dialog, open, pair, screenshot, sync } from "./actions";
import { expect, register, test } from "./fixtures";

test("sync details measure encrypted reads and distinguish local changes from a running upload", async ({ drive, page, browser }) => {
  await register(page, drive.setup);
  const peer = await browser.newPage({ viewport: {width:390, height:844} });
  try {
    await pair(page, peer, drive.origin);
    const contents = randomBytes(810_000);
    await add(page, "field.bin", contents, "application/octet-stream");
    await sync(page);
    await expect(open(peer, "field.bin")).toBeVisible();
    const file = await bytes(peer, () => action(peer, "field.bin", "Download"));
    expect(file.data.equals(contents)).toBe(true);
    await button(peer, "Sync details").click();
    const panel = dialog(peer).getByRole("region", {name:"Sync activity"});
    await expect(panel).toContainText(/KB received|MB received/);
    await expect(panel).toContainText(/KB\/s|MB\/s/);
    await expect(panel).toContainText("Connected");
    expect(await panel.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    await screenshot(peer, "transfer-download");
    await button(peer, "Close").click();
    await peer.context().setOffline(true);
    await add(peer,"offline.txt","pending");
    await button(peer,"Sync details").click();
    await expect(panel.getByRole("status")).toHaveText("Offline");
    await expect(peer.locator("#sync-status")).toHaveText("Offline");
    await expect(dialog(peer)).toContainText("waiting for connection");
    await screenshot(peer, "transfer-offline");
    await peer.context().setOffline(false);
    await button(peer,"Retry sync").click();
    await expect(dialog(peer)).toContainText("No pending changes");
    await expect(open(page,"offline.txt")).toBeVisible();
  } finally {
    await peer.close();
  }
});
