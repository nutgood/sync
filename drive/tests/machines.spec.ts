import { diagnose, expect, register, test } from "./fixtures";
import { action, add, button, bytes, choose, dialog, field, newFolder, open, screenshot } from "./actions";
import type { Page } from "@playwright/test";

async function folder(page: Page, setup: string) {
  diagnose(page);
  await register(page, setup);
  await add(page,"Personal.txt","not shared");
  await newFolder(page,"Field notes");
  await open(page,"Field notes").click();
  await add(page,"Packing list.txt","Jacket");
  await add(page,"Itinerary.txt","Oslo");
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  await action(page,"Field notes","Service access");
  await expect(field(page,"Service name")).toHaveValue("Folder inventory");
}

async function accounts(page: Page) {
  await page.getByRole("button",{name:/Account menu for/}).click();
  await choose(page,"Service accounts");
}

test("a service can inspect only its delegated folder, sign and save an attributed report", async ({drive,page}) => {
  await folder(page,drive.setup);
  await page.getByRole("combobox",{name:"Access"}).selectOption("writer");
  await page.getByRole("combobox",{name:"Writer limit"}).selectOption({label:"1 MB"});
  await field(page,"Allow this service to sign checkpoints").check();
  await screenshot(page,"service-grant");
  await button(page,"Grant access").click();
  await button(page,"Inspect folder").click();
  await expect(dialog(page)).toContainText("1 MB limit");
  const result = dialog(page).locator(".inventory");
  await expect(result).toContainText("2 items in this folder");
  await expect(result).toContainText("Packing list.txt");
  await expect(result).toContainText("Itinerary.txt");
  await expect(result).not.toContainText("Personal.txt");
  await button(page,"Save report").click();
  const saved = result.locator(".done");
  await expect(saved).toHaveText("Saved Folder inventory.txt");
  const name = (await saved.innerText()).replace(/^Saved /,"");
  await button(page,"Sign checkpoint").click();
  await expect(dialog(page)).toContainText("Signed checkpoint at revision");
  await screenshot(page,"service-inventory");
  await button(page,"Done").click();
  await open(page,"Field notes").click();
  await action(page,name,"Version history");
  await expect(dialog(page)).toContainText("Service · Folder inventory");
  await button(page,"Close").click();
  const report = await bytes(page,() => action(page,name,"Download"));
  expect(report.data.toString()).toContain("Service account");
  expect(report.data.toString()).toContain('"Packing list.txt"');
  expect(report.data.toString()).not.toContain("Personal.txt");

  await accounts(page);
  await expect(dialog(page)).toContainText("Running here");
  await button(page,"Revoke account").click();
  await button(page,"Revoke everywhere").click();
  await expect(dialog(page)).toContainText("No registered services");
  await button(page,"Close").click();
  await action(page,name,"Version history");
  await expect(dialog(page)).toContainText("Service · Folder inventory");
  await button(page,"Close").click();
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  await action(page,"Field notes","Service access");
  await expect(button(page,"Grant access")).toBeVisible();
});

test("a read-only service cannot write and the owner can remove only its grant", async ({drive,page}) => {
  await folder(page,drive.setup);
  await field(page,"Service name").fill("Travel assistant");
  await expect(page.getByRole("combobox",{name:"Access"})).toHaveValue("reader");
  await page.getByRole("combobox",{name:"Expires in"}).selectOption({label:"15 minutes"});
  await button(page,"Grant access").click();
  await button(page,"Inspect folder").click();
  await expect(dialog(page)).toContainText("2 items in this folder");
  await expect(button(page,"Save report")).toHaveCount(0);
  await expect(button(page,"Sign checkpoint")).toHaveCount(0);
  await page.setViewportSize({width:390,height:844});
  await screenshot(page,"service-reader");
  await button(page,"Remove access").click();
  await button(page,"Confirm removal").click();
  await expect(button(page,"Grant access")).toBeVisible();
  await button(page,"Cancel").click();
  await page.setViewportSize({width:1440,height:920});
  await accounts(page);
  await expect(dialog(page)).toContainText("Travel assistant");
  await expect(dialog(page)).not.toContainText("Running here");
});
