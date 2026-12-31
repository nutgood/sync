import { randomBytes } from "node:crypto";
import { readableHome, inspectWorker, diagnose, expect, openLink, register, test, type Instance } from "./fixtures";
import { action, add, button, bytes, choose, createLink, dialog, edit, field, heading, newFolder, open, screenshot, sync } from "./actions";
import type { Browser, Page } from "@playwright/test";

test("view-only folder links isolate the share, update and stop after revocation", {tag:"@home-profile"}, async ({drive,page,browser}) => {
  diagnose(page);
  await register(page,drive.setup);
  await add(page,"private.txt","private sibling");
  await newFolder(page,"Landscapes");
  await open(page,"Landscapes").click();
  await add(page,"lake.txt","Shoreline");
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  await action(page,"Landscapes","Add star");
  await expect(open(page,"Landscapes").locator(".starred")).toBeVisible();
  const link = await createLink(page,"Landscapes");
  await button(page,"Starred").click();
  await expect(open(page,"Landscapes").locator(".starred")).toBeVisible();
  await action(page,"Landscapes","Remove star");
  await expect(open(page,"Landscapes")).toHaveCount(0);
  await page.getByRole("navigation").getByRole("button",{name:"Shared"}).click();
  await expect(open(page,"Landscapes")).toBeVisible();
  await action(page,"Landscapes","Share");
  await expect(button(page,"Revoke link")).toBeVisible();
  await expect(button(page,"Copy link")).toBeVisible();
  await screenshot(page,"share");
  await button(page,"Close").click();

  const view = await browser.newPage();
  diagnose(view);
  const seen: string[] = [];
  view.context().on("request",req => seen.push(req.url().split("#")[0] + (req.postDataBuffer()?.toString("utf8") ?? "")));
  await openLink(view,link);
  await expect(open(view,"lake.txt")).toBeVisible();
  const viewport = view.viewportSize()!;
  await view.setViewportSize({width:340,height:780});
  await expect(view.locator(".privacy")).toBeVisible();
  await expect(view.locator(".privacy")).toHaveText(readableHome ? "Server-readable" : "End-to-end encrypted");
  await view.setViewportSize(viewport);
  await expect(view.locator(".topbar .privacy")).toBeVisible();
  await expect(view.locator(".privacy")).toHaveText(readableHome ? "Server-readable" : "End-to-end encrypted");
  expect(new URL(view.url()).hash).toBe("");
  await expect(view.getByText("private.txt")).toHaveCount(0);
  await expect(button(view,"Upload")).toHaveCount(0);
  await expect(button(view,"New folder")).toHaveCount(0);
  expect((await bytes(view,() => action(view,"lake.txt","Download"))).data.toString()).toBe("Shoreline");
  expect(await view.evaluate(async () => (await indexedDB.databases()).length)).toBe(0);
  expect(seen.some(data => data.includes(new URL(link).hash.slice(1)))).toBe(false);
  await open(page,"Landscapes").click();
  await add(page,"hill.txt","new file");
  await sync(view);
  await expect(open(view,"hill.txt")).toBeVisible();
  await page.getByRole("navigation").getByRole("button",{name:"Shared"}).click();
  await action(page,"Landscapes","Share");
  await button(page,"Revoke link").click();
  await button(page,"Confirm removal").click();
  await expect(button(page,"Revoke link")).toHaveCount(0);
  await expect(button(page,"Create view-only link")).toBeEnabled();
  await button(page,"Close").click();
  await button(view,"Sync now").click();
  await expect(heading(view,"Link unavailable")).toBeVisible();
  await view.goto(link);
  await expect(heading(view,"Link unavailable")).toBeVisible();
  await view.close();
});

test("single file sharing keeps a live document and isolates each independent link",async ({drive,page,context}) => {
  diagnose(page);
  await register(page,drive.setup);
  const name = "a note.txt";
  await add(page,name,"from owner");
  const link = await createLink(page,name);
  const tab = await context.newPage();
  diagnose(tab);
  await openLink(tab,link);
  const reader = tab.getByRole("region",{name:"File preview"});
  await expect(heading(tab,name)).toBeVisible();
  await expect(reader).toContainText("from owner");
  const find = reader.getByRole("searchbox",{name:"Find in file"});
  await expect(tab.getByRole("searchbox")).toHaveCount(1);
  await find.fill("owner");
  await expect(reader.locator("mark")).toHaveText("owner");
  await find.clear();
  await expect(field(tab,"Search files and folders")).toHaveCount(0);
  await expect(button(tab,"Edit")).toHaveCount(0);
  await expect(button(tab,"Versions")).toHaveCount(0);
  await edit(page,name,"newest text");
  await sync(page); await sync(tab);
  await expect(reader).toContainText("newest text");
  expect((await bytes(tab,() => button(tab,"Download").click())).data.toString()).toBe("newest text");
  await action(page,name,"Share");
  await button(page,"Create another link").click();
  const other = await field(page,"View-only link").inputValue();
  expect(link === other).toBe(false);
  await button(page,"Manage access").click();
  await expect(button(page,"Revoke link")).toHaveCount(2);
  await tab.close();
});

async function seedHistory(page: Page) {
  // Promote first. Versions written before promotion don't belong to this space.
  await createLink(page,"Group");
  await action(page,"Group","Share");
  await button(page,"Revoke link").click();
  await button(page,"Confirm removal").click();
  await expect(button(page,"Create view-only link")).toBeEnabled();
  await button(page,"Close").click();
  await open(page,"Group").click();
  await add(page,"plan.txt","Old private text");
  await sync(page);
  await edit(page,"plan.txt","Current text");
  await sync(page);
  await action(page,"plan.txt","Version history");
  await expect(dialog(page).locator(".activity-row")).toHaveCount(2);
  await button(page,"Close").click();
  await button(page,"More upload options").click();
  await choose(page,"Collaborative document");
  await field(page,"Document name").fill("Shared notes");
  await button(page,"Create document").click();
  await expect(page.getByRole("textbox",{name:"Document text"})).toBeEditable();
  await button(page,"Done").click();
  await sync(page);
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
}

async function inviteWriter(drive: Instance, page: Page, browser: Browser, withHistory = true) {
  diagnose(page);
  await register(page,drive.setup);
  const guest = await browser.newPage();
  await inspectWorker(guest);
  diagnose(guest);
  await register(guest,drive.invite(),"rowan");
  await add(page,"unrelated.txt","not shared");
  await newFolder(page,"Group");
  if (!withHistory) await seedHistory(page);
  await action(page,"Group","Share");
  await field(page,"Username or email").fill("rowan");
  await field(page,"Permission").selectOption("writer");
  const history = field(page,"Include version history");
  const terms = withHistory ? "Includes the history available to the person sharing" : "Current contents and future updates only";
  await expect(history).toBeChecked();
  if (!withHistory) {
    await history.uncheck();
    await screenshot(page,"invite-history");
  }
  await button(page,"Create invitation").click();
  const url = await field(page,"Private invitation").inputValue();
  await expect(dialog(page)).toContainText(terms);
  await button(page,"Manage access").click();
  if (!withHistory) {
    // A fresh form defaults to history. The saved invite must still use the signed choice.
    await button(page,"Close").click();
    await action(page,"Group","Share");
    await expect(history).toBeChecked();
    await button(page,"Show invite").click();
    await expect(dialog(page)).toContainText(terms);
    expect((await field(page,"Private invitation").inputValue()) === url).toBe(true);
    await button(page,"Manage access").click();
  }
  await button(guest,"Shared").click();
  await button(guest,"Open invitation").click();
  await field(guest,"Invitation link").fill(url);
  await button(guest,"Check invitation").click();
  await button(guest,"Accept invitation").click();
  const account = await dialog(guest).locator("code").innerText();
  await button(guest,"Done").click();
  await expect(open(guest,"Group")).toHaveCount(0);
  await button(page,"Refresh access").click();
  await button(page,"Review request").click();
  await expect(dialog(page).locator("code").first()).toHaveText(account);
  await expect(dialog(page)).toContainText(terms);
  if (!withHistory) await screenshot(page,"invite-current-only");
  await button(page,"Grant access").click();
  await expect(field(page,"Member permission")).toHaveValue("writer");
  await button(page,"Close").click();
  if (!withHistory) await sync(page);
  await sync(guest);
  await expect(open(guest,"Group")).toBeVisible();
  await expect(open(guest,"unrelated.txt")).toHaveCount(0);
  await open(guest,"Group").click();
  return guest;
}

test("named current-only invitations withhold previous versions and keep the blank document writable",async ({drive,page,browser}) => {
  const guest = await inviteWriter(drive,page,browser,false);
  try {
    await action(guest,"plan.txt","Version history");
    await expect(dialog(guest).locator(".activity-row")).toHaveCount(1);
    await expect(dialog(guest)).toContainText("Current version");
    await expect(button(guest,"Restore")).toHaveCount(0);
    await button(guest,"Close").click();
    expect((await bytes(guest,() => action(guest,"plan.txt","Download"))).data.toString()).toBe("Current text");
    await open(guest,"Shared notes").click();
    const text = guest.getByRole("textbox",{name:"Document text"});
    await expect(text).toBeEditable();
    await expect(text).toHaveText("");
    await text.fill("Made after approval");
    await button(guest,"Done").click();
    await sync(guest);
    await sync(page);
    await open(page,"Group").click();
    await open(page,"Shared notes").click();
    await expect(page.getByRole("textbox",{name:"Document text"})).toHaveText("Made after approval");
    await button(page,"Done").click();
  } finally {
    await guest.close();
  }
});

test("named writer verifies invitation, edits, then loses write permission",async ({drive,page,browser}) => {
  const guest = await inviteWriter(drive,page,browser);
  await add(guest,"team.txt","From Rowan");
  await open(page,"Group").click();
  await expect(open(page,"team.txt")).toBeVisible();
  await open(page,"team.txt").click();
  await expect(dialog(page).locator("pre")).toHaveText("From Rowan");
  await button(page,"Close").click();
  await page.getByRole("navigation").getByRole("button",{name:"Shared"}).click();
  await action(page,"Group","Share");
  await field(page,"Member permission").selectOption("reader");
  // The select's native value changes before the owner commits the grant.
  await expect(field(page,"Member permission")).toBeEnabled();
  await expect(field(page,"Member permission")).toHaveValue("reader");
  await sync(guest);
  await expect(button(guest,"Upload")).toHaveCount(0);
  await expect(guest.getByText("View only")).toBeVisible();
  await button(page,"Remove").click();
  await button(page,"Confirm removal").click();
  await expect(dialog(page)).toContainText("No direct invitations");
  await button(guest,"Sync now").click();
  await expect(open(guest,"team.txt")).toHaveCount(0);
  await guest.close();
});

test("a refused permission change keeps showing the current permission",async ({drive,page,browser}) => {
  await inspectWorker(page);
  const guest = await inviteWriter(drive,page,browser);
  try {
    await action(page,"Group","Share");
    const permission = field(page,"Member permission");
    await expect(permission).toHaveValue("writer");
    await page.context().route("**/v1/**",route =>
      route.request().method() === "POST" ? route.abort() : route.continue());
    await permission.selectOption("reader");
    await expect(dialog(page).getByRole("alert")).toBeVisible();
    await expect(permission).toBeEnabled();
    await expect(permission).toHaveValue("writer");
    await page.context().unrouteAll();
    await permission.selectOption("reader");
    await expect(permission).toBeEnabled();
    await expect(permission).toHaveValue("reader");
    await expect(dialog(page).getByRole("alert")).toHaveCount(0);
  } finally { await guest.close(); }
});

test("revoking a shared folder preserves a stalled upload for export and leaves My drive writable",async ({drive,page,browser}) => {
  const guest = await inviteWriter(drive,page,browser);
  const file = randomBytes(700_000);
  let resume!: () => void;
  const gate = new Promise<void>(done => resume = done);
  let stalled = false;
  await guest.context().route("**/chunks?reservation=*",async route => {
    stalled = true;
    await gate;
    await route.continue();
  });
  try {
    await add(guest,"unpublished.bin",file,"application/octet-stream");
    await expect.poll(() => stalled).toBe(true);
    await action(page,"Group","Share");
    await button(page,"Remove").click();
    await button(page,"Confirm removal").click();
    await expect(dialog(page)).toContainText("No direct invitations");
    await button(page,"Close").click();
  } finally { resume(); }
  await guest.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  await expect(heading(guest,"My drive")).toBeVisible();
  await button(guest,"Sync now").click();
  await expect(button(guest,"Sync now")).toBeEnabled();
  await button(guest,"Sync details").click();
  await expect(button(guest,"Export")).toBeEnabled();
  await expect(dialog(guest)).toContainText("You no longer have access");
  const saved = await bytes(guest,() => button(guest,"Export").click());
  expect(saved.name).toBe("unpublished.bin");
  expect(saved.data.equals(file)).toBe(true);
  await screenshot(guest,"revoked");
  await button(guest,"Close").click();
  await add(guest,"personal.txt","An unrelated file");
  const link = await createLink(guest,"personal.txt");
  const viewer = await browser.newPage();
  await openLink(viewer,link);
  await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("An unrelated file");
  await viewer.close();
  await button(guest,"Sync details").click();
  await button(guest,"Create checkpoint").click();
  await expect(dialog(guest)).toContainText("Revision ");
  await button(guest,"Discard").click();
  await button(guest,"Discard change").click();
  await expect(dialog(guest)).toContainText("No pending changes");
  await button(guest,"Close").click();
  await open(page,"Group").click();
  await expect(heading(page,"Group")).toBeVisible();
  await expect(open(page,"unpublished.bin")).toHaveCount(0);
  await guest.close();
});

test("closing a stalled preview frees the reader before the old response arrives",async ({drive,page,browser}) => {
  await register(page,drive.setup,"luis");
  await newFolder(page,"Archive");
  await open(page,"Archive").click();
  await newFolder(page,"Journal");
  await open(page,"Journal").click();
  const contents = randomBytes(260_000).toString("base64");
  await add(page,"large.txt",contents);
  await add(page,"title.txt","Open this one next");
  await sync(page);
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  const link = await createLink(page,"Archive");
  const viewer = await browser.newPage();
  try {
    await openLink(viewer,link);
    // List mode keeps both files out of the thumbnail cache.
    await button(viewer,"List view").click();
    await open(viewer,"Journal").click();
    await expect(open(viewer,"large.txt")).toBeVisible();
    let release!: () => void;
    const gate = new Promise<void>(done => release = done);
    let stalled = false;
    await viewer.context().route("**/chunks/read",async route => {
      stalled = true;
      await gate;
      await route.continue().catch(() => {}); // The browser may have cancelled it already.
    },{times:1});
    try {
      await open(viewer,"large.txt").click();
      await expect.poll(() => stalled).toBe(true);
      await button(viewer,"Close").click();
      await open(viewer,"title.txt").click();
      await expect(dialog(viewer).locator("pre")).toHaveText("Open this one next",{timeout:4000});
    } finally { release(); }
    await button(viewer,"Close").click();
    const again = await bytes(viewer,() => action(viewer,"large.txt","Download"));
    expect(again.data.toString() === contents).toBe(true);
  } finally { await viewer.close(); }
});

test("a stalled download cannot block a preview or mix the two files",async ({drive,page,browser}) => {
  await register(page,drive.setup,"casey");
  await newFolder(page,"Collection");
  await open(page,"Collection").click();
  const payload = randomBytes(910_000);
  const note = "Read this while the archive downloads.\nSecond line.";
  await add(page,"archive.bin",payload,"application/octet-stream");
  await add(page,"note.txt",note);
  await sync(page);
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  const link = await createLink(page,"Collection");
  const viewer = await browser.newPage();
  try {
    await openLink(viewer,link);
    await expect(open(viewer,"note.txt").locator(".text-mini")).toContainText("Second line.");
    let release!: () => void;
    const gate = new Promise<void>(done => release = done);
    let stalled = false;
    await viewer.context().route("**/chunks/read",async route => {
      stalled = true;
      await gate;
      await route.continue();
    },{times:1});
    const saved = bytes(viewer,() => action(viewer,"archive.bin","Download"));
    try {
      await expect.poll(() => stalled).toBe(true);
      await open(viewer,"note.txt").click();
      await expect(dialog(viewer).locator("pre")).toHaveText(note,{timeout:4000});
    } finally {
      release();
      const result = await saved;
      expect(result.name).toBe("archive.bin");
      expect(result.data.equals(payload)).toBe(true);
    }
    await button(viewer,"Close").click();
    const downloaded = await bytes(viewer,() => action(viewer,"note.txt","Download"));
    expect(downloaded.data.toString()).toBe(note);
  } finally { await viewer.close(); }
});

test("a photo link opens directly into a responsive reader and closes on revocation", {tag:"@home-profile"}, async ({drive,page,browser}) => {
  await register(page,drive.setup,"avery");
  await button(page,"Add sample files").click();
  await expect(open(page,"Travel plans")).toBeVisible();
  await expect(page.locator(".transfer")).toHaveCount(0);
  const name = "First light.jpg";
  const link = await createLink(page,name);
  const viewer = await browser.newPage({viewport:{width:390,height:844}});
  try {
    await openLink(viewer,link);
    const reader = viewer.getByRole("region",{name:"File preview"});
    const photo = reader.getByRole("img",{name,exact:true});
    await expect(photo).toBeVisible();
    await photo.evaluate((image: HTMLImageElement) => image.decode());
    expect(new URL(viewer.url()).hash).toBe("");
    await expect(button(viewer,"Share")).toHaveCount(0);
    await expect(viewer.getByRole("searchbox")).toHaveCount(0);
    await screenshot(viewer,"shared-mobile");
    await viewer.setViewportSize({width:320,height:688});
    await expect(viewer.locator(".heading .privacy")).toHaveText(readableHome ? "Server-readable" : "End-to-end encrypted");
    await expect(viewer.locator(".heading .privacy")).toBeVisible();
    for (const css of [".scroller",".topbar"]) {
      expect(await viewer.locator(css).evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    }
    await viewer.setViewportSize({width:1440,height:920});
    await screenshot(viewer,"shared-reader");
    const ownerBytes = await bytes(page,() => action(page,name,"Download"));
    const downloaded = await bytes(viewer,() => button(viewer,"Download").click());
    expect(downloaded.data.equals(ownerBytes.data)).toBe(true);
    await action(page,name,"Share");
    await button(page,"Revoke link").click();
    await button(page,"Confirm removal").click();
    await expect(button(page,"Revoke link")).toHaveCount(0);
    await button(viewer,"Sync now").click();
    await expect(heading(viewer,"Link unavailable")).toBeVisible();
    await expect(reader).toHaveCount(0);
    await expect(viewer.getByRole("alert")).toContainText("owner may have revoked");
    await viewer.setViewportSize({width:390,height:844});
    await screenshot(viewer,"link-ended");
    // An unsuccessful refresh cannot undo an earlier denial.
    await viewer.context().setOffline(true);
    await button(viewer,"Try again").click();
    await expect(viewer.getByRole("status")).toContainText("Reconnect");
    await expect(reader).toHaveCount(0);
    await viewer.context().setOffline(false);
    await button(viewer,"Try again").click();
    await expect(viewer.getByRole("status")).toHaveCount(0);
    await expect(heading(viewer,"Link unavailable")).toBeVisible();
    await expect(reader).toHaveCount(0);
    await button(viewer,"Go to sign in").click();
    await expect(button(viewer,"Sign in")).toBeVisible();
  } finally { await viewer.close(); }
});

test("a shared link can retry its first load without restoring its secret to the address bar",async ({drive,page,browser}) => {
  await register(page,drive.setup,"wren");
  await add(page,"directions.txt","Take the trail");
  const link = await createLink(page,"directions.txt");
  const viewer = await browser.newPage();
  try {
    const url = new URL(link);
    await openLink(viewer,url.origin + url.pathname);
    await expect(viewer.getByRole("alert")).toContainText("complete link");
    await viewer.context().route("**/v1/**",route => route.abort());
    await viewer.goto(link);
    await expect(heading(viewer,"Link unavailable")).toBeVisible();
    expect(viewer.url() === drive.origin + "/").toBe(true);
    await viewer.context().unroute("**/v1/**");
    await button(viewer,"Try again").click();
    await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("Take the trail");
    expect(viewer.url() === drive.origin + "/").toBe(true);
    await expect(viewer.getByRole("alert")).toHaveCount(0);
  } finally { await viewer.close(); }
});

test("invited document editors share a directional selection without disclosing device labels",async ({drive,page,browser}) => {
  const other = await inviteWriter(drive,page,browser);
  const text = (p:Page) => p.getByRole("textbox",{name:"Document text"});
  const mark = (p:Page) => p.locator(".remote-caret");
  try {
    await open(page,"Group").click();
    await button(page,"More upload options").click();
    await choose(page,"Collaborative document");
    await field(page,"Document name").fill("North trail");
    await button(page,"Create document").click();
    await text(page).fill("Pass 🗺️ · Birch ridge");
    await button(page,"Done").click();
    await sync(page);
    await open(other,"North trail").click();
    await expect(text(other)).toBeEditable();
    await open(page,"North trail").click();
    await expect(text(page)).toHaveText("Pass 🗺️ · Birch ridge");
    await text(other).click();
    await other.keyboard.press("Control+End");
    for (let i=0; i<5; i++) await other.keyboard.press("Shift+ArrowLeft");
    await expect(dialog(page)).toContainText("2 editing");
    await expect(mark(page)).toHaveText(/^Editor [0-9a-f]{5}$/);
    await expect(page.locator(".remote-selection").first()).toBeVisible();
    await expect.poll(() => text(page).evaluate(el => {
      const range = document.createRange();
      const word = el.firstChild!;
      range.setStart(word,word.textContent!.length - 5);
      range.setEnd(word,word.textContent!.length);
      const final = range.getBoundingClientRect();
      const cursor = document.querySelector(".remote-caret")!.getBoundingClientRect();
      const highlight = document.querySelector(".remote-selection")!.getBoundingClientRect();
      return Math.max(Math.abs(final.left-cursor.left-cursor.width/2),Math.abs(final.width-highlight.width));
    })).toBeLessThan(3);
    await screenshot(page,"invited-cursor");
    await other.keyboard.insertText("forest");
    await expect(text(page)).toHaveText("Pass 🗺️ · Birch forest");
    await expect(page.locator(".remote-selection")).toHaveCount(0);
    await button(other,"Done").click();
    await expect(mark(page)).toHaveCount(0);
    await expect(dialog(page)).not.toContainText("2 editing");
    await button(page,"Done").click();
  } finally { await other.close(); }
});

test("a shared file opens after a short rate limit on its change log",async ({drive,page,browser}) => {
  await register(page,drive.setup,"brook");
  await add(page,"directions.txt","Take the trail");
  const link = await createLink(page,"directions.txt");
  const viewer = await browser.newPage();
  try {
    const reads: {url:string, time:number}[] = [];
    await viewer.context().route("**/v1/spaces/*/log?*", route => {
      const request = route.request();
      if (request.method() !== "GET") return route.continue();
      reads.push({url:request.url(), time:performance.now()});
      if (reads.length === 1) return route.fulfill({status:429,headers:{"Retry-After":"1"}});
      return route.continue();
    });
    await openLink(viewer,link);
    await expect(viewer.getByRole("region",{name:"File preview"})).toContainText("Take the trail");
    expect(reads.length).toBe(2);
    expect(reads[1].url === reads[0].url).toBe(true);
    expect(reads[1].time - reads[0].time).toBeGreaterThanOrEqual(950);
    expect(viewer.url() === drive.origin + "/").toBe(true);
  } finally { await viewer.close(); }
});
