import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { credentials, diagnose, expect, register, test } from "./fixtures";
import { add, button, choose, dialog, field, newFolder, open, screenshot, signOut, sync } from "./actions";

test("a durable native service can only access its approved folders", async ({drive,page}) => {
  test.skip(!process.env.DRIVE_SERVICE_BIN, "requires the fsync-service executable");
  const exe=resolve(process.env.DRIVE_SERVICE_BIN!);
  const tmp = mkdtempSync(join(tmpdir(),"sync-service-"));
  const run = (...args:string[]) => {
    const proc = spawnSync(exe,["--data",join(tmp,"private"),...args],{cwd:tmp, encoding:"utf8",timeout:30000});
    if (proc.error) throw proc.error;
    return proc;
  };
  const client = (...args:string[]) => {
    const proc=run(...args);
    if (proc.status!==0) throw new Error(args[0]+" failed. "+proc.stderr);
    return JSON.parse(proc.stdout);
  };
  const show = async () => {
    await page.getByRole("button",{name:/Account menu for/}).click();
    await choose(page,"Service accounts");
  };
  const pick = async (folder:string) => {
    await button(page,"Add folder").click();
    await dialog(page).getByRole("button",{name:"My drive",exact:true}).click();
    await dialog(page).getByRole("button",{name:folder,exact:true}).click();
    await button(page,"Choose this folder").click();
  };
  try {
    diagnose(page);
    await register(page,drive.setup);
    await add(page,"Private.txt","Only the owner can read this");
    await newFolder(page,"Invoices");
    await newFolder(page,"Reports");
    await open(page,"Invoices").click();
    await add(page,"April.txt","Invoice 040");
    await sync(page);
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await show();
    await button(page,"Connect service").click();
    const owner = await dialog(page).locator("[data-owner]").getAttribute("data-owner");
    expect(owner).toHaveLength(64);
    await screenshot(page,"service-connect");
    const request = client("init","--owner",owner!,"--url",drive.origin,"--name","Invoice exporter");
    const path = join(tmp,"service-request.json");
    const doc = JSON.parse(readFileSync(path,"utf8"));
    expect(Object.keys(doc).sort()).toEqual(["entry","format","namespace","origin"]);
    expect(client("request","--out","again.json").account).toBe(request.account);
    expect(readFileSync(path).equals(readFileSync(join(tmp,"again.json")))).toBe(true);
    expect(run("status").status).not.toBe(0);
    const input = field(page,"Public service request");
    await input.setInputFiles({name:"wrong.json", mimeType:"application/json",
      buffer:Buffer.from(JSON.stringify({...doc,origin:"https://different.invalid"}))});
    await expect(dialog(page).getByRole("alert")).toContainText("different server");
    await input.setInputFiles(path);
    await expect(button(page,"Approve service")).toBeDisabled();
    await expect(dialog(page).locator(".fingerprint")).toHaveText(request.account.match(/.{1,8}/g).join(" "));
    await field(page,"I verified the account ID on the service host").check();
    await screenshot(page,"service-verify");
    await button(page,"Approve service").click();
    await expect(button(page,"Add folder")).toBeEnabled();
    expect(client("status").spaces).toEqual([]);
    await pick("Invoices");
    await page.getByRole("combobox",{name:"Expires in"}).selectOption({label:"30 days"});
    await button(page,"Grant access").click();
    await expect(button(page,"Remove access")).toBeEnabled();
    const readSpaces=client("status").spaces;
    expect(readSpaces).toHaveLength(1);
    const reader=readSpaces[0].space;
    const invoices = (...args:string[]) => client("--space",reader,...args);
    expect(invoices("list").entries.map((e:{name:string})=>e.name)).toEqual(["April.txt"]);
    invoices("get","/April.txt","April.local");
    expect(readFileSync(join(tmp,"April.local"),"utf8")).toBe("Invoice 040");
    expect(run("--space",reader,"put","April.local","/Another.txt").stderr).toContain("read-only");
    expect(run("--space",reader,"get","/Private.txt","bad").status).not.toBe(0);
    await pick("Reports");
    await page.getByRole("combobox",{name:"Access"}).selectOption("writer");
    await page.getByRole("combobox",{name:"Writer limit"}).selectOption({label:"1 MB"});
    await field(page,"Allow this service to sign checkpoints").check();
    await button(page,"Grant access").click();
    await expect(button(page,"Remove access")).toHaveCount(2);
    await expect(button(page,"Add folder")).toBeEnabled();
    await screenshot(page,"service-details");
    const spaces=client("status").spaces;
    expect(spaces).toHaveLength(2);
    const writer=spaces.find((s:{role:string})=>s.role==="writer");
    expect(writer.limit).toBe(1048576);
    expect(writer.checkpoint).toBe(true);
    const reports=(...args:string[]) => client("--space",writer.space,...args);
    writeFileSync(join(tmp,"report.txt"),"1 invoice processed");
    reports("mkdir","/2026");
    reports("put","report.txt","/2026/summary.txt","--media-type","text/plain");
    expect(run("--space",writer.space,"put","report.txt","/2026/summary.txt").status).not.toBe(0);
    reports("checkpoint");
    writeFileSync(join(tmp,"large.bin"),randomBytes(2*1024*1024));
    expect(run("--space",writer.space,"put","large.bin","/too-large.bin").status).not.toBe(0);
    const pending = client("pending").writes;
    if (pending.length) {
      expect(pending[0].state).toBe("blocked");
      reports("cancel",String(pending[0].intent));
    }
    expect(client("pending").writes).toEqual([]);
    expect(reports("list").entries.every((e:{name:string})=>e.name!=="too-large.bin")).toBe(true);
    await button(page,"Close").click();
    await sync(page);
    await open(page,"Reports").click();
    await open(page,"2026").click();
    await open(page,"summary.txt").click();
    await expect(dialog(page).locator("pre")).toHaveText("1 invoice processed");
    await button(page,"Close").click();
    await signOut(page);
    await credentials(page,"robin",false);
    await show();
    await dialog(page).getByRole("button",{name:/Invoice exporter/}).click();
    await expect(button(page,"Remove access")).toHaveCount(2);
    await page.setViewportSize({width:390,height:844});
    await screenshot(page,"service-mobile");
    expect(await dialog(page).evaluate(el=>el.scrollWidth<=el.clientWidth)).toBe(true);
    await dialog(page).locator(".grant").filter({hasText:"Can view"}).getByRole("button",{name:"Remove access"}).click();
    await button(page,"Confirm removal").click();
    await expect(button(page,"Remove access")).toHaveCount(1);
    expect(run("--space",reader,"get","/April.txt","after-removal").status).not.toBe(0);
    expect(reports("list").entries[0].name).toBe("2026");
    await button(page,"Revoke account").click();
    await button(page,"Revoke everywhere").click();
    await expect(dialog(page)).toContainText("No registered services");
    expect(run("--space",writer.space,"list").status).not.toBe(0);
    expect(run("status").status).not.toBe(0);
  } finally {
    rmSync(tmp,{recursive:true,force:true});
  }
});

test("a Drive rule needs explicit consent and can stop without removing current grants", async ({drive,page}) => {
  test.skip(!process.env.DRIVE_SERVICE_BIN, "requires the fsync-service executable");
  const exe = resolve(process.env.DRIVE_SERVICE_BIN!);
  const tmp = mkdtempSync(join(tmpdir(), "sync-policy-"));
  const client = (...args:string[]) => {
    const res = spawnSync(exe,["--data",join(tmp,"private"),...args],{cwd:tmp,encoding:"utf8",timeout:30000});
    if (res.status!==0) throw new Error(res.stderr);
    return JSON.parse(res.stdout);
  };
  try {
    await register(page,drive.setup);
    await add(page,"Budget.txt","2026");
    await sync(page);
    await page.getByRole("button",{name:/Account menu for/}).click();
    await choose(page,"Service accounts");
    await button(page,"Connect service").click();
    const owner = await dialog(page).locator("[data-owner]").getAttribute("data-owner");
    client("init","--owner",owner!,"--url",drive.origin,"--name","Index builder");
    await field(page,"Public service request").setInputFiles(join(tmp,"service-request.json"));
    await field(page,"I verified the account ID on the service host").check();
    await button(page,"Approve service").click();
    await button(page,"Drive-wide access").click();
    await expect(button(page,"Grant Drive access")).toBeDisabled();
    await field(page,"I want to share all current and future Drive roots").check();
    await screenshot(page,"service-broad");
    await button(page,"Grant Drive access").click();
    await expect(button(page,"Stop rule")).toBeEnabled();
    const spaces = client("status").spaces;
    expect(spaces).toHaveLength(1);
    expect(spaces[0].role).toBe("reader");
    await button(page,"Stop rule").click();
    await button(page,"Stop future grants").click();
    await expect(button(page,"Drive-wide access")).toBeEnabled();
    const entries=client("--space",spaces[0].space,"list").entries;
    expect(entries[0].name).toBe("Budget.txt");
    await button(page,"Remove access").click();
    await button(page,"Confirm removal").click();
    await expect(dialog(page)).toContainText("No folders shared");
    expect(client("status").spaces).toEqual([]);
  } finally { rmSync(tmp,{recursive:true,force:true}); }
});
