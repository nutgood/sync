// Opt-in only. Use a fresh Compose project so a real drive is never restarted or cleared.
import type { Browser, Request, Response } from "@playwright/test";
import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { resolve } from "node:path";
import { createServer } from "node:net";
import { setTimeout as delay } from "node:timers/promises";
import { credentials, expect, register, test } from "./fixtures";
import { action, button, bytes, dialog, edit, field, heading, open, screenshot, sync } from "./actions";

// Choose a free loopback port independently of the user's service or .env.
async function loopbackPort() {
  const listener = createServer();
  await new Promise<void>((done,fail) => {
    listener.once("error",fail);
    listener.listen(0,"127.0.0.1",done);
  });
  const address = listener.address();
  await new Promise<void>(done => listener.close(() => done()));
  if (!address || typeof address === "string") throw new Error("Missing loopback address");
  return String(address.port);
}

for (const tls of [false,true]) {
  test.describe(tls ? "HTTPS via Caddy" : "Direct HTTP",() => {
    // Only this disposable proxy uses its own local test CA.
    test.use({ignoreHTTPSErrors:tls});
    test("an encrypted edit and live share survive container replacement",async ({
      playwright, browserName, launchOptions, request, viewport, actionTimeout,
    }) => {
      const port = await loopbackPort();
      const origin = (tls ? "https://localhost:" : "http://127.0.0.1:") + port;
      const project = "drive-smoke-" + randomUUID();
      function compose(...args: string[]) {
        const files = ["-f",resolve("../compose.drive.yaml")];
        if (tls) files.push("-f",resolve("tests/compose.https.yaml"));
        return execFileSync("docker", ["compose","--project-name",project,...files,...args],{
          encoding:"utf8",stdio:["ignore","pipe","inherit"],
          env:{...process.env, DRIVE_PORT:tls ? "0" : port, DRIVE_PUBLIC_URL:tls ? origin : "", DRIVE_TRUST_PROXY:"false", TEST_TLS_PORT:port},
        }).trim();
      }

      const name = "Field notes.txt";
      const body = "Noon at the lake\n\nThe rain stopped just in time for a walk along the shore.\nPick up the prints on Monday.";
      const online = () => expect.poll(async () => {
        return request.get(origin+"/drive/config",{ignoreHTTPSErrors:tls,timeout:3000})
          .then(r => r.status(),error => String(error).split("\n")[0]);
      },{timeout:30_000}).toBe(200);

      let browser: Browser | undefined;
      try {
        compose("up","--build","-d");
        await online();
        await delay(1800);
        // Creating the Compose bridge changes host network interfaces. Launch
        // after it exists so Chromium cannot abort the one-use login with a
        // queued ERR_NETWORK_CHANGED. Keep this same browser over replacement.
        browser = await playwright[browserName].launch(launchOptions);
        const page = await browser.newPage({viewport,ignoreHTTPSErrors:tls});
        page.setDefaultTimeout(actionTimeout);
        const invite = compose("exec","-T","drive","sh","-c","umask 077; exec drive invite");
        expect(new URL(invite).origin).toBe(origin);
        // Keep the response status and route category available on failure.
        // Never log URLs, query parameters, request bodies or credentials.
        const stages:string[] = [];
        const start = Date.now();
        const report = (req:Request,code:number|string) => {
          const [,group,part] = new URL(req.url()).pathname.split("/");
          const route = group === "v1" && ["sessions","accounts","me","spaces","realtime"].includes(part)
            ? "v1/" + part : ["assets","v1","drive"].includes(group) ? group : "other";
          stages.push(`+${Date.now()-start}ms ${req.method()} ${route} ${code}`);
        };
        const onResponse = (res:Response) => report(res.request(),res.status());
        const onFailure = (req:Request) => report(req,req.failure()?.errorText.match(/net::ERR_[A-Z0-9_]+/)?.[0] ?? "failed");
        const context = page.context();
        context.on("response",onResponse);
        context.on("requestfailed",onFailure);
        try { await register(page,invite,"rowan"); }
        catch (error) { console.error("Setup requests",stages.join(", ")); throw error; }
        finally {
          context.off("response",onResponse);
          context.off("requestfailed",onFailure);
        }
        // Verify the actual browser can upgrade through this origin and negotiate
        // Sync's subprotocol. Ordinary catch-up can fall back to plain HTTP.
        const protocol = await page.evaluate(async () => new Promise<string>((done,fail) => {
          const url = new URL("/v1/realtime",location.href);
          url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
          const ws = new WebSocket(url,"fsync.v1");
          const timeout = setTimeout(() => { ws.close(); fail(new Error("WebSocket upgrade timed out")); },10_000);
          ws.onerror = () => { clearTimeout(timeout); fail(new Error("WebSocket upgrade failed")); };
          ws.onopen = () => { clearTimeout(timeout); done(ws.protocol); ws.close(); };
        }));
        expect(protocol).toBe("fsync.v1");
        await button(page,"Add sample files").click();
        await expect(open(page,"Travel plans")).toBeVisible();
        await expect(page.locator(".transfer")).toHaveCount(0);
        await edit(page,name,body);
        await sync(page);
        await action(page,name,"Share");
        await button(page,"Create view-only link").click();
        const href = await field(page,"View-only link").inputValue();
        await button(page,"Done").click();
        await expect(dialog(page)).toHaveCount(0);
        await sync(page);

        expect(new URL(href).origin).toBe(origin);
        compose("up","-d","--force-recreate","--no-deps","drive");
        await online();
        await delay(1800);
        await page.reload();
        await credentials(page,"rowan",false);
        await expect(heading(page,"My drive")).toBeVisible();
        await expect(open(page,name)).toBeVisible();
        await expect(page.locator(".thumb img")).toHaveCount(2);
        await expect(page.getByRole("progressbar",{name:"Storage used"})).toBeVisible();
        await screenshot(page,"container");
        expect((await bytes(page,() => action(page,name,"Download"))).data.toString()).toEqual(body);

        // An empty profile must fetch the new version from the restarted service.
        const viewer = await browser.newPage({viewport:{width:390,height:844},ignoreHTTPSErrors:tls});
        try {
          await viewer.goto(href);
          await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("Noon at the lake");
          await expect(open(viewer,"First light.jpg")).toHaveCount(0);
          await screenshot(viewer,"container-preview");
          expect((await bytes(viewer,() => button(viewer,"Download").click())).data.toString()).toEqual(body);
        } finally { await viewer.close(); }
      } finally {
        try { await browser?.close(); }
        finally { compose("down","--volumes","--rmi","local"); }
      }
    });
  });
}
