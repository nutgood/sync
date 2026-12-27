import { test } from "./benchmark/devices";
import { openDevices, visible } from "./benchmark/sdk";
import { expect, inspectWorker, shortLogin } from "./fixtures";

test.skip(process.env.DRIVE_SDK_TEST !== "1", "Requires the standalone browser example");

for (const compact of [true, false]) {
  test("a pending " + (compact ? "compact" : "staged") + " upload continues after the initial login grant expires", async ({devices, browserName}) => {
    test.skip(browserName !== "chromium", "Requires routing dedicated worker requests");
    const {page, peer} = devices;
    await inspectWorker(page);
    const context = page.context();
    const login = await shortLogin(context);
    const {cleanup, link} = await openDevices(page, peer);
    try {
      await login.waitForExpiry();
      // Model a session expiring in flight. Only the first upload response
      // is synthetic. The real server must accept renewal and the retry.
      let interrupted = false;
      const renewals: boolean[] = [];
      await context.route("**/v1/**", async route => {
        const request = route.request();
        const path = new URL(request.url()).pathname;
        const uploading = compact ? path.endsWith("/commit") :
          path.endsWith("/chunks") && request.url().includes("reservation=");
        if (!interrupted && uploading && request.headers()["fsync-mac"]) {
          interrupted = true;
          return route.fulfill({status: 401, headers: {"access-control-allow-origin": link.web}, body: ""});
        }
        if (interrupted && request.method() === "POST" && path === "/v1/sessions")
          renewals.push(request.postDataJSON().id_token == null);
        await route.fallback();
      });
      const digest = await page.evaluate(async compact => {
        const data = new Uint8Array(compact ? 64_000 : 384_000);
        for (let offset = 0; offset < data.length; offset += 64_000)
          crypto.getRandomValues(data.subarray(offset, offset + 64_000));
        const {space} = window.example;
        await space.put("/after-renewal", new Blob([data]));
        await space.flush();
        return [...new Uint8Array(await crypto.subtle.digest("SHA-256", data))];
      }, compact);
      await visible(peer, ["after-renewal"], 25_000);
      expect(interrupted).toBe(true);
      expect(renewals.length).toBeGreaterThan(0);
      expect(renewals.every(Boolean)).toBe(true);
      expect(login.count()).toBe(1);
      const saved = await peer.evaluate(async () => {
        const blob = await window.example.space.read("/after-renewal");
        return [...new Uint8Array(await crypto.subtle.digest("SHA-256", await blob.arrayBuffer()))];
      });
      expect(saved).toEqual(digest);
    } finally { await cleanup(); }
  });
}
