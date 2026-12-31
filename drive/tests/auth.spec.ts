import { readableHome, inspectWorker, credentials, diagnose, expect, finishSetup, openSetup, register, test } from "./fixtures";
import { button, heading, screenshot } from "./actions";

test("setup, encrypted local replica, shared ownership and reload", async ({ drive, page, context }) => {
  diagnose(page);
  await register(page, drive.setup);
  expect(new URL(page.url()).hash.length).toBe(0);
  const other = await context.newPage();
  await openSetup(other, drive.origin);
  await expect(heading(other,"My drive")).toBeVisible();
  expect(await other.evaluate(()=>[localStorage.length,sessionStorage.length])).toEqual([0,0]);
  await other.close();
  for (let i=0;i<3;i++) {
    await page.reload();
    await expect(page.getByRole("heading", {name:"My drive",exact:true})).toBeVisible();
    expect(await page.evaluate(()=>[localStorage.length,sessionStorage.length])).toEqual([0,0]);
  }
});

test("pairing can switch directly to recovery without another sign-in",async ({drive,page,browser}) => {
  const key = await register(page,drive.setup);
  const other = await browser.newPage({viewport:{width:1440,height:920}});
  await openSetup(other, drive.origin);
  await credentials(other,"robin",false,"Travel laptop");
  await expect(other.getByRole("heading",{name:"Unlock this browser"})).toBeVisible();
  if (process.env.DRIVE_SCREENSHOTS) {
    await other.locator(".auth-art img").evaluate(el => (el as HTMLImageElement).decode());
    await other.screenshot({path:process.env.DRIVE_SCREENSHOTS + "/unlock.png"});
  }
  await other.getByRole("button",{name:"Pair with another device"}).click();
  await other.getByRole("button",{name:"Use recovery key instead"}).click();
  const field = other.getByLabel("Recovery key",{exact:true});
  await expect(field).toBeEnabled();
  if (process.env.DRIVE_SCREENSHOTS) await other.screenshot({path:process.env.DRIVE_SCREENSHOTS + "/recover.png"});
  await field.fill(key);
  await other.getByRole("button",{name:"Recover access"}).click();
  await expect(other.getByRole("heading",{name:"My drive",exact:true})).toBeVisible();
  await other.close();
});

test("lost account and home replies replay the same request once", {tag:"@home-profile"}, async ({drive, page, context}) => {
  const attempts: number[] = [];
  // The default host creates a space directly. The server-readable
  // fixture advertises space policies and binds the home in one request.
  const home = readableHome ? "me/homes" : "spaces";
  for (const [index, name] of ["accounts", home].entries()) {
    let key: string | undefined;
    let body: Buffer | null;
    attempts[index] = 0;
    await context.route("**/v1/" + name, async route => {
      const req = route.request();
      if (req.method() !== "POST") return route.continue();
      if (++attempts[index] === 1) {
        key = req.headers()["idempotency-key"];
        body = req.postDataBuffer();
        // Let the real server commit, then lose the response.
        expect((await route.fetch()).ok()).toBe(true);
        return route.abort("failed");
      }
      // Never put the account request or a credential in an assertion report.
      expect(!!key && key === req.headers()["idempotency-key"] &&
        !!body && body.equals(req.postDataBuffer()!)).toBe(true);
      await route.continue();
    });
  }
  await inspectWorker(page);
  await register(page,drive.setup,"taylor");
  expect(attempts).toEqual([2,2]);
});

test("interrupted signup resumes in the same browser after another login", async ({drive,page,context}) => {
  let initial = "";
  let requestKey = "";
  let disconnected = true;
  let resumed = false;
  await inspectWorker(page);
  await context.route("**/v1/accounts",async route => {
    const req = route.request();
    const {entry,master_blob} = req.postDataJSON();
    const registration = JSON.stringify([entry,master_blob]);
    if (disconnected) {
      if (!initial) {
        initial = registration;
        requestKey = req.headers()["idempotency-key"];
        expect((await route.fetch()).ok()).toBe(true);
      }
      return route.abort("failed");
    }
    resumed = !!initial && registration === initial &&
      !!requestKey && req.headers()["idempotency-key"] !== requestKey;
    await route.continue();
  });
  await openSetup(page, drive.setup);
  await credentials(page,"cam",true);
  await expect(page.getByRole("alert")).toBeVisible();
  await expect(heading(page,"Sign in to Drive")).toBeVisible();
  disconnected = false;
  await page.reload();
  await credentials(page,"cam",false);
  await finishSetup(page);
  expect(resumed).toBe(true);
});

for (const problem of ["connection loss", "proxy timeout", "request never sent"]) {
  test("one-time setup can resume after " + problem, async ({drive,page,context}) => {
    let creates = 0;
    await inspectWorker(page);
    await context.route("**/v1/identity/login",async route => {
      if (!route.request().postDataJSON().invite) return route.continue();
      if (++creates > 1) return route.continue();
      if (problem === "request never sent") return route.abort("failed");
      expect((await route.fetch()).ok()).toBe(true);
      if (problem === "proxy timeout") return route.fulfill({status:504});
      await route.abort("failed");
    });
    await openSetup(page, drive.setup);
    await credentials(page,"sam",true);
    await expect(page.getByRole("alert")).toContainText("Setup was interrupted");
    await expect(heading(page,"Sign in to Drive")).toBeVisible();
    await expect(button(page,"Return to setup")).toBeVisible();
    expect(new URL(page.url()).hash.length).toBe(0);
    if (problem === "proxy timeout") await screenshot(page,"interrupted-setup");
    await credentials(page,"sam",false);
    if (problem === "request never sent") {
      await expect(page.getByRole("alert")).toContainText("Check your username and password");
      await button(page,"Return to setup").click();
      await expect(heading(page,"Create your drive")).toBeVisible();
      expect(new URL(page.url()).hash.length).toBe(0);
      expect(creates).toBe(1);
      await credentials(page,"sam",true);
    }
    await finishSetup(page);
    expect(creates).toBe(problem === "request never sent" ? 2 : 1);
  });
}

test("losing the first session reply resumes recovery key setup without another registration",async ({drive,page,context}) => {
  let accounts = 0;
  let sessions = 0;
  let invitations = 0;
  context.on("request",req=>{
    if (req.method() !== "POST") return;
    const path = new URL(req.url()).pathname;
    if (path === "/v1/accounts") accounts++;
    if (path === "/v1/identity/login" && req.postDataJSON().invite) invitations++;
  });
  await inspectWorker(page);
  await context.route("**/v1/sessions",async route=>{
    if (route.request().method() !== "POST" || ++sessions !== 1) return route.continue();
    // The account is durable. Lose the unkeyed session response after commit.
    expect(accounts).toBe(1);
    expect((await route.fetch()).ok()).toBe(true);
    await route.abort("failed");
  });
  await openSetup(page, drive.setup);
  await credentials(page,"casey",true);
  await expect(page.getByRole("alert")).toBeVisible();
  await expect(heading(page,"Sign in to Drive")).toBeVisible();
  expect(sessions).toBe(1);
  await page.reload();
  await credentials(page,"casey",false);
  await finishSetup(page);
  expect(sessions).toBeGreaterThan(1);
  expect({accounts,invitations}).toEqual({accounts:1,invitations:1});
});

test("an enrolled browser can still open Drive and cancel a scheduled reset", async ({drive, page}) => {
  await inspectWorker(page);
  const created = page.context().waitForEvent("response", r => new URL(r.url()).pathname === "/v1/identity/login" && r.request().method() === "POST");
  await register(page, drive.setup, "reset-test");
  const {token} = await (await created).json();
  // This server, identity and replica live only for this test.
  const reset = await page.request.post(drive.origin + "/v1/me/reset", {data: {id_token: token}});
  expect(reset.ok()).toBe(true);
  await page.reload();
  await expect(heading(page, "My drive")).toBeVisible();
  const review = button(page, "Review reset");
  await expect(review).toBeVisible();
  await review.click();
  await expect(page.getByText(/Account reset scheduled for/)).toBeVisible();
  await screenshot(page, "cancel-reset");
  await button(page, "Cancel account reset").click();
  await expect(review).toHaveCount(0);
  await page.reload();
  await expect(heading(page, "My drive")).toBeVisible();
  await expect(review).toHaveCount(0);
});
