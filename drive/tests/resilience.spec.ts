import type { Page } from "@playwright/test";
import { inspectWorker, expect, password, openLink, register, shortLogin, test } from "./fixtures";
import { action, add, button, bytes, dialog, edit, field, heading, newFolder, open, pair, sync } from "./actions";

async function root(page: Page) {
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  await expect(heading(page,"My drive")).toBeVisible();
}

async function trash(page: Page, name: string) {
  await action(page,name,"Move to trash");
  await button(page,"Move to trash").click();
  await expect(open(page,name)).toHaveCount(0);
}

async function share(page: Page, name: string) {
  await action(page,name,"Share");
  await button(page,"Create view-only link").click();
  const url = await field(page,"View-only link").inputValue();
  await button(page,"Done").click();
  return url;
}

async function checkFile(page: Page, name: string, expected: string) {
  const file = await bytes(page,() => action(page,name,"Download"));
  expect(file.data.toString()).toBe(expected);
}

test("an unlocked device renews after login expiry without interrupting an edit",async ({drive,page,context}) => {
  await inspectWorker(page);
  const login = await shortLogin(context);
  await register(page,drive.setup,"avery");
  await add(page,"travel.txt","original");
  await sync(page);
  await open(page,"travel.txt").click();
  await button(page,"Edit").click();
  const contents = field(page,"Contents");
  await contents.fill("A long editing session");
  await login.waitForExpiry();
  let expired = false;
  let proofOnly = false;
  await context.route("**/v1/**",async route => {
    const request = route.request();
    if (!expired && request.headers()["fsync-mac"]) {
      expired = true;
      return route.fulfill({status:401,body:""});
    }
    if (request.method() === "POST" && new URL(request.url()).pathname.endsWith("/v1/sessions")) {
      proofOnly = request.postDataJSON().id_token == null;
    }
    await route.continue();
  });
  await page.evaluate(() => window.dispatchEvent(new Event("online")));
  await expect.poll(() => expired && proofOnly).toBe(true);
  await expect(contents).toHaveValue("A long editing session");
  await button(page,"Save version").click();
  await expect(dialog(page)).toHaveCount(0);
  await sync(page);
  expect(login.count()).toBe(1);
  await checkFile(page,"travel.txt","A long editing session");
});

test("reconnecting keeps an unsaved edit open and writable",async ({drive,page,context}) => {
  await inspectWorker(page);
  await register(page,drive.setup,"avery");
  await add(page,"draft.txt","original");
  await sync(page);
  await open(page,"draft.txt").click();
  await button(page,"Edit").click();
  const contents = page.getByRole("textbox",{name:"Contents",exact:true});
  const draft = "Still editing\nSecond line";
  await contents.fill(draft);

  // Invalidate one signed request, then require fresh credentials on session open.
  // The real login and all subsequent session requests go to the local host.
  let stage: "signed" | "session" | "done" = "signed";
  await context.route("**/v1/**",async route => {
    const request = route.request();
    if (stage === "signed" && request.headers()["fsync-mac"]) {
      stage = "session";
      return route.fulfill({status:401,body:""});
    }
    if (stage === "session" && request.method() === "POST" && new URL(request.url()).pathname.endsWith("/v1/sessions")) {
      stage = "done";
      return route.fulfill({status:401,json:{
        type:"urn:fsync:error:signin_required",title:"Sign in required",
        status:401,code:"signin_required",
      }});
    }
    await route.continue();
  });
  // Trigger the normal connectivity listener while the modal blocks the toolbar.
  await page.evaluate(() => window.dispatchEvent(new Event("online")));
  const reconnect = page.getByRole("dialog",{name:"Reconnect to Drive"});
  await expect(reconnect).toBeVisible();
  expect(stage).toBe("done");
  await reconnect.getByLabel("Password").fill(password);
  await reconnect.getByRole("button",{name:"Reconnect",exact:true}).click();
  await expect(reconnect).toHaveCount(0);
  await expect(contents).toHaveValue(draft);
  await button(page,"Save version").click();
  await expect(dialog(page)).toHaveCount(0);
  await sync(page);
  await checkFile(page,"draft.txt",draft);
});

test("a stale edit of a shared file saves a private copy beside its mount",async ({drive,page,browser}) => {
  await register(page,drive.setup,"blair");
  const name = "story.txt";
  await newFolder(page,"Writing");
  await open(page,"Writing").click();
  await add(page,name,"first version");
  const link = await share(page,name);
  await sync(page);

  const other = await browser.newPage();
  try {
    await pair(page,other,drive.origin,"blair","Laptop");
    await open(other,"Writing").click();

    await open(page,name).click();
    await button(page,"Edit").click();
    await field(page,"Contents").fill("local draft");
    await edit(other,name,"remote revision");
    await expect(page.locator(".text-mini")).toContainText("remote revision");
    await button(page,"Save version").click();
    await expect(dialog(page).getByRole("alert")).toContainText(/reopen|changed/i);
    await button(page,"Save a copy").click();
    await button(page,"Create file").click();
    const copy = "Copy of " + name;
    await expect(open(other,copy)).toBeVisible();
    await checkFile(other,copy,"local draft");
    await checkFile(other,name,"remote revision");
    await root(page);
    await expect(open(page,copy)).toHaveCount(0);
    await other.goto(link);
    await expect(heading(other,name)).toBeVisible();
    await expect(other.getByRole("region",{name:"File preview"})).toContainText("remote revision");
    await expect(other.getByText(copy,{exact:true})).toHaveCount(0);
    await expect(other.getByText("local draft",{exact:true})).toHaveCount(0);
  } finally { await other.close(); }
});

for (const state of ["shared","trashed"] as const) {
  test("restore to My drive when the original folder was later " + state,async ({drive,page,context}) => {
    await register(page,drive.setup,"casey");
    await newFolder(page,"Archive");
    await open(page,"Archive").click();
    await add(page,"private.txt","private draft");
    await trash(page,"private.txt");
    await root(page);
    let link: string | undefined;
    if (state === "shared") link = await share(page,"Archive");
    else await trash(page,"Archive");
    await button(page,"Trash").click();
    await action(page,"private.txt","Restore");
    await expect(button(page,"More actions for private.txt")).toHaveCount(0);
    await root(page);
    await checkFile(page,"private.txt","private draft");
    if (link) {
      await sync(page);
      const viewer = await context.newPage();
      await openLink(viewer,link);
      await expect(heading(viewer,"Archive")).toBeVisible();
      await expect(open(viewer,"private.txt")).toHaveCount(0);
    }
  });
}

test("an owner can revoke a live link from Trash",async ({drive,page,context}) => {
  await register(page,drive.setup,"drew");
  const name = "shared.txt";
  await add(page,name,"shared text");
  const link = await share(page,name);
  await trash(page,name);
  await button(page,"Trash").click();
  const viewer = await context.newPage();
  await openLink(viewer,link);
  await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("shared text");
  await action(page,name,"Manage access");
  await button(page,"Revoke link").click();
  await button(page,"Confirm removal").click();
  await expect(button(page,"Revoke link")).toHaveCount(0);
  await button(viewer,"Sync now").click();
  await expect(heading(viewer,"Link unavailable")).toBeVisible();
});

test("a share inside a trashed parent stays manageable without restoring it",async ({drive,page,context}) => {
  await register(page,drive.setup,"ellie");
  await newFolder(page,"Parent");
  await open(page,"Parent").click();
  await add(page,"exhibit.txt","display copy");
  const link = await share(page,"exhibit.txt");
  await root(page);
  await trash(page,"Parent");
  const viewer = await context.newPage();
  await openLink(viewer,link);
  await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("display copy");
  await button(page,"Trash").click();
  await expect(button(page,"Details for exhibit.txt")).toBeVisible();
  await button(page,"Shared").click();
  await expect(button(page,"Details for exhibit.txt")).toBeVisible();
  await action(page,"exhibit.txt","Manage access");
  await button(page,"Revoke link").click();
  await button(page,"Confirm removal").click();
  await expect(button(page,"Revoke link")).toHaveCount(0);
  await button(page,"Close").click();
  await viewer.goto(link);
  await expect(heading(viewer,"Link unavailable")).toBeVisible();
  await root(page);
  await expect(open(page,"Parent")).toHaveCount(0);
});

test("a link poll that loses connectivity preserves the last verified view",async ({drive,page,browser}) => {
  await register(page,drive.setup,"sam");
  await add(page,"map.txt","The way home");
  const link = await share(page,"map.txt");
  const viewer = await browser.newPage();
  try {
    await openLink(viewer,link);
    await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("The way home");
    await viewer.context().setOffline(true);
    await button(viewer,"Sync now").click();
    await expect(viewer.getByText(/last verified copy/)).toBeVisible();
    await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("The way home");
    await viewer.context().setOffline(false);
    await expect(viewer.getByText(/last verified copy/)).toHaveCount(0);
    await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("The way home");
  } finally { await viewer.close(); }
});

test("Restore as keeps a replacement and the trashed version after reload",async ({drive,page}) => {
  await register(page,drive.setup,"blair");
  await add(page,"draft.txt","original");
  await sync(page);
  await trash(page,"draft.txt");
  await add(page,"draft.txt","replacement");
  await add(page,"taken.txt","existing");
  await sync(page);
  await button(page,"Trash").click();
  await action(page,"draft.txt","Restore as…");
  await field(page,"Name").fill("taken.txt");
  await button(page,"Restore").click();
  await expect(dialog(page).getByRole("alert")).toContainText("already exists");
  await field(page,"Name").fill("first draft.txt");
  await button(page,"Restore").click();
  await expect(dialog(page)).toHaveCount(0);
  await sync(page);
  await page.reload();
  await checkFile(page,"draft.txt","replacement");
  await checkFile(page,"first draft.txt","original");
  await checkFile(page,"taken.txt","existing");
});
