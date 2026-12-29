import type { Page } from "@playwright/test";
import { test } from "./benchmark/devices";
import { answer, openAccount, openDevices } from "./benchmark/sdk";
import { expect, inspectWorker } from "./fixtures";

test.skip(process.env.DRIVE_SDK_TEST !== "1", "Requires the standalone browser example");

const request = (tab: Page) => tab.evaluate(async () => {
  const state = await window.example.sync.requestEnrollment();
  if (state.phase !== "pairing") throw new Error("Expected device approval");
  return state;
});
const wait = (tab: Page) => tab.evaluate(() => window.example.sync.awaitEnrollment()
  .then(state => state.phase === "ready" ? state.access : state.phase, error => error.message as string));
const access = (tab: Page) => tab.evaluate(async () => {
  const state = await window.example.sync.begin();
  return state.phase === "ready" ? state.access : state.phase;
});
const refused = "Device approval expired or was declined.";

test("the approver's choice is reported during pairing and after a reload", async ({devices}) => {
  const {page, peer} = devices;
  const {open, space, cleanup} = await openAccount(page);
  try {
    expect(await access(page)).toBe("primary");
    expect(await open(peer)).toBe("newDevice");
    const declined = await request(peer);
    const first = wait(peer);
    // The example has no trusted manifest, so only its own data is preselected.
    expect(await answer(page, declined, "decline")).toMatchObject({requested: "primary", preselect: "own"});
    expect(await first).toBe(refused);
    expect(await access(peer)).toBe("newDevice");

    const pair = await request(peer);
    const second = wait(peer);
    await answer(page, pair, "own");
    expect(await second).toBe("own");
    // A caller that asks late gets the same answer.
    expect(await wait(peer)).toBe("own");
    await peer.evaluate(() => window.example.sync.close());
    expect(await open(peer)).toBe("ready");
    expect(await access(peer)).toBe("own");
    // The same name leads to a separate space of this device.
    expect(await peer.evaluate(() => window.example.select())).not.toBe(space);
  } finally { await cleanup(); }
});

test("two tabs share one request and its approval through an interrupted connection", async ({devices}) => {
  const {page, peer} = devices;
  const {app, link, open, space, cleanup} = await openAccount(page);
  try {
    test.skip(!await page.evaluate(() => typeof SharedWorker === "function"), "Worker sharing unavailable");
    expect(await open(peer)).toBe("newDevice");
    const tab = await peer.context().newPage();
    await tab.goto(app);
    expect(await open(tab)).toBe("newDevice");
    const tabs = [peer, tab];
    const cancelled = await Promise.all(tabs.map(request));
    expect(cancelled[0].code === cancelled[1].code).toBe(true);
    link.online(false);
    const ended = tabs.map(wait);
    await peer.waitForTimeout(3000); // At least one poll fails.
    // Cancelling needs no connection and ends the wait in both tabs.
    await tab.evaluate(() => window.example.sync.cancelEnrollment());
    expect(await Promise.all(ended)).toEqual([refused, refused]);
    link.online(true);

    const [pair, same] = await Promise.all(tabs.map(request));
    expect(pair.code === same.code && pair.code !== cancelled[0].code).toBe(true);
    const approved = tabs.map(wait);
    link.online(false);
    await peer.waitForTimeout(3000);
    link.online(true);
    await expect.poll(() => answer(page, pair, "primary").then(() => true, () => false), {timeout: 30_000}).toBe(true);
    expect(await Promise.all(approved)).toEqual(["primary", "primary"]);
    for (const current of tabs) {
      await current.evaluate(() => window.example.sync.flush());
      expect(await current.evaluate(() => window.example.select()) === space).toBe(true);
    }
  } finally { await cleanup(); }
});

test("a failing server does not block local data, but a rejection does", async ({devices, browserName}) => {
  test.skip(browserName !== "chromium", "Requires routing dedicated worker requests");
  const {page, peer} = devices;
  await inspectWorker(page);
  const {cleanup} = await openDevices(page, peer);
  try {
    await page.evaluate(async () => {
      await window.example.space.put("/kept", new Blob(["on this device"]));
      await window.example.sync.flush();
      await window.example.sync.close();
    });
    const serve = async (status: number, code: string) => {
      await page.context().unrouteAll();
      await page.context().route("**/v1/**", route => route.fulfill({
        status, contentType: "application/problem+json", headers: {"access-control-allow-origin": "*"},
        body: JSON.stringify({type: "about:blank", title: "Unavailable", status, code}),
      }));
    };
    const reopen = () => page.evaluate(() => window.example.open("sample", null, "First")
      .then(state => state.phase === "ready" ? state.access : state.phase, error => error.name as string));
    for (const [status, code] of [[500, "internal"], [503, "unavailable"], [429, "rate_limited"]] as const) {
      await serve(status, code);
      expect(await reopen()).toBe("primary");
      expect(await page.evaluate(async code => {
        const {example} = window;
        await example.select();
        await example.space.put("/" + code, new Blob([code]));
        const text = await (await example.space.read("/kept")).text();
        const pending = (await example.space.pending()).length;
        await example.sync.close();
        return {text, pending: pending > 0};
      }, code)).toEqual({text: "on this device", pending: true});
    }
    await serve(401, "unauthorized");
    expect(await reopen()).toBe("SignInRequiredError");
    await page.evaluate(() => window.example.sync.close());
    // Sync resumes once the server recovers.
    await page.context().unrouteAll();
    expect(await reopen()).toBe("primary");
    expect(await page.evaluate(async () => {
      await window.example.select();
      await window.example.space.flush();
      return (await window.example.space.pending()).length;
    })).toBe(0);
  } finally { await cleanup(); }
});
