import { randomUUID } from "node:crypto";
import { cpSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import type { Page } from "@playwright/test";
import { strFromU8, strToU8, unzipSync, zipSync } from "fflate";
import { expect, register, test, type Instance } from "./fixtures";
import { add, button, createLink, dialog, heading, newFolder, open, pair, reloadDocument, screenshot, sync } from "./actions";
import { blank } from "../src/office/new";

// The next release has the same app under new hashed names, like a real
// update. The host serves only that release and returns 404 for the last one.
function nextRelease() {
  const web=test.info().outputPath("next");
  cpSync("dist",web,{recursive:true,filter:path=>!/\.(br|gz)$/.test(path)});
  const assets=resolve(web,"assets");
  const names=new Map(readdirSync(assets).flatMap(name=>{
    const [,stem,hash,ext]=/^(.+)-([\w-]{8})(\.\w+)$/.exec(name) ?? [];
    return hash ? [[name,stem+"-"+hash.slice(4)+hash.slice(0,4)+ext]] : [];
  }));
  expect(names.size).toBeGreaterThan(20);
  const rename=(text:string)=>{
    for (const [from,to] of names) text=text.replaceAll(from,to);
    return text;
  };
  for (const name of readdirSync(assets)) {
    const path=resolve(assets,name);
    const data=readFileSync(path);
    rmSync(path);
    writeFileSync(resolve(assets,names.get(name)??name),/\.(js|css)$/.test(name) ? rename(data.toString()) : data);
  }
  const index=resolve(web,"index.html");
  writeFileSync(index,rename(readFileSync(index,"utf8")));
  return web;
}
function without(pattern:RegExp) {
  const web=test.info().outputPath("partial-"+randomUUID());
  cpSync("dist",web,{recursive:true,filter:path=>!pattern.test(path)});
  return web;
}
async function serve(drive:Instance,web?:string) {
  await drive.stop();
  await drive.start(false,web);
}

// Survives everything except a new document.
const mark=(page:Page)=>page.evaluate(()=>{(window as Window & {original?:boolean}).original=true;});
const original=(page:Page)=>page.evaluate(()=>(window as Window & {original?:boolean}).original===true);
const updated="Drive was updated. Save your work, then reload this page.";
const banner=(page:Page)=>page.locator(".banner").filter({hasText:"Drive was updated"});
const connection="Couldn’t load this part of Drive. Check your connection and try again.";

const xhtml=(body:string)=>strToU8('<html xmlns="http://www.w3.org/1999/xhtml"><body>'+body+'</body></html>');
const book=Buffer.from(zipSync({
  mimetype:[strToU8("application/epub+zip"),{level:0}],
  "META-INF/container.xml":strToU8('<container><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>'),
  "book.opf":strToU8('<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Tides</dc:title></metadata>'+
    '<manifest><item id="a" href="one.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="a"/></spine></package>'),
  "one.xhtml":xhtml("<h1>Low water</h1>"),
}));
const reader=(page:Page)=>page.getByRole("article",{name:"Book reader"});

test("a tab from the previous release explains every missing file and reloads only on request",async({drive,page})=>{
  await register(page,drive.setup);
  await add(page,"Tides.epub",book,"application/epub+zip");
  await add(page,"Notes.md","# Harbour\n\nBring a **lamp**.","text/markdown");
  await sync(page);
  await mark(page);
  await serve(drive,nextRelease());

  await open(page,"Tides.epub").click();
  await expect(dialog(page).getByRole("alert")).toHaveText(updated);
  await button(page,"Close").click();
  await expect(banner(page)).toBeVisible();
  await open(page,"Notes.md").click();
  await expect(dialog(page)).toContainText(updated+" Showing source text.");
  await expect(dialog(page).locator("pre")).toContainText("Bring a **lamp**.");
  await button(page,"Close").click();
  const missed=page.waitForResponse(r=>/\/Workspace-[^/]+\.js$/.test(r.url()) && r.status()===404);
  await button(page,"New Office file").click();
  await missed;
  await expect(dialog(page)).toHaveCount(0);
  await expect(page.getByRole("alert")).toHaveCount(1);
  expect(await original(page)).toBe(true);
  await screenshot(page,"outdated");
  await page.setViewportSize({width:390,height:844});
  await expect(button(page,"Reload Drive")).toBeInViewport({ratio:1});
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  await screenshot(page,"outdated-mobile");

  await Promise.all([page.waitForEvent("load"),button(page,"Reload Drive").click()]);
  await open(page,"Tides.epub").click();
  await expect(reader(page).getByRole("heading")).toHaveText("Low water");
  await button(page,"Close").click();
  await expect(banner(page)).toHaveCount(0);
});

test("an Office window that was already loaded names the update for the parts it lacks",async({drive,page,context})=>{
  await register(page,drive.setup);
  await add(page,"Letter.odt",Buffer.from(await blank("odt").arrayBuffer()),blank("odt").type);
  await sync(page);
  await reloadDocument(page);
  await open(page,"Letter.odt").click();
  await expect(dialog(page).getByText("Blank page")).toBeVisible();
  await button(page,"Close file").click();
  const other=await context.newPage();
  await other.goto(drive.origin);
  await expect(heading(other,"My drive").or(button(other,"Sign in"))).toBeVisible();
  const shared=await heading(other,"My drive").isVisible();
  await serve(drive,nextRelease());
  await add(page,"Chart.pdf","%PDF-1.4\n","application/pdf");
  await open(page,"Chart.pdf").click();
  await expect(dialog(page)).toContainText(updated);
  await button(page,"Close file").click();
  await expect(banner(page)).toBeVisible();
  // One worker serves every tab, so the others keep the old release alive.
  if (shared) await expect(banner(page)).toContainText("close the other Drive tabs");
  await other.close();
  await expect(banner(page)).toHaveText(/Save your work, then reload\./);
  // Files this tab used before the update still come from the browser cache.
  await open(page,"Letter.odt").click();
  await expect(dialog(page)).not.toContainText(updated);
  await expect(dialog(page).getByText("Preview unavailable")).toHaveCount(0);
});

test("an open draft survives an update and saves before the reload",async({drive,page})=>{
  await register(page,drive.setup);
  await add(page,"Notes.txt","First line");
  await sync(page);
  await open(page,"Notes.txt").click();
  await button(page,"Edit").click();
  const contents=page.getByRole("textbox",{name:"Contents",exact:true});
  await contents.fill("Typed before the update");
  await mark(page);
  await serve(drive,nextRelease());
  await contents.fill("Typed after the update");
  // Every guard answers the reload button the way it answers the browser.
  const guarded=()=>page.evaluate(()=>!window.dispatchEvent(new Event("beforeunload",{cancelable:true})));
  expect(await guarded()).toBe(true);
  await button(page,"Save version").click();
  await expect(dialog(page)).toHaveCount(0);
  await sync(page);
  expect(await original(page)).toBe(true);
  await expect.poll(guarded).toBe(false);
  await reloadDocument(page);
  await open(page,"Notes.txt").click();
  await expect(dialog(page)).toContainText("Typed after the update");
});

for(const fault of ["offline","mismatch","updated"] as const)
test("an Office download failure keeps the local preview usable – "+fault,async({drive,page,context,browserName})=>{
  test.skip(browserName!=="chromium","Requires WebGL in a worker");
  let failDownload!:()=>void;
  const downloading=new Promise<void>(resolve=>failDownload=resolve);
  await context.route("https://cdn.zetaoffice.net/**",async route=>{
    await downloading;
    if(fault==="offline") await route.abort().catch(()=>{});
    else await route.fulfill({body:"wrong version",contentType:"application/octet-stream",
      headers:{"Access-Control-Allow-Origin":"*","Cross-Origin-Resource-Policy":"cross-origin"}}).catch(()=>{});
  });
  try {
    await register(page,drive.setup);
    await add(page,"Letter.odt",Buffer.from(await blank("odt").arrayBuffer()),blank("odt").type);
    await sync(page);
    await open(page,"Letter.odt").click();
    await expect(page.getByRole("progressbar",{name:"Office download"})).toBeVisible();
    await expect(dialog(page).getByText("Blank page")).toBeVisible();
    if(fault!=="mismatch") await serve(drive,nextRelease());
    failDownload();
    if(fault==="updated") {
      await expect(banner(page)).toBeVisible();
      await expect(dialog(page)).not.toContainText("Ask your administrator");
    } else {
      await expect(dialog(page)).toContainText(fault==="offline"?"Office couldn’t finish downloading.":"matching Office mirror");
      await expect(banner(page)).toHaveCount(0);
    }
    await expect(button(page,"Retry Office")).toBeVisible();
    await expect(dialog(page).getByText("Blank page")).toBeVisible();
  } finally { failDownload(); }
});

test("a saved cover does not hide a missing Office reader",async({drive,page,browser})=>{
  await register(page,drive.setup);
  const deck=blank("odp");
  const files=unzipSync(new Uint8Array(await deck.arrayBuffer()));
  files["content.xml"]=strToU8(strFromU8(files["content.xml"]).replace(
    /<draw:page [\s\S]*?<\/draw:page>/,slide=>slide+slide.replace("Slide 1","Slide 2")));
  await add(page,"Slides.odp",Buffer.from(zipSync(files)),deck.type);
  await expect(open(page,"Slides.odp").locator("img.office-cover")).toBeVisible();
  await sync(page);
  // Another browser has the encrypted cover but no cached file parser.
  const peer=await browser.newPage();
  let release!:()=>void;
  const loading=new Promise<void>(resolve=>release=resolve);
  try {
    await pair(page,peer,drive.origin);
    await expect(open(peer,"Slides.odp").locator("img.office-cover")).toBeVisible();
    await serve(drive,without(/archive\.worker-/));
    const miss=peer.waitForResponse(r=>/\/archive\.worker-[^/]+\.js$/.test(r.url()) && r.status()===404);
    await peer.context().route(/\/archive\.worker-[^/]+\.js$/,async route=>{
      await loading;
      await route.continue();
    });
    await open(peer,"Slides.odp").click();
    await expect(dialog(peer).getByRole("img",{name:"First page"})).toBeVisible();
    await expect(button(peer,"Next slide")).toBeDisabled();
    await peer.keyboard.press("PageDown");
    release();
    await miss;
    await expect(dialog(peer).getByRole("alert")).toContainText("Only the first page is available.");
    await expect(dialog(peer).getByRole("img",{name:"First page"})).toBeVisible();
    await expect(button(peer,"Next slide")).toBeDisabled();
    await peer.keyboard.press("PageDown");
    await expect(dialog(peer).getByText("Slide 1 of 2")).toBeVisible();
  } finally { release(); await peer.close(); }
});

for (const force of [false,true]) test(force ? "a confirmed reload preserves the session and pending writes" :
  "reloading waits for unsynced changes unless the user insists",async({drive,page})=>{
  await register(page,drive.setup);
  await add(page,"Tides.epub",book,"application/epub+zip");
  await sync(page);
  await mark(page);
  const web=nextRelease();
  await serve(drive,web);
  await open(page,"Tides.epub").click();
  await button(page,"Close").click();
  await expect(banner(page)).toBeVisible();
  await drive.stop();
  await add(page,"Offline.txt","Written while the host was away");

  await button(page,"Reload Drive").click();
  await expect(page.getByText("Some work isn’t saved or synced yet.",{exact:false})).toBeVisible();
  if (!force) await screenshot(page,"outdated-unsynced");
  // Declining keeps both the document and its normal unload guard.
  const asked=page.waitForEvent("dialog");
  const click=button(page,"Reload anyway").click();
  const question=await asked;
  expect(question.type()).toBe("confirm");
  expect(question.message()).toContain("may lose changes");
  await question.dismiss();
  await click;
  expect(await original(page)).toBe(true);
  await expect(open(page,"Offline.txt")).toBeVisible();

  expect(await page.evaluate(()=>!window.dispatchEvent(new Event("beforeunload",{cancelable:true})))).toBe(true);
  if (force) {
    const prompt=page.waitForEvent("dialog");
    const proceed=button(page,"Reload anyway").click();
    const confirm=await prompt;
    await drive.start(false,web);
    await Promise.all([page.waitForEvent("load"),confirm.accept(),proceed]);
  } else {
    await drive.start(false,web);
    await expect(page.locator("#sync-status")).toHaveText("Synced",{timeout:60_000});
    await Promise.all([page.waitForEvent("load"),button(page,"Reload Drive").click()]);
  }
  expect(await original(page)).toBe(false);
  await open(page,"Offline.txt").click();
  await expect(dialog(page)).toContainText("Written while the host was away");
});

test("a lost connection or an unrelated page never looks like an update",async({drive,page})=>{
  await register(page,drive.setup);
  await add(page,"Tides.epub",book,"application/epub+zip");
  await sync(page);
  await mark(page);
  const attempt=async()=>{
    await open(page,"Tides.epub").click();
    await expect(dialog(page).getByRole("alert")).toHaveText(connection);
    await button(page,"Close").click();
    await expect(banner(page)).toHaveCount(0);
  };
  await drive.stop();
  await attempt();
  await button(page,"New Office file").click();
  await expect(page.locator(".banner").filter({hasText:connection})).toBeVisible();
  // The styles can come back before the script. This failure must not
  // poison the browser's module map for the rest of the session.
  await drive.start(false,without(/PackageView-.*\.js/));
  const failed=page.waitForResponse(r=>/\/PackageView-[^/]+\.js$/.test(r.url()) && r.status()===404);
  await attempt();
  expect((await failed).request().resourceType()).toBe("fetch");
  // A network's sign-in page also answers with HTML and scripts.
  await page.route(drive.origin+"/",route=>route.fulfill({contentType:"text/html",
    body:'<!doctype html><title>Wi-Fi</title><script type="module" src="/portal.js"></script>'}));
  await attempt();
  await page.unroute(drive.origin+"/");
  await serve(drive);
  await open(page,"Tides.epub").click();
  await expect(reader(page).getByRole("heading")).toHaveText("Low water");
  expect(await original(page)).toBe(true);
});

test("Drive and Admin recover when a page loads without its app",async({drive,page,browser})=>{
  await register(page,drive.setup);
  await add(page,"Journal.txt","Evening light");
  const link=await createLink(page,"Journal.txt");
  await page.close();
  await serve(drive,without(/assets\/(App|Admin)-/));
  const guest=await browser.newPage();
  const admin=await browser.newPage();
  const visitor=await browser.newPage();
  try {
    await guest.goto(link);
    await expect(heading(guest,"Drive couldn’t start")).toBeVisible();
    await screenshot(guest,"start-failed");
    await admin.goto(drive.origin+"/admin/#users");
    await expect(heading(admin,"Sync admin couldn’t start")).toBeVisible();
    await screenshot(admin,"admin-start-failed");
    await serve(drive);
    await button(guest,"Reload Drive").click();
    await expect(guest.getByRole("region",{name:"File preview"})).toContainText("Evening light");
    await button(admin,"Reload Sync admin").click();
    await expect(heading(admin,"Administrator sign-in")).toBeVisible();
    expect(new URL(admin.url()).hash).toBe("#users");
    await expect(admin.locator("#slow-start")).toHaveCount(0);

    // The page's own script is gone, so nothing can run on it.
    await serve(drive,without(/assets\/index-[\w-]{8}\.js/));
    await visitor.goto(drive.origin);
    await expect(heading(visitor,"Still loading")).toBeHidden();
    await expect(heading(visitor,"Still loading")).toBeVisible();
    await screenshot(visitor,"slow-start");
  } finally { for (const tab of [guest,admin,visitor]) await tab.close(); }
});

test("a visitor returns to a shared link after an update, and staying keeps it out of the address bar",async({drive,page,browser})=>{
  await register(page,drive.setup);
  await newFolder(page,"Library");
  await open(page,"Library").click();
  await add(page,"Tides.epub",book,"application/epub+zip");
  await sync(page);
  await page.goBack();
  const link=await createLink(page,"Library");
  const web=nextRelease();
  const visitor=await browser.newPage();
  const busy=await browser.newPage();
  try {
    for (const tab of [visitor,busy]) {
      await tab.goto(link);
      await expect(open(tab,"Tides.epub")).toBeVisible();
      await mark(tab);
    }
    await serve(drive,web);
    for (const tab of [visitor,busy]) {
      await open(tab,"Tides.epub").click();
      await expect(dialog(tab).getByRole("alert")).toHaveText(updated);
      await button(tab,"Close").click();
      await expect(banner(tab)).toBeVisible();
      expect(tab.url()).toBe(drive.origin+"/");
    }
    const reopened=async(tab:Page)=>{
      await expect(open(tab,"Tides.epub")).toBeVisible();
      expect(await original(tab)).toBe(false);
      expect(tab.url()).toBe(drive.origin+"/");
      await open(tab,"Tides.epub").click();
      await expect(reader(tab).getByRole("heading")).toHaveText("Low water");
      await button(tab,"Close").click();
    };
    await Promise.all([visitor.waitForEvent("load"),button(visitor,"Reload Drive").click()]);
    await reopened(visitor);
    // Going back to a page that the browser kept in memory starts it again.
    await mark(visitor);
    await Promise.all([visitor.waitForEvent("load"),visitor.evaluate(()=>{
      dispatchEvent(new PageTransitionEvent("pagehide",{persisted:true}));
      dispatchEvent(new PageTransitionEvent("pageshow",{persisted:true}));
    })]);
    await reopened(visitor);

    // For example, a download that is still being prepared.
    await busy.evaluate(()=>addEventListener("beforeunload",e=>{ e.preventDefault(); e.returnValue=true; }));
    await button(busy,"Reload Drive").click();
    const answer=async(accept:boolean)=>{
      const asked=busy.waitForEvent("dialog");
      const click=button(busy,"Reload anyway").click();
      const question=await asked;
      expect(question.type()).toBe("beforeunload");
      await (accept ? question.accept() : question.dismiss());
      await click;
    };
    await answer(false);
    expect(await original(busy)).toBe(true);
    expect(busy.url()).toBe(drive.origin+"/");
    await expect(open(busy,"Tides.epub")).toBeVisible();
    await Promise.all([busy.waitForEvent("load"),answer(true)]);
    await reopened(busy);
  } finally {
    await visitor.close();
    await busy.close();
  }
});
