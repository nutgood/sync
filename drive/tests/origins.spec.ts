import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { unzipSync } from "fflate";
import office from "../src/office/engine.json" with { type: "json" };
import { button, field, add, bytes, choose, createLink, edit, heading, open, screenshot, sync } from "./actions";
import { expect, finishSetup, Instance, register, test } from "./fixtures";
import { driveWeb } from "./drive-web";
import { loopbackPorts } from "./ports";
import { Provider } from "./oidc-provider";

const bin = process.env.DRIVE_WEB_BIN;
test.skip(!bin, "Run ./drive.sh test for the separate Drive web server");

async function split(provider?: Provider, privateAdmin=false) {
  const server = new Instance(["--api-only"]);
  const [app, api, notes] = (await loopbackPorts(3)).map((port) => "http://127.0.0.1:" + port);
  const key = randomBytes(32).toString("hex");
  const secret = resolve(server.data, "operator");
  writeFileSync(secret, key + "\n", { mode: 0o600 });
  server.environment = {
    DRIVE_PUBLIC_URL: app, FSYNC_PUBLIC_URL: api, FSYNC_ADMIN_TOKEN_FILE: secret,
    FSYNC_BROWSER_APPS: JSON.stringify([{ origin: notes, clientId: "notes-web" }]),
  };
  const admin=privateAdmin?api.replace("127.0.0.1","localhost"):api;
  if (privateAdmin) server.environment.FSYNC_ADMIN_PUBLIC_URL=admin;
  server.origin = api;
  const { start, stop } = driveWeb(bin!, app, api);
  const cleanup = async () => { await stop(); await server.cleanup(); await provider?.close(); };
  try {
    if (provider) {
      await provider.start();
      provider.configure(server);
      provider.allowAdmin = true;
      server.environment.FSYNC_ADMIN_OIDC_USE_DRIVE = "true";
      server.environment.FSYNC_ADMIN_OIDC_GROUPS = '["operators"]';
      provider.override = { groups: ["operators"] };
    }
    await server.start(true, resolve("dist-admin"));
    await start();
    return { server, api, app, key, notes, stop, start, admin, cleanup };
  } catch (err) { await cleanup(); throw err; }
}

test("the static Drive app uses a different Sync host for sign-in, live links and downloads", async ({ page, browser, request }) => {
  const { server, app, api, stop, start, cleanup } = await split();
  try {
    expect(new URL(server.setup).origin === app && new URL(server.invite()).origin === app).toBe(true);
    const bootstrap = await request.get(app + "/");
    expect(bootstrap.headers()["content-security-policy"]).toContain("connect-src 'self' " + api + " " + api.replace("http", "ws"));
    expect((await request.get(app + "/admin/")).status()).toBe(404);
    expect((await request.get(app + "/v1/identity/config")).status()).toBe(404);
    expect((await request.get(api + "/")).status()).toBe(404);
    expect((await request.get(api + "/drive/oidc/callback")).status()).toBe(404);
    expect((await request.get(api + "/office/v1/editor")).status()).toBe(404);
    expect((await request.get(app + "/office/v1/editor")).status()).toBe(200);
    const discovery = await (await request.get(api + "/.well-known/fsync.json")).json();
    expect(discovery.api).toBe(api);
    expect(discovery.realtime).toBe(api + "/v1/realtime");
    const urls = new Set<string>();
    page.context().on("request", req => {
      const u = new URL(req.url());
      if (u.pathname.startsWith("/v1/")) urls.add(u.origin);
    });
    await register(page, server.setup, "harper");
    const name = "Coastal stations.txt";
    await add(page, name, "Survey from the northern cove");
    const link = await createLink(page, name);
    expect(new URL(link).origin === app).toBe(true);
    const guest = await browser.newPage();
    await guest.goto(link);
    const reader = guest.getByRole("region", { name: "File preview" });
    await expect(reader).toContainText("northern cove");
    // Existing clients should keep talking to Sync with the UI server offline.
    await stop();
    await edit(page, name, "Two tidal stations and one weather buoy");
    await sync(page);
    await expect(reader).toContainText("weather buoy", { timeout: 30_000 });
    const download = await bytes(guest, () => button(guest, "Download").click());
    expect(download.data.toString()).toBe("Two tidal stations and one weather buoy");
    await start();
    await guest.reload();
    await guest.goto(link);
    await expect(reader).toContainText("weather buoy");
    await expect(open(page, name)).toBeVisible();
    expect([...urls]).toEqual([api]);
    await screenshot(page, "separate-drive");
    await guest.close();
  } finally { await cleanup(); }
});

test("a split Drive installation can hand a live Quick edit to Writer and reopen it after refresh", async ({ page, context, request, browserName }) => {
  test.skip(process.env.DRIVE_TEST_OFFICE_CDN !== "1" || browserName !== "chromium",
    "Opt in to the full vendor download in Chromium");
  test.setTimeout(360_000);
  const { server, app, api, cleanup } = await split();
  const vendor = "https://cdn.zetaoffice.net";
  const files: string[] = [];
  const unexpected = new Set<string>();
  let release!: () => void;
  const waiting = new Promise<void>((done) => { release = done; });
  try {
    page.on("request", (req) => {
      const url = new URL(req.url());
      if (url.origin === vendor) files.push(url.pathname);
      else if (/^https?:$/.test(url.protocol) && url.origin !== app && url.origin !== api)
        unexpected.add(url.origin);
      else if (url.pathname.startsWith("/office/v1/assets/")) unexpected.add("local mirror");
    });
    // Start typing before the real vendor package can finish on a fast link.
    await context.route(vendor + "/zetaoffice_latest/soffice.data", async (route) => {
      await waiting;
      await route.continue();
    });
    expect(await (await request.get(app + "/office/v1/mode")).text()).toBe("auto");
    await register(page, server.setup);
    expect(await page.evaluate(() => crossOriginIsolated)).toBe(true);
    expect(files).toHaveLength(0);
    await button(page, "More upload options").click();
    await choose(page, "New Office file");
    await page.getByRole("button", { name: /^Document/ }).click();
    await field(page, "Name").fill("Field journal");
    await button(page, "Create and edit").click();
    const first = field(page, "Paragraph 1");
    await first.fill("Notes from the spring survey");
    await expect(page.getByRole("progressbar", { name: "Office download" })).toBeVisible();
    release();
    await expect(button(page, "Open in Writer")).toBeEnabled({ timeout: 290_000 });
    await expect(first).toHaveValue("Notes from the spring survey");
    await button(page, "Open in Writer").click();
    const canvas = page.frameLocator('iframe[title="Office editor"]').locator("canvas");
    await expect(canvas).toBeFocused();
    await page.keyboard.type("Day one. ");
    await button(page, "Save").click();
    await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await button(page, "Close file").click();
    await sync(page);
    await page.reload();
    await open(page, "Field journal.odt").click();
    const doc = await bytes(page, () => button(page, "Download original").click());
    const xml = new TextDecoder().decode(unzipSync(doc.data)["content.xml"]);
    expect(xml.replace(/<[^>]*>/g, "")).toContain("Day one. Notes from the spring survey");
    await button(page, "Edit").click();
    await expect(page.getByText("Writer", { exact: true })).toBeVisible({ timeout: 30_000 });
    await expect(canvas).toBeVisible();
    expect(files.sort()).toEqual(office.map((item) => "/zetaoffice_latest/" + item.name).sort());
    expect([...unexpected]).toEqual([]);
  } finally {
    release();
    await cleanup();
  }
});

test("trusted apps share protocol access but cannot call operator routes", async ({ page, request }) => {
  const { api, app, notes, key, cleanup } = await split();
  try {
    for (const origin of [app, notes]) {
      const headers = { Origin: origin };
      for (const path of ["/v1/identity/login", "/v1/spaces"]) {
        const res = await request.fetch(api + path, { method: "OPTIONS", headers: {
          ...headers, "Access-Control-Request-Method": "POST", "Access-Control-Request-Headers": "content-type,authorization",
        } });
        expect(res.ok()).toBe(true);
        expect(res.headers()["access-control-allow-origin"]).toBe(origin);
        expect(res.headers()["access-control-allow-credentials"]).toBeUndefined();
        expect(res.headers().vary.toLowerCase()).toContain("origin");
      }
      const denied = await request.post(api + "/admin/api/login", { headers: { ...headers, Authorization: "Bearer " + key } });
      expect(denied.status()).toBe(403);
      expect(denied.headers()["access-control-allow-origin"]).toBeUndefined();
      expect((await request.get(api + "/admin/", { headers })).status()).toBe(403);
    }
    for (const Origin of [app + ".other", "null", "https://untrusted.invalid", api + "/"]) {
      for (const path of ["/v1/identity/config", "/.well-known/fsync.json", "/v1/realtime"]) {
        const res = await request.get(api + path, { headers: { Origin } });
        expect(res.status()).toBe(403);
        expect(res.headers()["access-control-allow-origin"]).toBeUndefined();
      }
    }
    await page.goto(app);
    expect(await page.evaluate(url => new Promise(resolve => {
      const ws = new WebSocket(url, "fsync.v1");
      ws.onopen = () => { ws.close(); resolve(true); };
      ws.onerror = () => resolve(false);
    }), api.replace("http", "ws") + "/v1/realtime")).toBe(true);
    const login = await request.post(api + "/admin/api/login", { headers: { Authorization: "Bearer " + key } });
    expect(login.status()).toBe(200);
    const invite = await request.post(api + "/admin/api/invitations", {
      headers: { Authorization: "Bearer " + (await login.json()).session }, data: { label: "Sample", hours: 2 },
    });
    expect(new URL((await invite.json()).url).origin).toBe(app);
  } finally { await cleanup(); }
});

test("operator and Drive OIDC callbacks return to their own origins", async ({ page, request }) => {
  const provider = new Provider();
  const { api, app, notes, server, cleanup } = await split(provider);
  try {
    await page.goto(server.setup);
    await button(page, "Continue with Northwind").click();
    await expect(heading(page, "Save your recovery key")).toBeVisible();
    expect(provider.lastAuthorization!.get("redirect_uri")).toBe(app + "/drive/oidc/callback");
    await finishSetup(page);
    await page.goto(api + "/admin/");
    await expect(page.getByRole("link", { name: "Open Drive" })).toHaveAttribute("href", app);
    await button(page, "Continue with Northwind").click();
    await expect(heading(page, "Overview")).toBeVisible();
    expect(provider.lastAuthorization!.get("redirect_uri")).toBe(api + "/admin/oidc/callback");
    await expect(page.getByRole("complementary").getByText(provider.email, { exact: true })).toBeVisible();
    const begin = await request.post(api + "/v1/identity/oidc/start", { headers: { Origin: notes }, data: {} });
    expect(begin.status()).toBe(200);
    const pending = await begin.json();
    expect(new URL(pending.url).searchParams.get("redirect_uri")).toBe(notes + "/sync/oidc/callback");
    const result = await request.post(api + "/v1/identity/oidc/finish", {
      headers: { Origin: app }, data: { code: "wrong-app", state: pending.state, browser: pending.browser },
    });
    expect(result.status()).toBe(401);
    expect(provider.exchanges).toBe(2);
    await page.getByRole("link", { name: "Instance", exact: true }).click();
    const apps = page.getByRole("region", { name: "Browser apps" });
    await expect(apps).toContainText(notes + "/sync/oidc/callback");
    await expect(apps).toContainText(app + "/drive/oidc/callback");
    await apps.scrollIntoViewIfNeeded();
    await screenshot(page, "separate-admin");
  } finally { await cleanup(); }
});

test("a private admin hostname is required for pages, assets, API access and OIDC callbacks",async({page,request})=>{
  const provider = new Provider();
  const { api, admin, app, key, cleanup } = await split(provider,true);
  try {
    for (const path of ["/admin", "/admin/", "/admin/oidc/callback", "/admin/api/config", "/admin/api/users"]) {
      expect((await request.get(api + path)).status()).toBe(403);
    }
    const body=await (await request.get(admin + "/admin/")).text();
    const asset=body.match(/src="(\/admin\/assets\/[^"]+\.js)"/)?.[1];
    expect(!!asset).toBe(true);
    expect((await request.get(api+asset)).status()).toBe(403);
    expect((await request.get(admin+asset)).status()).toBe(200);
    expect((await request.get(admin + "/v1/identity/config")).status()).toBe(403);
    const headers={Authorization:"Bearer "+key};
    expect((await request.post(api + "/admin/api/login",{headers})).status()).toBe(403);
    expect((await request.post(admin + "/admin/api/login",{headers:{...headers,Origin:api}})).status()).toBe(403);
    expect((await request.post(admin + "/admin/api/login",{headers:{...headers,Origin:app}})).status()).toBe(403);
    await page.goto(admin);
    await expect(page).toHaveURL(admin+"/admin/");
    await button(page,"Continue with Northwind").click();
    await expect(heading(page,"Overview")).toBeVisible();
    expect(provider.lastAuthorization!.get("redirect_uri")).toBe(admin + "/admin/oidc/callback");
    const exchanges=provider.exchanges;
    await page.reload();
    await expect(heading(page,"Overview")).toBeVisible();
    expect(provider.exchanges).toBe(exchanges);
    await expect(page.getByRole("link",{name:"Open Drive"})).toHaveAttribute("href",app);
  } finally { await cleanup(); }
});
