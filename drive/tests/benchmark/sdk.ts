import { randomBytes } from "node:crypto";
import type { Page } from "@playwright/test";
import type {} from "../../../crates/fsync-web/example/test";
import { transferHost } from "./host";
import { expect } from "../fixtures";

// Disposable local identity. The recovery text, code comparisons and login
// tokens stay in the test pages and are never included in assertion output.
export async function openDevices(page: Page, peer: Page) {
  const host = await transferHost({}, undefined, "transfer-example");
  const credential = randomBytes(32).toString("hex");
  async function open(tab: Page, invite?: string) {
    await tab.goto(host.app);
    return tab.evaluate(async ({origin, credential, invite, label}) => {
      const username = "sample";
      const login = await fetch(origin + "/v1/identity/login", {
        method: "POST", credentials: "omit", redirect: "error", referrerPolicy: "same-origin",
        headers: {"content-type": "application/json"},
        body: JSON.stringify({username, credential, invite}),
      });
      if (!login.ok) throw new Error("Example sign in failed (" + login.status + ")");
      const app = window.example;
      const phase = await app.open(username, (await login.json()).token, label);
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
    expect(await open(peer)).toBe("newDevice");
    const pair = await peer.evaluate(async () => {
      const phase = await window.example.sync.requestEnrollment();
      if (phase.phase !== "pairing") throw new Error("Expected device approval");
      return phase;
    });
    await page.evaluate(async pair => {
      const sync = window.example.sync;
      const list = await sync.enrollments();
      const request = list.find(r => r.code === pair.code && r.fingerprint === pair.fingerprint);
      if (!request || request.clientId !== "transfer-example" || request.namespace !== "org.example.transfer")
        throw new Error("No matching request from the example");
      await sync.approve(request);
    }, pair);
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
  // Playwright's predicate accepts any truthy value, including an unresolved
  // Promise. Keep the asynchronous list() check inside the page until true.
  await page.evaluate(async ({names, timeout}) => {
    const {example} = window;
    const end = performance.now() + timeout;
    for (;;) {
      if (example.error) throw example.error;
      const files = new Set((await example.space.list()).filter(f => !f.deleted).map(f => f.name));
      if (names.every(name => files.has(name))) return;
      if (performance.now() >= end) throw new Error("Timed out waiting for files");
      await new Promise(resolve => setTimeout(resolve, 20));
    }
  }, {names, timeout});
}
