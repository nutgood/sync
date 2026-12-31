import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { action, add, button, bytes, choose, dialog, field, heading, newFolder, open, screenshot, sync } from "./actions";
import { expect, finishSetup, inspectWorker, Instance, openAdmin, openSetup, prepareNativeSource, test } from "./fixtures";
import { Provider } from "./oidc-provider";
import { Desktop, readableMac } from "./desktop";

async function host(allowVault = true, storage?:string, operator?:string) {
  const drive = new Instance([], {
    FSYNC_OIDC_REGISTRATION: "open",
    FSYNC_LOCAL_LOGIN: "false",
    FSYNC_PLAINTEXT_LOGIN: "true",
    FSYNC_ALLOW_PLAINTEXT: "true",
    FSYNC_ALLOW_E2EE: String(allowVault),
    FSYNC_HOME_CONFIDENTIALITY: "plaintext",
  });
  if (storage) drive.environment.FSYNC_STORAGE_FILE=storage;
  if (operator) drive.environment.FSYNC_ADMIN_TOKEN_FILE=operator;
  const provider = new Provider();
  const close = async () => { await drive.cleanup(); await provider.close(); };
  try {
    await provider.start();
    provider.configure(drive);
    await drive.start();
    return { drive, provider, close };
  } catch (error) {
    await close();
    throw error;
  }
}

async function readable(page: Page, origin: string) {
  await openSetup(page, origin);
  await button(page, "Continue with Northwind").click();
  await button(page, "Open server-readable drive").click();
  await expect(heading(page, "My drive")).toBeVisible();
  await expect(button(page, "Upload")).toBeEnabled();
  await expect(page.locator(".privacy.readable").first()).toBeVisible();
  await expect(page.locator(".key-grid, .pair-values")).toHaveCount(0);
}

async function create(page: Page, name: string, encrypted: boolean) {
  await button(page, "New space").click();
  await field(page, "Space name").fill(name);
  await dialog(page).locator("input[value=" + (encrypted ? "e2ee" : "plaintext") + "]").check();
  await button(page, encrypted ? "Create encrypted space" : "Create server-readable space").click();
  await expect(heading(page, name)).toBeVisible();
  await expect(page.locator(".privacy").first()).toHaveText(encrypted ? "End-to-end encrypted" : "Server-readable");
}

test("OIDC readable home and a second space work on a fresh browser without vault enrollment", async ({page, browser}) => {
  const { drive, close } = await host(false);
  const other = await browser.newContext();
  try {
    await readable(page, drive.origin);
    await expect(button(page, "Unlock encrypted spaces")).toHaveCount(0);
    await add(page, "Welcome.txt", "From the readable home");
    await sync(page);
    await page.reload();
    await expect(open(page, "Welcome.txt")).toBeVisible();
    await create(page, "Family library", false);
    await expect(open(page, "Welcome.txt")).toHaveCount(0);
    await add(page, "Archive.txt", "Across devices");
    await sync(page);
    await drive.stop();
    await drive.start(false);
    const fresh = await other.newPage();
    await readable(fresh, drive.origin);
    await expect(open(fresh, "Welcome.txt")).toBeVisible();
    await button(fresh, "Family library").click();
    await expect(open(fresh, "Archive.txt")).toBeVisible();
    const downloaded = await bytes(fresh, () => action(fresh, "Archive.txt", "Download"));
    expect(downloaded.data.toString()).toBe("Across devices");
    await expect(button(fresh, "Unlock encrypted spaces")).toHaveCount(0);
    await button(page, "Devices").click();
    await expect(dialog(page)).toContainText("without pairing");
    await expect(dialog(page)).toContainText("Server enrollment");
    await expect(dialog(page).locator(".activity-row")).toHaveCount(2);
    await expect(button(page, "Remove")).toBeVisible();
    await button(page, "Close").click();
    await button(fresh, "Devices").click();
    await expect(dialog(fresh)).toContainText("primary account key");
    await expect(button(fresh, "Remove")).toHaveCount(0);
  } finally { await other.close(); await close(); }
});

test("a readable OIDC session stays separate from an encrypted vault until explicit approval", async ({ page, browser }) => {
  const { drive, close } = await host();
  const other = await browser.newContext();
  try {
    await readable(page, drive.origin);
    await add(page, "Shared.txt", "Server-readable");
    await sync(page);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await create(page, "Confidential", true);
    await add(page, "Private.txt", "Private vault body");
    await sync(page);
    await page.reload();
    await button(page, "Confidential").click();
    await expect(open(page, "Private.txt")).toBeVisible();
    const fresh = await other.newPage();
    await readable(fresh, drive.origin);
    await expect(open(fresh, "Shared.txt")).toBeVisible();
    await expect(button(fresh, "Confidential")).toHaveCount(0);
    await expect(open(fresh, "Private.txt")).toHaveCount(0);
    await button(fresh, "Devices").click();
    await expect(dialog(fresh)).toContainText("primary account key");
    await expect(button(fresh, "Remove")).toHaveCount(0);
    await button(fresh, "Close").click();
    await button(fresh, "Unlock encrypted spaces").click();
    await button(fresh, "Cancel request").click();
    await expect(open(fresh, "Shared.txt")).toBeVisible();
    await expect(button(fresh, "Confidential")).toHaveCount(0);
    await button(fresh, "Unlock encrypted spaces").click();
    const displayed = fresh.locator(".pair-values strong");
    await expect(displayed).toHaveCount(2);
    await button(page, "Devices").click();
    const requested = dialog(page).locator(".pair-values strong");
    await expect(requested).toHaveCount(2);
    for (const n of [0,1]) {
      expect(await displayed.nth(n).innerText() === await requested.nth(n).innerText()).toBe(true);
    }
    await field(page, "Both values match my other device").check();
    await button(page, "Approve device").click();
    await button(page, "Close").click();
    await button(fresh, "Confidential").click();
    await expect(open(fresh, "Private.txt")).toBeVisible();
    await button(fresh, "Devices").click();
    await expect(button(fresh, "Remove")).toBeVisible();
    await button(fresh, "Close").click();
    const downloaded = await bytes(fresh, () => action(fresh, "Private.txt", "Download"));
    expect(downloaded.data.toString()).toBe("Private vault body");
    await fresh.reload();
    await expect(button(fresh, "Confidential")).toBeVisible();
    await button(fresh, "My drive").first().click();
    await expect(open(fresh, "Shared.txt")).toBeVisible();
  } finally { await other.close(); await close(); }
});

test("an accepted encrypted folder appears after its reader finishes recovery setup", async ({page, browser}) => {
  const {drive, provider, close} = await host();
  const other = await browser.newContext();
  try {
    await readable(page, drive.origin);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await create(page, "Vault", true);
    await newFolder(page, "Plans");
    await open(page, "Plans").click();
    await add(page, "trip.txt", "Train at nine");
    await sync(page);
    await page.getByRole("navigation").getByRole("button", {name: "Vault", exact: true}).click();

    provider.subject = "reader";
    provider.email = "reader@example.org";
    const guest = await other.newPage();
    await readable(guest, drive.origin);
    await action(page, "Plans", "Share");
    await field(page, "Username or email").fill(provider.email);
    await button(page, "Create invitation").click();
    const url = await field(page, "Private invitation").inputValue();
    await button(page, "Manage access").click();
    await button(guest, "Shared").click();
    await button(guest, "Open invitation").click();
    await field(guest, "Invitation link").fill(url);
    await button(guest, "Check invitation").click();
    await button(guest, "Accept invitation").click();
    const id = await dialog(guest).locator("code").innerText();
    await button(guest, "Done").click();
    await button(page, "Refresh access").click();
    await button(page, "Review request").click();
    await expect(dialog(page).locator("code").first()).toHaveText(id);
    await button(page, "Grant access").click();
    await expect(field(page, "Member permission")).toBeVisible();
    await button(page, "Close").click();

    // Receive the invitation while the reader is still locked. No later
    // edits, manual sync or page reload should be needed to see the file.
    await sync(guest);
    await expect(open(guest, "Plans")).toHaveCount(0);
    await button(guest, "Unlock encrypted spaces").click();
    await finishSetup(guest, true);
    await open(guest, "Plans").click();
    const file = await bytes(guest, () => action(guest, "trip.txt", "Download"));
    expect(file.data.toString()).toBe("Train at nine");
  } finally {
    await other.close();
    await close();
  }
});

test("a late approval can unlock encrypted spaces after the browser cancelled", async ({page, browser}) => {
  const { drive, close } = await host();
  const other = await browser.newContext();
  let release!: () => void;
  const gate = new Promise<void>(done => release = done);
  try {
    await inspectWorker(page);
    await readable(page, drive.origin);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await create(page, "Confidential", true);
    await add(page, "Private.txt", "Private vault body");
    await sync(page);

    const fresh = await other.newPage();
    await readable(fresh, drive.origin);
    await button(fresh, "Unlock encrypted spaces").click();
    const displayed = fresh.locator(".pair-values strong");
    await expect(displayed).toHaveCount(2);
    await button(page, "Devices").click();
    const requested = dialog(page).locator(".pair-values strong");
    await expect(requested).toHaveCount(2);
    for (const n of [0, 1]) {
      expect(await displayed.nth(n).innerText() === await requested.nth(n).innerText()).toBe(true);
    }
    // Delay only the grant already on its way to the server. The browser
    // withdraws its request before that grant lands on the account chain.
    let inFlight = false;
    await page.context().route("**/v1/accounts/*/chain**", async route => {
      if (route.request().method() === "POST") {
        inFlight = true;
        await gate;
      }
      await route.continue();
    });
    await field(page, "Both values match my other device").check();
    await button(page, "Approve device").click();
    await expect.poll(() => inFlight).toBe(true);
    await button(fresh, "Cancel request").click();
    await expect(dialog(fresh)).toHaveCount(0);
    release();
    await expect(requested).toHaveCount(0);
    await expect(dialog(page).getByRole("alert")).toHaveCount(0);
    await button(page, "Close").click();
    await sync(fresh);
    await expect(button(fresh, "Confidential")).toHaveCount(0);
    await button(fresh, "Unlock encrypted spaces").click();
    await expect(dialog(fresh)).toHaveCount(0);
    await button(fresh, "Confidential").click();
    await expect(open(fresh, "Private.txt")).toBeVisible();
    await fresh.reload();
    await expect(button(fresh, "Confidential")).toBeVisible();
    await expect(button(fresh, "Unlock encrypted spaces")).toHaveCount(0);
  } finally { release(); await other.close(); await close(); }
});

test("a failed cancellation leaves the approval request working",async ({page,browser}) => {
  const { drive, close } = await host();
  const other = await browser.newContext();
  try {
    await readable(page, drive.origin);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await sync(page);
    const fresh = await other.newPage();
    await inspectWorker(fresh);
    await readable(fresh, drive.origin);
    await button(fresh, "Unlock encrypted spaces").click();
    await expect(fresh.locator(".pair-values strong")).toHaveCount(2);
    await other.route("**/v1/enrollments/*", route =>
      route.request().method() === "DELETE" ? route.abort() : route.continue());
    await button(fresh, "Cancel request").click();
    await expect(dialog(fresh).getByRole("alert")).toBeVisible({timeout:60_000});
    await expect(fresh.getByText("Waiting for approval…")).toBeVisible();
    await button(page, "Devices").click();
    await field(page, "Both values match my other device").check();
    await button(page, "Approve device").click();
    await expect(dialog(fresh)).toHaveCount(0);
    await expect(button(fresh, "Unlock encrypted spaces")).toHaveCount(0);
  } finally { await other.close(); await close(); }
});

test("copying across spaces requires an explicit destination and keeps independent files and documents", async ({page}) => {
  const { drive, close } = await host();
  try {
    await readable(page, drive.origin);
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await create(page, "Vault", true);
    const original = "Trail map and meeting point";
    await add(page, "Itinerary.txt", original);
    await sync(page);
    await screenshot(page, "mixed-vault");
    const copyOutside = async () => {
      await action(page, "Itinerary.txt", "Make a copy");
      await expect(button(page, "Copy here")).toBeEnabled();
      await dialog(page).locator("select").selectOption({label:"My drive · Server-readable"});
      await expect(dialog(page)).toContainText("host can read this copy");
      await field(page, "Copy name").fill("Trip plan.txt");
      await expect(button(page, "Create server-readable copy")).toBeEnabled();
    };
    await copyOutside();
    await button(page, "Cancel").click();
    await button(page, "My drive").first().click();
    await expect(open(page, "Trip plan.txt")).toHaveCount(0);
    await button(page, "Vault").click();
    await copyOutside();
    await screenshot(page, "mixed-copy");
    await button(page, "Create server-readable copy").click();
    await expect(dialog(page)).toHaveCount(0);
    await sync(page);
    await expect(open(page, "Itinerary.txt")).toBeVisible();
    await button(page, "My drive").first().click();
    await expect(open(page, "Trip plan.txt")).toBeVisible();
    const download = await bytes(page, () => action(page, "Trip plan.txt", "Download"));
    expect(download.data.toString()).toBe(original);

    const editor = page.getByRole("textbox", {name:"Document text"});
    await button(page, "More upload options").click();
    await choose(page, "Collaborative document");
    await field(page, "Document name").fill("Journal");
    await button(page, "Create document").click();
    await editor.fill("First day");
    await button(page, "Done").click();
    await sync(page);
    await action(page, "Journal", "Make a copy");
    await dialog(page).locator("select").selectOption({label:"Vault · End-to-end encrypted"});
    await expect(dialog(page)).not.toContainText("host can read this copy");
    await button(page, "Copy here").click();
    await expect(dialog(page)).toHaveCount(0);
    await sync(page);
    await button(page, "Vault").click();
    await open(page, "Copy of Journal").click();
    await expect(editor).toHaveText("First day");
    await editor.fill("Private entry");
    await button(page, "Done").click();
    await sync(page);
    await page.reload();
    await button(page, "My drive").first().click();
    await open(page, "Journal").click();
    await expect(editor).toHaveText("First day");
    await button(page, "Done").click();
    await button(page, "Vault").click();
    await open(page, "Copy of Journal").click();
    await expect(editor).toHaveText("Private entry");
  } finally { await close(); }
});

test("native files require owner approval and publish protected vault files separately", async ({page}) => {
  test.skip(process.platform!=="linux","Native filesystem tests require Linux");
  test.setTimeout(150_000);
  const temp=mkdtempSync(join(tmpdir(),"drive-publication-"));
  const pool=join(temp,"studio");
  const roots=join(pool,"spaces");
  const config=join(temp,"storage.toml");
  mkdirSync(pool);
  writeFileSync(config,'[defaults]\nplaintext = {pool="studio", layout="native"}\n'+
    'e2ee = {pool="studio", layout="native"}\n[pools.studio]\ndriver="filesystem"\n'+
    'mount="local"\nroot='+JSON.stringify(pool)+'\n');
  const files=()=>existsSync(roots) ? readdirSync(roots).map(id=>join(roots,id,"files")).filter(p=>existsSync(p)) : [];
  try {
    const {drive,close}=await host(true,config);
    try {
      await readable(page,drive.origin);
      const publication=page.locator(".publication button");
      await expect(publication).toContainText("Review access");
      await add(page,"Spring release.txt","Shared with the studio");
      await sync(page);
      await publication.click();
      await expect(dialog(page)).toContainText("write access");
      await screenshot(page,"native-permission");
      await button(page,"Cancel").click();
      expect(files()).toEqual([]);
      await publication.click();
      await button(page,"Allow external access").click();
      await expect(dialog(page)).toHaveCount(0);
      const plain=()=>files().find(path=>existsSync(join(path,"Spring release.txt")));
      await expect.poll(plain,{timeout:30_000}).toBeTruthy();
      expect(readFileSync(join(plain()!,"Spring release.txt"),"utf8")).toBe("Shared with the studio");
      writeFileSync(join(plain()!,"Schedule.txt"),"Added on disk");
      await expect(open(page,"Schedule.txt")).toBeVisible({timeout:35_000});
      const file=await bytes(page,()=>action(page,"Schedule.txt","Download"));
      expect(file.data.toString()).toBe("Added on disk");
      await expect(publication).toContainText("Published",{timeout:25_000});
      await screenshot(page,"native-published");
      await publication.click();
      await expect(dialog(page)).toContainText("Published externally");
      await button(page,"Close").first().click();
      await button(page,"Unlock encrypted spaces").click();
      await finishSetup(page,true);
      await create(page,"Private archive",true);
      await expect(publication).toContainText("Protected files");
      await add(page,"Personal letter.txt","The vault is private");
      await sync(page);
      const vault=()=>files().find(path=>path!==plain() && readdirSync(path).some(n=>n.endsWith(".fsync")));
      await expect.poll(vault,{timeout:35_000}).toBeTruthy();
      const names=readdirSync(vault()!);
      expect(names).toEqual([expect.stringMatching(/^[a-f0-9]+\.fsync$/)]);
      const sealed=readFileSync(join(vault()!,names[0]));
      expect(sealed.subarray(0,8).toString()).toBe("FSYNCN1\0");
      expect(sealed.includes("Personal letter.txt")).toBe(false);
      expect(sealed.includes("The vault is private")).toBe(false);
      expect(readdirSync(plain()!).sort()).toEqual(["Schedule.txt","Spring release.txt"]);
      await expect(publication).toContainText("Published",{timeout:25_000});
      await publication.click();
      await expect(dialog(page)).toContainText("An authorized client");
      await screenshot(page,"native-protected");
      await drive.stop();
      await drive.start(false);
      await page.reload();
      await expect(open(page,"Schedule.txt")).toBeVisible();
      await expect(publication).toContainText("Published",{timeout:25_000});
      await button(page,"Private archive").click();
      await expect(open(page,"Personal letter.txt")).toBeVisible();
    } finally { await close(); }
  } finally { rmSync(temp,{recursive:true,force:true}); }
});

test("native files import requires a fresh review of the operator-selected source", async ({page,request}) => {
  test.skip(process.platform!=="linux","Native filesystem tests require Linux");
  test.setTimeout(135_000);
  const temp=mkdtempSync(join(tmpdir(),"drive-import-"));
  const pool=join(temp,"private"), source=join(temp,"archive");
  const config=join(temp,"storage.toml"), operator=join(temp,"operator");
  const key=randomBytes(32).toString("hex");
  const original='[defaults]\nplaintext = {pool="studio", layout="native"}\n'+
    '[pools.studio]\ndriver="filesystem"\nmount="local"\nroot='+JSON.stringify(pool)+'\n';
  try {
    mkdirSync(pool);
    mkdirSync(join(source,"Reports"),{recursive:true});
    writeFileSync(join(source,"Reports","May.txt"),"Hello");
    writeFileSync(join(source,"Budget.csv"),"Date,Amount\nDecember,1250\n");
    writeFileSync(config,original);
    writeFileSync(operator,key+"\n",{mode:0o600});
    const {drive,close}=await host(true,config,operator);
    try {
      await readable(page,drive.origin);
      await expect(page.locator(".publication button")).toContainText("Review access");
      const api=drive.origin+"/admin/api";
      const session=await request.post(api+"/login",{headers:{Authorization:"Bearer "+key}});
      expect(session.status()).toBe(200);
      const headers={Authorization:"Bearer "+(await session.json()).session};
      const people=await (await request.get(api+"/users?kind=person",{headers})).json();
      const owner=people.users[0].id;
      const detail=await (await request.get(api+"/users/"+owner+"/storage",{headers})).json();
      const id=detail.spaces[0].id;
      await drive.stop();
      writeFileSync(config,original+'[imports.'+id+']\nowner="'+owner+'"\npool="studio"\nname="Studio archive"\nroot='+JSON.stringify(source)+'\n');
      await drive.start(false);
      await page.reload();
      const publication=page.locator(".publication button");
      await expect(publication).toContainText("Review import");
      await publication.click();
      const modal=dialog(page);
      await expect(modal).toContainText("Studio archive");
      await expect(modal).not.toContainText(temp);
      await expect(modal.locator("dd")).toHaveText(["2","1","31 B"]);
      await screenshot(page,"native-import");
      // Approval from a stale dialog must not adopt the new contents.
      writeFileSync(join(source,"Reports","May.txt"),"Changed");
      await button(page,"Import and allow access").click();
      await expect(modal.getByRole("alert")).toBeVisible();
      await expect(button(page,"Import and allow access")).toHaveCount(0);
      await expect(open(page,"Budget.csv")).toHaveCount(0);
      await button(page,"Check again").click();
      await expect(modal.locator("dd")).toHaveText(["2","1","33 B"]);
      await button(page,"Import and allow access").click();
      await expect(modal).toHaveCount(0);
      await expect(publication).toContainText("Published",{timeout:30_000});
      await expect(open(page,"Budget.csv")).toBeVisible({timeout:25_000});
      await expect(open(page,"Reports")).toBeVisible();
      await screenshot(page,"native-imported");
      await open(page,"Reports").click();
      await expect(open(page,"May.txt")).toBeVisible();
      await add(page,"June.txt","From the browser");
      await sync(page);
      await expect.poll(()=>existsSync(join(source,"Reports","June.txt")),{timeout:25_000}).toBe(true);
      expect(readFileSync(join(source,"Reports","June.txt"),"utf8")).toBe("From the browser");
      expect(readFileSync(join(source,"Reports","May.txt"),"utf8")).toBe("Changed");
      expect(existsSync(join(pool,"spaces",id,"files"))).toBe(false);
    } finally { await close(); }
  } finally { rmSync(temp,{recursive:true,force:true}); }
});

async function submitOnPhone(page:Page, label:string, screenshotName:string) {
  const desktop=page.viewportSize()!;
  await page.setViewportSize({width:360,height:780});
  const submit=button(page,label);
  await submit.scrollIntoViewIfNeeded();
  await expect.poll(()=>dialog(page).evaluate(d=>d.scrollWidth-d.clientWidth)).toBe(0);
  await screenshot(page,screenshotName);
  await submit.click();
  await page.setViewportSize(desktop);
}

test("an admin offers a mount and the owner shares it with current and future users", async ({page,browser}) => {
  test.skip(process.platform!=="linux","Native filesystem tests require Linux");
  test.setTimeout(165_000);
  const temp=mkdtempSync(join(tmpdir(),"drive-mount-"));
  const pool=join(temp,"private"), source=join(temp,"media");
  const config=join(temp,"storage.toml"), operator=join(temp,"operator");
  const key=randomBytes(32).toString("hex");
  const admin=await browser.newContext({viewport:{width:1440,height:920}});
  const guest=await browser.newContext({viewport:{width:1440,height:920}});
  const existing=await browser.newContext({viewport:{width:1440,height:920}});
  const mac=process.env.DRIVE_DESKTOP_BIN ? new Desktop(temp) : undefined;
  const finder=async(query:Record<string,unknown>,file?:string)=>{
    const response=await mac!.send("finder",{ticket:randomBytes(16).toString("hex"),query,file});
    return response.finder!;
  };
  const finderFile=async()=>{
    const team=(await finder({op:"page",parent:"0".repeat(32)})).items!.find(i=>i.name==="Team files")!;
    expect(team).toMatchObject({folder:true,shareRoot:true});
    const reports=(await finder({op:"page",parent:team.id})).items!.find(i=>i.name==="Reports")!;
    return (await finder({op:"page",parent:reports.id})).items!.find(i=>i.name==="May.txt")!;
  };
  const fetchTo=join(temp,"fetched.txt");
  try {
    mkdirSync(pool);
    mkdirSync(join(source,"Reports"),{recursive:true});
    writeFileSync(join(source,"Reports","May.txt"),"From the NAS");
    prepareNativeSource(source);
    writeFileSync(config,'[defaults]\nplaintext = {pool="studio", layout="native"}\n'+
      '[pools.studio]\ndriver="filesystem"\nmount="local"\nroot='+JSON.stringify(pool)+
      '\n[sources.media]\nname="Studio archive"\npool="studio"\nmount="local"\nroot='+JSON.stringify(source)+'\n');
    writeFileSync(operator,key+"\n",{mode:0o600});
    const {drive,provider,close}=await host(true,config,operator);
    try {
      await readable(page,drive.origin);
      await create(page,"Team files",false);
      const publication=page.locator(".publication button");
      await expect(publication).toContainText("Review access");
      await publication.click();
      await dialog(page).getByText("Import an existing folder instead").click();
      const id=await dialog(page).locator("code").innerText();
      expect(id).toMatch(/^[a-f0-9]{32}$/);
      await expect(button(page,"Copy space ID")).toBeVisible();
      await button(page,"Cancel").click();
      const op=await admin.newPage();
      await openAdmin(op, drive.origin);
      await field(op,"Administrator key").fill(key);
      await button(op,"Sign in to admin").click();
      await expect(heading(op,"Overview")).toBeVisible();
      await op.getByRole("navigation",{name:"Administration"}).getByRole("link",{name:"Users"}).click();
      await op.getByRole("link",{name:/Details for/}).click();
      await op.getByRole("button",{name:/Manage storage for .* Space /}).click();
      await expect(dialog(op).locator("code")).toHaveText(id);
      await op.getByRole("combobox",{name:"Folder or bucket"}).selectOption("media");
      await op.getByRole("combobox",{name:"Server sharing limit"}).selectOption("writer");
      await expect(dialog(op)).not.toContainText(temp);
      await screenshot(op,"mount-admin");
      await submitOnPhone(op,"Offer import to owner","mount-admin-phone");
      await expect(button(op,"Withdraw offer")).toBeVisible();

      await expect(publication).toContainText("Review import",{timeout:20_000});
      await publication.click();
      await expect(dialog(page)).toContainText("Studio archive");
      await expect(dialog(page).locator("dd")).toHaveText(["1","1","12 B"]);
      await button(page,"Import and allow access").click();
      await expect(dialog(page)).toHaveCount(0);
      await expect(publication).toContainText("Published",{timeout:30_000});
      await expect(open(page,"Reports")).toBeVisible();
      await action(page,"Reports","Share");
      await expect(dialog(page)).toContainText("Share the whole space");
      await expect(dialog(page)).not.toContainText("Share by link");
      await button(page,"Done").click();
      expect(readFileSync(join(source,"Reports","May.txt"),"utf8")).toBe("From the NAS");
      provider.subject="existing";
      provider.email="existing@example.org";
      const waiting=await existing.newPage();
      await readable(waiting,drive.origin);
      await button(waiting,"Shared").click();
      await expect(open(waiting,"Team files")).toHaveCount(0);
      await publication.click();
      const access=field(page,"Everyone on this server");
      await expect(access).toHaveValue("off");
      await access.selectOption("reader");
      await expect(button(page,"Share with everyone")).toBeDisabled();
      await dialog(page).getByRole("checkbox").check();
      await screenshot(page,"mount-owner");
      await submitOnPhone(page,"Share with everyone","mount-owner-phone");
      await expect(publication).toContainText("Everyone · Can view");
      await expect(open(waiting,"Team files")).toBeVisible({timeout:20_000});

      // A different OIDC user joins after approval. No invitation or link.
      provider.email="sam@example.org";
      provider.subject="sam";
      const other=await guest.newPage();
      await readable(other,drive.origin);
      await button(other,"Team files").click();
      await expect(heading(other,"Team files")).toBeVisible();
      await open(other,"Reports").click();
      await expect(open(other,"May.txt")).toBeVisible();
      await expect(button(other,"Upload")).toHaveCount(0);
      const downloaded=await bytes(other,()=> action(other,"May.txt","Download"));
      expect(downloaded.data.toString()).toBe("From the NAS");
      await screenshot(other,"mount-reader");

      let serverRootId="";
      if (mac) {
        // The same user signs in independently through the native worker.
        // A server share stays outside the owned roots and the home mirror.
        await readableMac(mac,randomBytes(32).toString("hex"),drive,await guest.newPage());
        await expect.poll(()=>mac.items.find(i=>i.path==="Team files/Reports/May.txt")?.readOnly).toBe(true);
        const root=mac.items.find(i=>i.path==="Team files")!;
        serverRootId=root.id;
        expect(root).toMatchObject({share:root.id,spaceRoot:false,readOnly:true});
        expect(existsSync(join(drive.data,"Drive","Team files"))).toBe(false);
        const file=await finderFile();
        expect(file.readOnly).toBe(true);
        expect((await finder({op:"fetch",node:file.id,version:file.version},fetchTo)).fault).toBeUndefined();
        expect(readFileSync(fetchTo,"utf8")).toBe("From the NAS");
        writeFileSync(fetchTo,"From Finder");
        expect((await finder({op:"write",node:file.id,version:file.version,metadata:file.metadata},fetchTo)).fault).toBe("readonly");
      }
      await access.selectOption("writer");
      await dialog(page).getByRole("checkbox").check();
      await expect(dialog(page)).toContainText("deletions");
      await button(page,"Share with everyone").click();
      await expect(publication).toContainText("Everyone · Can edit");
      await expect(button(other,"Upload")).toBeEnabled({timeout:25_000});
      await add(other,"June.txt","From the team");
      await sync(other);
      const june=join(source,"Reports","June.txt");
      await expect.poll(()=>existsSync(june),{timeout:25_000}).toBe(true);
      expect(readFileSync(june,"utf8")).toBe("From the team");
      if (mac) {
        await expect.poll(()=>mac.items.find(i=>i.path==="Team files/Reports/June.txt")?.readOnly,{timeout:25_000}).toBe(false);
        const file=await finderFile();
        expect(file.readOnly).toBe(false);
        expect((await finder({op:"write",node:file.id,version:file.version,metadata:file.metadata},fetchTo)).fault).toBeUndefined();
        // A native replacement parks the original before installing the new file.
        // A direct read of the mount can land between those two renames.
        await expect.poll(()=>{
          try { return readFileSync(join(source,"Reports","May.txt"),"utf8"); }
          catch (error) {
            if ((error as NodeJS.ErrnoException).code==="ENOENT") return undefined;
            throw error;
          }
        },{timeout:25_000}).toBe("From Finder");
      }

      // A share must not reserve a name in another user's library.
      await create(other,"Team files",false);
      const personal=other.getByTitle("Team files · Server-readable",{exact:true});
      const shared=other.getByTitle("Team files · Everyone on this server",{exact:true});
      await expect(personal).toBeVisible();
      await expect(shared).toBeVisible();
      await button(other,"Shared").click();
      await expect(open(other,"Team files")).toHaveCount(1);
      await expect(open(other,"Reports")).toHaveCount(0);
      if (mac) {
        await expect.poll(()=>mac.items.find(i=>i.id===serverRootId)?.path,{timeout:25_000}).toBe("Team files (space)");
        expect(mac.items.find(i=>i.path==="Team files")?.spaceRoot).toBe(true);
        const names=(await finder({op:"page",parent:"0".repeat(32)})).items!.map(i=>i.name);
        expect(names).toContain("Team files");
        expect(names).toContain("Team files (space)");
      }
      await shared.click();
      await open(other,"Reports").click();
      await expect(open(other,"June.txt")).toBeVisible();
      await button(op,"Refresh status").click();
      await expect(dialog(op)).toContainText("Can edit");
      await op.getByRole("combobox",{name:"Server sharing limit"}).selectOption("reader");
      await button(op,"Save sharing limit").click();
      await expect(dialog(op)).toContainText("Paused");
      await expect(publication).toContainText("Everyone · Paused");
      await expect(open(waiting,"Team files")).toHaveCount(0);
      await expect(open(other,"June.txt")).toHaveCount(0);
      await expect(shared).toHaveCount(0);
      await expect(personal).toBeVisible();
      if (mac) {
        await expect.poll(()=>mac.items.some(i=>i.id===serverRootId),{timeout:25_000}).toBe(false);
        const names=(await finder({op:"page",parent:"0".repeat(32)})).items!.map(i=>i.name);
        expect(names).not.toContain("Team files (space)");
        expect(names).toContain("Team files");
      }
      await op.getByRole("combobox",{name:"Server sharing limit"}).selectOption("writer");
      await expect(button(op,"Save sharing limit")).toBeDisabled();
      await dialog(op).getByRole("checkbox").check();
      await button(op,"Save sharing limit").click();
      await expect(publication).toContainText("Everyone · Can edit");
      await expect(open(waiting,"Team files")).toBeVisible();
      if(mac) await expect.poll(()=>mac.items.some(i=>i.id===serverRootId),{timeout:25_000}).toBe(true);
      await access.selectOption("off");
      await button(page,"Stop sharing with everyone").click();
      await expect(dialog(page)).toContainText("Server sharing is off.");
      await expect(open(waiting,"Team files")).toHaveCount(0);
      await other.reload();
      await button(other,"Shared").click();
      // The old share and the viewer's own private space have the same name.
      // Wait for the final list instead of matching the loading spinner.
      await expect(heading(other,"Nothing shared yet")).toBeVisible();
      await expect(open(other,"Team files")).toHaveCount(0);
      await expect(shared).toHaveCount(0);
      await expect(personal).toBeVisible();
      expect(readFileSync(june,"utf8")).toBe("From the team");
      if(mac) await expect.poll(()=>mac.items.some(i=>i.id===serverRootId),{timeout:25_000}).toBe(false);
    } finally { await close(); }
  } finally {
    await mac?.stop();
    await guest.close();
    await existing.close();
    await admin.close();
    rmSync(temp,{recursive:true,force:true});
  }
});

test("small screens identify the open space and label mixed search results individually", async ({browser}) => {
  const {drive, close} = await host();
  const page = await browser.newPage({hasTouch:true});
  try {
    await readable(page, drive.origin);
    await newFolder(page, "Receipts for 2026");
    await add(page, "Receipt.txt", "For the team");
    await button(page, "Unlock encrypted spaces").click();
    await finishSetup(page, true);
    await create(page, "Private records", true);
    await newFolder(page, "Receipts for 2026");
    await add(page, "Receipt.txt", "For me");
    const privacy = page.locator(".privacy");
    await page.setViewportSize({width:320, height:780});
    await expect(privacy).toBeVisible();
    await expect(privacy).toHaveText("End-to-end encrypted");
    await button(page, "Open navigation").click();
    await expect(page.locator(".sidebar .privacy")).toBeVisible();
    await expect(page.locator(".heading .privacy")).toBeHidden();
    await button(page, "My drive").click();
    await expect(open(page, "Receipt.txt")).toBeVisible();
    await expect(privacy).toBeVisible();
    await expect(privacy).toHaveText("Server-readable");
    const search = page.getByRole("searchbox");
    await search.fill("Receipt");
    await expect(open(page, "Receipt.txt")).toHaveCount(2);
    await expect(open(page, "Receipts for 2026")).toHaveCount(2);
    await expect(page.locator(".heading .privacy")).toHaveCount(0);
    for (const layout of ["Grid view", "List view"]) {
      await button(page, layout).tap();
      for (const label of ["End-to-end encrypted", "Server-readable"]) {
        for (const name of ["Receipts for 2026", "Receipt.txt"]) {
          const match = open(page,name).filter({hasText:label});
          await expect(match).toHaveAccessibleDescription(label);
          const badge = match.locator(".privacy");
          await expect(badge).toBeVisible();
          expect(await match.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
          expect(await badge.evaluate(el => {
            const entry = el.closest(".entry")!;
            const card = entry.getBoundingClientRect();
            const box = el.getBoundingClientRect();
            const menu = entry.querySelector(".kebab")!.getBoundingClientRect();
            return el.scrollWidth <= el.clientWidth &&
              box.left >= card.left && box.right <= card.right && box.top >= card.top && box.bottom <= card.bottom &&
              (box.right <= menu.left || box.top >= menu.bottom || box.bottom <= menu.top);
          })).toBe(true);
        }
      }
      expect(await page.locator(".scroller").evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    }
    await open(page, "Receipt.txt").filter({hasText:"End-to-end encrypted"}).click({button:"right"});
    await choose(page, "Details");
    await expect(dialog(page).locator(".privacy")).toHaveText("End-to-end encrypted");
    await button(page, "Close").click();
    await search.clear();
    await expect(privacy).toHaveText("Server-readable");
    await page.setViewportSize({width:1200, height:780});
    await expect(page.locator(".sidebar .privacy")).toBeVisible();
    await expect(privacy).toHaveText("Server-readable");
    await page.setViewportSize({width:320, height:780});
    await search.fill("Receipt");
    await button(page, "Grid view").tap();
    const folder = page.locator(".entry.folder").filter({hasText:"End-to-end encrypted"});
    await folder.getByRole("checkbox").tap();
    await expect(folder.getByRole("checkbox")).toBeChecked();
    await button(page, "Clear selection").tap();
    await folder.getByRole("button", {name:"More actions for Receipts for 2026"}).tap();
    await choose(page, "Details");
    await expect(dialog(page).locator(".privacy")).toHaveText("End-to-end encrypted");
    await button(page, "Close").tap();
    await folder.getByRole("button", {name:"Open Receipts for 2026"}).tap();
    await expect(heading(page, "Receipts for 2026")).toBeVisible();
    await expect(page.locator(".heading .privacy")).toHaveText("End-to-end encrypted");
  } finally { await page.close(); await close(); }
});
