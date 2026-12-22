import { csvTable } from "../src/csv";
import { expect, register, test } from "./fixtures";
import { add, button, dialog, open } from "./actions";

test("CSV records keep quoted line breaks and trailing cells within the preview limits",() => {
  expect(csvTable('a,b,\n"c,d","e\nf","""g"""\n')?.rows).toEqual([
    ["a","b",""],["c,d","e\nf",'"g"'],
  ]);
  expect(csvTable("a,\n\nb,")?.rows).toEqual([["a",""],[""],["b",""]]);
  expect(csvTable("a,b\nc,d\n",2,2)?.clipped).toBe(false);
  expect(csvTable("a,b\nc,d\nx,y",2,2)?.clipped).toBe(true);
  expect(csvTable(",".repeat(200_000),2,3)).toEqual({rows:[["","",""]],columns:3,clipped:true});
  for (const unsupported of ['', 'a,"oops', 'a,"b"c', 'a,b"c']) expect(csvTable(unsupported)).toBeNull();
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
