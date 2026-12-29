import { csvTable, editSheet, parseSheet } from "../src/csv";
import { expect, register, test } from "./fixtures";
import { action, add, button, bytes, dialog, field, open, screenshot, sync } from "./actions";

test("CSV records keep quoted line breaks and trailing cells within the preview limits",() => {
  expect(csvTable('a,b,\n"c,d","e\nf","""g"""\n')?.rows).toEqual([
    ["a","b",""],["c,d","e\nf",'"g"'],
  ]);
  expect(csvTable("a,\n\nb,")?.rows).toEqual([["a",""],[""],["b",""]]);
  expect(csvTable("a,b\nc,d\n",2,2)?.clipped).toBe(false);
  expect(csvTable("a,b\nc,d\nx,y",2,2)?.clipped).toBe(true);
  expect(csvTable(",".repeat(200_000),2,3)).toEqual({rows:[["","",""]],columns:3,clipped:true});
  expect(csvTable("a, b\tc\nd\te",7,4,"\t")?.rows).toEqual([["a, b","c"],["d","e"]]);
  for (const unsupported of ['', 'a,"oops', 'a,"b"c', 'a,b"c']) expect(csvTable(unsupported)).toBeNull();
  const clipped=parseSheet("a,b,c\n",",",1,2)!;
  expect(()=>editSheet(clipped,{kind:"appendColumn"})).toThrow();
  const ragged=parseSheet('key,data\n"0001"\n',",")!;
  expect(editSheet(ragged,{kind:"cell",column:1,row:1,value:'a"b,c'})).toBe('key,data\n"0001","a""b,c"\n');
  expect(editSheet(parseSheet('header',",")!,{kind:"appendRow"})).toBe('header\n""');
});

test("a CSV stays inert and readable as a table or full text on a phone",async ({drive,page}) => {
  await register(page,drive.setup,"lane");
  const name = "Details.csv";
  const data = 'Place,Time,Notes,Code\n"Lake, east",9,"Stop at ""the docks""\nfor lunch",=1+2\n' +
    "Cabin,10,<strong>Plain</strong>,001\n".repeat(202);
  await add(page,name,data,"text/csv");
  await page.setViewportSize({width:320,height:720});
  await open(page,name).click();
  const table = dialog(page).getByRole("table",{name});
  await expect(table.getByRole("cell",{name:"Lake, east"})).toBeVisible();
  await expect(table.getByRole("cell",{name:'Stop at "the docks" for lunch'})).toBeVisible();
  await expect(table.getByRole("cell",{name:"=1+2"})).toBeVisible();
  await expect(table.locator("strong")).toHaveCount(0);
  await expect(table.getByRole("row")).toHaveCount(200);
  await expect(dialog(page)).toContainText("Partial preview");
  await button(page,"Next rows").click();
  await expect(table.getByRole("row")).toHaveCount(5);
  await field(page,"Filter rows").fill("East");
  await expect(table.getByRole("row")).toHaveCount(2);
  await expect(table.getByRole("cell",{name:"Lake, east"})).toBeVisible();
  expect(await dialog(page).evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  await button(page,"Text").click();
  expect(await dialog(page).locator("pre").textContent()).toBe(data);
  await button(page,"Table").click();
  await expect(table).toBeVisible();
  await button(page,"Close").click();

  const invalid = 'Place,Time\n"unclosed,9';
  await add(page,"Broken.csv",invalid);
  await open(page,"Broken.csv").click();
  await expect(dialog(page).locator("pre")).toHaveText(invalid);
});

for(const delimiter of [",","\t"]){
  const ext=delimiter===","?"csv":"tsv";
  test(ext+" editing preserves untouched bytes, sheet structure and source values",async({drive,page})=>{
    await register(page,drive.setup,"canopy");
    const name="Field observations."+ext;
    const source='\ufeffSite;Salinity;Sample;Notes\r\n"North pier";8;00047;"Clear\r\nLight swell"\r\nSouth beach;16;00014;=1+2\r\n"West, end";2;00123;Late\r\n'.replaceAll(";",delimiter);
    await add(page,name,source,"application/octet-stream");
    await open(page,name).click();
    const table=dialog(page).getByRole("table",{name});
    await button(page,"Sort by Salinity").click();
    await expect(table.getByRole("row").nth(1)).toContainText("West, end");
    await expect(table.getByRole("row").last()).toContainText("South beach");
    if(ext==="csv") await screenshot(page,"table-read");
    await button(page,"Edit").click();
    await expect(field(page,"Cell A2")).toHaveValue("North pier");
    await expect(field(page,"Cell D2")).toHaveValue("Clear\nLight swell");
    await expect(field(page,"Cell D3")).toHaveValue("=1+2");
    await button(page,"Add row").click();
    await expect(field(page,"Cell A5")).toBeFocused();
    await button(page,"Add column").click();
    await expect(field(page,"Cell E5")).toBeFocused();
    await button(page,"Delete column E").click();
    await button(page,"Delete row 5").click();
    await field(page,"Cell D4").fill("temporary");
    await button(page,"Undo change").click();
    await expect(field(page,"Cell D4")).toHaveValue("Late");
    await field(page,"Cell D4").fill('After "sunset"'+delimiter+'now\nClear');
    await field(page,"Cell D4").press("Shift+Tab");
    await expect(field(page,"Cell C4")).toBeFocused();
    if(ext==="csv") await screenshot(page,"table-edit");
    const expected=source.replace("Late",'"After ""sunset""'+delimiter+'now\r\nClear"');
    await button(page,"Edit as text").click();
    await expect(field(page,"Contents")).toHaveValue(expected.slice(1).replaceAll("\r\n","\n"));
    await button(page,"Edit as table").click();
    await button(page,"Save version").click();
    await expect(dialog(page)).toHaveCount(0);
    await sync(page);
    const result=await bytes(page,()=>action(page,name,"Download"));
    expect(result.data.equals(Buffer.from(expected))).toBe(true);
  });
}
