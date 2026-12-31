import { existsSync } from "node:fs";
import { passwordKey, storage } from "../../crates/fsync-web/browser/store";
import { button, dialog, field } from "./actions";
import { test } from "./benchmark/devices";
import { transferHost } from "./benchmark/host";
import { expect, inspectWorker, password, readableHome, register } from "./fixtures";
import { holdStore } from "./sdk-faults";

test.skip(process.env.DRIVE_SDK_TEST !== "1", "Requires the standalone browser example");
test.skip(!existsSync("dist/index.html"), "Requires the Drive UI to remove a device");

const username = "robin";

// The SDK cannot remove devices. Drive does it here for the same disposable
// account, so every rejection comes from the real server.
test("a device removed on the server asks for a sign-in before it reports the removal", async ({devices, browserName}) => {
  test.skip(browserName !== "chromium" || readableHome, "Requires routing dedicated worker requests");
  const {page: owner, peer} = devices;
  await inspectWorker(peer);
  const host = await transferHost(undefined, "transfer-example", "dist");
  const {origin} = host.link;
  try {
    await register(owner, host.setup, username);
    const {salt} = await (await fetch(origin + "/v1/identity/config")).json();
    const credential = await storage("drive", origin).credential(await passwordKey(password), salt, username);
    await peer.goto(host.app);
    // Keep the grant in the page. No assertion prints it.
    const open = (signedIn: boolean) => peer.evaluate(async ({origin, username, credential, signedIn}) => {
      const startedAt = Date.now();
      const login = signedIn ? await fetch(origin + "/v1/identity/login", {
        method: "POST", credentials: "omit", referrerPolicy: "same-origin",
        headers: {"content-type": "application/json"}, body: JSON.stringify({username, credential}),
      }) : undefined;
      if (login && !login.ok) throw new Error("Sign in failed (" + login.status + ")");
      window.example.error = undefined;
      return window.example.open(username, login ? await login.json() : null, "SDK device", startedAt)
        .then(state => state.phase, error => error.name as string);
    }, {origin, username, credential, signedIn});
    const enroll = async (access = "primary") => {
      expect(await open(true)).toBe("newDevice");
      const shown = await peer.evaluate(async () => {
        const state = await window.example.sync.requestEnrollment();
        if (state.phase !== "pairing") throw new Error("Expected device approval");
        return [state.code, state.fingerprint];
      });
      await button(owner, "Devices").click();
      const received = dialog(owner).locator(".pair-values strong");
      await expect(received).toHaveCount(2);
      const values = (await received.allInnerTexts()).map(text => text.replace(/\s/g, ""));
      expect(values.join() === shown.map(text => text.replace(/\s/g, "")).join()).toBe(true);
      // Drive offers another app its own key first.
      const choice = dialog(owner).getByRole("combobox", {name: "App access"});
      await expect(choice).toHaveValue("own");
      if (access === "primary") {
        await choice.selectOption("primary");
        await field(owner, "Give this app my primary key").check();
      }
      await field(owner, "Both values match my other device").check();
      await button(owner, "Approve device").click();
      expect(await peer.evaluate(async () => {
        const state = await window.example.sync.awaitEnrollment();
        return [state.phase, state.phase === "ready" && state.access];
      })).toEqual(["ready", access]);
      await button(owner, "Close").click();
      await peer.evaluate(async () => {
        await window.example.select();
        await window.example.sync.flush();
      });
    };
    const remove = async () => {
      await button(owner, "Devices").click();
      await expect(dialog(owner)).toContainText("SDK device");
      await button(owner, "Remove").click();
      await button(owner, "Remove device").click();
      await expect(dialog(owner)).not.toContainText("SDK device");
      await button(owner, "Close").click();
    };
    await enroll();
    await peer.evaluate(() => window.example.sync.close());
    // The next open has no valid grant. Its session is still active.
    expect(await open(false)).toBe("ready");
    // Keep one write on the device, and another one in progress.
    let draftBlocked = false;
    await peer.context().route("**/v1/spaces/**", async route => {
      const request = route.request();
      if (request.method() === "GET") return route.fallback();
      await route.abort();
      if (request.method() === "POST" && new URL(request.url()).pathname.endsWith("/commit"))
        draftBlocked = true;
    });
    await peer.evaluate(async () => {
      await window.example.select();
      await window.example.space.put("/draft", new Blob(["unsent"]));
    });
    // A local save can finish while the worker is still catching up. Wait
    // for its first upload attempt so the slow disk can't stall startup.
    await expect.poll(() => draftBlocked).toBe(true);
    const release = await holdStore(peer);
    await peer.evaluate(() => {
      window.closing = window.example.space.put("/late", new Blob(["late"])).then(() => "saved", error => error.name);
    });
    await remove();
    // The worker already refuses new requests, but still reports this save.
    await expect.poll(() => peer.evaluate(() => window.example.sync.status().then(() => "open", error => error.name)),
      {intervals: [50], timeout: 30_000}).toBe("SignInRequiredError");
    await release();
    expect(await peer.evaluate(() => window.closing)).toBe("saved");
    await expect.poll(() => peer.evaluate(() => window.example.error?.name)).toBe("SignInRequiredError");

    // Reopening reports the same condition. The device is not yet known to
    // be removed, so its data stays protected.
    expect(await open(false)).toBe("SignInRequiredError");
    expect(await peer.evaluate(() => window.example.sync.forgetRemoved().then(() => "cleared", error => error.message)))
      .toContain("still active");
    await peer.evaluate(() => window.example.sync.close());
    expect(await open(true)).toBe("removed");
    expect(await peer.evaluate(async () => {
      const {sync} = window.example;
      const files = [];
      for (const write of await sync.pending()) if (write.files)
        for (const file of await sync.exportPending(write)) files.push([file.name, await file.data.text()]);
      await sync.forgetRemoved();
      return files;
    })).toEqual([["draft", "unsent"], ["late", "late"]]);
    await peer.context().unrouteAll();

    // A device that can still sign in learns of the removal while it runs.
    await enroll();
    await remove();
    await expect.poll(() => peer.evaluate(() => window.example.error?.name), {timeout: 30_000}).toBe("DeviceRemovedError");
    expect(await open(true)).toBe("removed");
    await peer.evaluate(() => window.example.sync.forgetRemoved());

    // Accepting Drive's preselection limits the app to its own data. The
    // person starts over by removing it, and can then allow full access.
    await enroll("own");
    await remove();
    await expect.poll(() => peer.evaluate(() => window.example.error?.name), {timeout: 30_000}).toBe("DeviceRemovedError");
    expect(await open(true)).toBe("removed");
    await peer.evaluate(() => window.example.sync.forgetRemoved());
    await enroll();
  } finally { await host.cleanup(); }
});
