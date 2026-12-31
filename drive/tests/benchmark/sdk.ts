import { randomBytes } from "node:crypto";
import type { Page } from "@playwright/test";
import type {} from "../../../crates/fsync-web/example/test";
import { type StorageTarget, transferHost } from "./host";
import { expect, openSetup } from "../fixtures";

// Disposable local identity. The recovery text, code comparisons and login
// tokens stay in the test pages and are never included in assertion output.
export async function openAccount(page: Page, storage?: StorageTarget) {
  const host = await transferHost(storage, "transfer-example");
  const credential = randomBytes(32).toString("hex");
  async function open(tab: Page, invite?: string) {
    await openSetup(tab, host.app);
    return tab.evaluate(async ({origin, credential, invite, label}) => {
      const username = "sample";
      const startedAt = Date.now();
      const login = await fetch(origin + "/v1/identity/login", {
        method: "POST", credentials: "omit", redirect: "error", referrerPolicy: "same-origin",
        headers: {"content-type": "application/json"},
        body: JSON.stringify({username, credential, invite}),
      });
      if (!login.ok) throw new Error("Example sign in failed (" + login.status + ")");
      const app = window.example;
      const phase = await app.open(username, await login.json(), label, startedAt);
      if (phase.phase === "backup") {
        if (!invite) throw new Error("Unexpected recovery prompt");
        const words = phase.text.split("-");
        const answers = phase.groups.map(i => [i, words[i - 1]] as const);
        return (await app.sync.confirm(answers)).phase;
      }
      return phase.phase;
    }, {origin: host.link.origin, credential, invite, label: tab === page ? "First" : "Second"});
  }
  try {
    expect(await open(page, new URL(host.setup).hash.slice("#setup=".length))).toBe("ready");
    const space = await page.evaluate(async () => {
      const id = await window.example.select();
      await window.example.sync.flush();
      return id;
    });
    // A fresh sign-in on the disposable identity can request a reset even
    // while the original browser is closed. The token stays in the page.
    const requestReset = () => page.evaluate(async ({origin, credential}) => {
      const login = await fetch(origin + "/v1/identity/login", {
        method: "POST", credentials: "omit", redirect: "error", headers: {"content-type": "application/json"},
        body: JSON.stringify({username: "sample", credential}),
      });
      if (!login.ok) throw new Error("Example sign in failed (" + login.status + ")");
      const {token} = await login.json();
      const result = await fetch(origin + "/v1/me/reset", {
        method: "POST", credentials: "omit", redirect: "error", headers: {"content-type": "application/json"},
        body: JSON.stringify({id_token: token}),
      });
      if (!result.ok) throw new Error("Example reset failed (" + result.status + ")");
    }, {origin: host.link.origin, credential});
    return {...host, open, space, requestReset};
  } catch (error) {
    await host.cleanup();
    throw error;
  }
}

/** Answer the request on `page` whose values match those shown on the new device. */
export function answer(page: Page, pair: {code: string; fingerprint: string}, key?: "primary" | "own" | "decline") {
  return page.evaluate(async ({pair, key}) => {
    const sync = window.example.sync;
    const list = await sync.enrollments();
    const request = list.find(r => r.code === pair.code && r.fingerprint === pair.fingerprint);
    if (!request || request.clientId !== "transfer-example" || request.namespace !== "org.example.transfer")
      throw new Error("No matching request from the example");
    if (key === "decline") await sync.decline(request);
    else await sync.approve(request, key);
    return {requested: request.requestedKey, preselect: request.preselect, open: list.length};
  }, {pair, key});
}

export async function openDevices(page: Page, peer: Page, storage?: StorageTarget) {
  const {space, ...host} = await openAccount(page, storage);
  const {open} = host;
  try {
    expect(await open(peer)).toBe("newDevice");
    const pair = await peer.evaluate(async () => {
      const phase = await window.example.sync.requestEnrollment();
      if (phase.phase !== "pairing") throw new Error("Expected device approval");
      return phase;
    });
    await answer(page, pair);
    const same = await peer.evaluate(async () => {
      const {example} = window;
      if ((await example.sync.awaitEnrollment()).phase !== "ready") throw new Error("Approval failed");
      await example.sync.flush();
      return example.select();
    });
    expect(same === space).toBe(true);
    const reopen = async (tab: Page) => {
      await tab.evaluate(() => window.example.sync.close());
      expect(await open(tab)).toBe("ready");
      expect(await tab.evaluate(() => window.example.select()) === space).toBe(true);
    };
    return {...host, reopen};
  } catch (error) {
    await host.cleanup();
    throw error;
  }
}

export async function visible(page: Page, names: string[], timeout: number) {
  await page.evaluate(({names, timeout}) => new Promise<void>((resolve, reject) => {
    const stop = window.example.space.watch("/", entries => {
      const files = new Set(entries.filter(f => !f.deleted).map(f => f.name));
      if (names.every(name => files.has(name))) {
        stop();
        clearTimeout(timer);
        resolve();
      }
    }, {onError(error) { clearTimeout(timer); reject(error); }});
    const timer = setTimeout(() => {
      stop();
      reject(window.example.error ?? new Error("Timed out waiting for files"));
    }, timeout);
  }), {names, timeout});
}
