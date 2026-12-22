import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { test, expect, credentials, register } from "./fixtures";
import { action, add, button, bytes, dialog, field, open, screenshot, signOut, sync } from "./actions";

// The test executable has no access to the operator's data directory. The
// first browser closes and the server verifies that the log table is empty
// before a fresh context receives any credentials.
test("a cold browser recovers a compact checkpoint after full log truncation",async ({browser,page}) => {
  const executable = process.env.DRIVE_PROOF_HOST;
  if (!executable) throw new Error("Run ./drive.sh proof-web from the repository root.");
  const host = spawn(executable,["--exact","browser_proof::checkpoint_host","--ignored","--nocapture"],{
    stdio:["pipe","pipe","inherit"],
    env:Object.fromEntries(Object.entries(process.env).filter(([name]) => !/^(DRIVE_|FSYNC_)/.test(name)))
  });
  const exited = once(host,"exit");
  const lines = createInterface({input:host.stdout})[Symbol.asyncIterator]();
  async function send(command:string, prefix:string) {
    host.stdin.write(command+"\n");
    while (true) {
      const {value,done} = await lines.next();
      if (done) throw new Error("The checkpoint test host closed before "+prefix);
      if (value.startsWith(prefix)) return value.slice(prefix.length);
    }
  }
  try {
    const setup = await send("start","PROOF_SETUP ");
    const origin = new URL(setup).origin;
    const key = await register(page,setup,"robin");
    await button(page,"Add sample files").click();
    await expect(open(page,"Travel plans")).toBeVisible();
    await expect(page.locator(".transfer")).toHaveCount(0);
    const file = "Expedition.bin";
    const original = randomBytes(1024*1024);
    await add(page,file,original,"application/octet-stream");
    await sync(page);
    await button(page,"Sync details").click();
    await button(page,"Create checkpoint").click();
    const revision = dialog(page).locator(".activity-row strong").filter({hasText:/^Revision /});
    await expect(revision).toBeVisible();
    const seq = Number((await revision.innerText()).slice("Revision ".length));
    expect(seq).toBeGreaterThan(1);
    await screenshot(page,"retention");
    await button(page,"Close").click();
    await signOut(page);
    await page.close();

    const trimmed = Number(await send("truncate","PROOF_TRUNCATED "));
    expect(trimmed).toBe(seq);
    console.log("After 91 test days the original log is empty. Signed revision",seq,"is retained.");

    const cold = await browser.newPage({viewport:{width:1440,height:920}});
    try {
      let checkpoints = 0;
      cold.context().on("request",req => {
        if (new URL(req.url()).pathname.endsWith("/checkpoints")) checkpoints++;
      });
      await cold.goto(origin);
      await credentials(cold,"robin",false,"New profile");
      await button(cold,"Use recovery key").click();
      await field(cold,"Recovery key").fill(key);
      await button(cold,"Recover access").click();
      await expect(open(cold,file)).toBeVisible();
      expect(checkpoints).toBeGreaterThan(0);
      const restored = await bytes(cold,() => action(cold,file,"Download"));
      expect(restored.data.equals(original)).toBe(true);
      console.log("A fresh browser fetched the checkpoint and verified all",original.length,"file bytes.");
      if (process.env.DRIVE_SCREENSHOTS) {
        await expect(cold.locator(".thumb img")).toHaveCount(2);
        await screenshot(cold,"recovered-archive");
      }
      await open(cold,"Travel plans").click();
      await expect(open(cold,"Packing list.txt")).toBeVisible();
      await add(cold,"Later.txt","Written after recovery.");
      await sync(cold);
      await signOut(cold);
      await cold.reload();
      await credentials(cold,"robin",false);
      await open(cold,"Travel plans").click();
      const later = await bytes(cold,() => action(cold,"Later.txt","Download"));
      expect(later.data.toString()).toBe("Written after recovery.");
      await expect(open(cold,"Packing list.txt")).toBeVisible();
      await button(cold,"Sync details").click();
      await expect(dialog(cold).getByText("Revision "+seq,{exact:true})).toBeVisible();
      const activity = dialog(cold).getByRole("region",{name:"Sync activity"});
      await expect(activity.getByRole("status")).toHaveText("Synced");
      await expect(dialog(cold)).toContainText("Last verified revision "+(seq+1)+" ·");
      await screenshot(cold,"recovered-tail");
      console.log("Reopened the recovered profile and verified the original folder and a later write.");
    } finally { await cold.close(); }
  } finally {
    host.stdin.end();
    const [code] = await exited;
    expect(code).toBe(0);
  }
});
