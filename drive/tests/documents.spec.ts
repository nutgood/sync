import { unzipSync } from "fflate";
import type { Page } from "@playwright/test";
import { mapSelection, scalarLength, splice, utf16Offset } from "../src/document";
import { diagnose, expect, Instance, openLink, register, test } from "./fixtures";
import { action, button, bytes, choose, createLink, dialog, field, newFolder, open, pair, screenshot, sync } from "./actions";

const text = (page:Page) => page.getByRole("textbox",{name:"Document text"});
const saved = (page:Page) => expect(dialog(page).getByRole("status")).toHaveText(/^\s*(Synced|Saved locally|Offline · Saved locally)\s*$/);

async function create(page:Page, name:string) {
  await button(page,"More upload options").click();
  await choose(page,"Collaborative document");
  await field(page,"Document name").fill(name);
  await button(page,"Create document").click();
  await expect(text(page)).toBeEditable();
}

async function select(page:Page, token:string) {
  await text(page).evaluate((node,token) => {
    node.focus();
    const start = node.textContent!.indexOf(token);
    if (start < 0) throw new Error("Missing selection");
    const point = (position:number):[Node,number] => {
      const walker = document.createTreeWalker(node,NodeFilter.SHOW_TEXT);
      while (walker.nextNode()) {
        const part = walker.currentNode as Text;
        if (part.length >= position) return [part,position];
        position -= part.length;
      }
      return [node,0];
    };
    const selected = document.createRange();
    selected.setStart(...point(start)); selected.setEnd(...point(start+token.length));
    const selection = getSelection()!;
    selection.removeAllRanges(); selection.addRange(selected);
  },token);
}

async function insert(page:Page, value:string, atStart = false) {
  // Use native editing keys. Programmatic focus inside a second Firefox
  // window can stall while the browser transfers its active selection.
  await text(page).click();
  await page.keyboard.press(atStart?"Control+Home":"Control+End");
  await page.keyboard.insertText(value);
}

test("document splices preserve scalar offsets, repeated characters and surrogate pairs", () => {
  expect(splice("🌄aaaa","🌄aaaaa",2)).toEqual({op:"splice",at:1,delete:0,insert:"a"});
  expect(splice("🗻 🐶","🗻 🐱")).toEqual({op:"splice",at:2,delete:1,insert:"🐱"});
  expect(splice("a𐀀","a𐐀")).toEqual({op:"splice",at:1,delete:1,insert:"𐐀"});
  expect(mapSelection({start:2,end:4},"💚 hello","two 💚 hello")).toEqual({start:6,end:8});
  expect(scalarLength("abc😄🚂")).toBe(5);
  expect(utf16Offset("abc😄🚂",4)).toBe(5);
});

test("a rich document keeps formatting, named revisions, fields and list data across restore and ZIP export",async ({page,drive}) => {
  diagnose(page);
  await register(page,drive.setup,"rory");
  await newFolder(page,"Summer project");
  await open(page,"Summer project").click();
  const name = "Field journal";
  await create(page,name);
  const heading = "The northern route";
  const first = heading + "\n\nLeave the cabin at 07:30 and follow the path by the lake.";
  await text(page).fill(heading);
  await page.keyboard.press("Enter");
  await page.keyboard.press("Enter");
  await page.keyboard.type(first.slice(heading.length+2),{delay:12});
  await saved(page);
  await expect.poll(() => text(page).textContent()).toBe(first);
  await select(page,heading);
  await button(page,"Bold").click();
  await expect(text(page).locator(".bold")).toHaveText(heading);
  await select(page,"07:30");
  await button(page,"Highlight").click();
  await expect(text(page).locator(".highlight")).toHaveText("07:30");

  await button(page,"Fields and list").click();
  await field(page,"Field name").fill("Meeting point");
  await field(page,"Field value").fill("Boathouse");
  await button(page,"Add field").click();
  await expect(dialog(page).getByText("Boathouse",{exact:true})).toBeVisible();
  await field(page,"List item").fill("Bring a map");
  await button(page,"Add item").click();
  await expect(dialog(page).getByText("Bring a map",{exact:true})).toBeVisible();
  await field(page,"List item").fill("Check the weather");
  await button(page,"Add item").click();
  await button(page,"Move item 2 up").click();
  await expect(dialog(page).locator(".data bdi.grow")).toHaveText(["Check the weather","Bring a map"]);
  await screenshot(page,"document-fields");
  await button(page,"Remove item 1").click();
  await expect(dialog(page).locator(".data bdi.grow")).toHaveText(["Bring a map"]);

  await button(page,"Document versions").click();
  await field(page,"Version name").fill("Original plan");
  await button(page,"Save version").click();
  await expect(button(page,"Original plan")).toBeVisible();
  await text(page).fill("Revised plan");
  await saved(page);
  await button(page,"Original plan").click();
  await expect(text(page)).toHaveAttribute("aria-readonly","true");
  await expect(text(page).locator(".bold")).toHaveText(heading);
  await screenshot(page,"document-versions");
  await button(page,"Back to current").click();
  await expect(text(page)).toHaveText("Revised plan");
  await button(page,"Original plan").click();
  await button(page,"Restore version").click();
  await button(page,"Confirm restore").click();
  await expect(text(page)).toHaveAttribute("aria-readonly","false");
  await expect(text(page).locator(".highlight")).toHaveText("07:30");
  const exported = await bytes(page,() => button(page,"Download plain text").click());
  expect(exported.name).toBe("Field journal.txt");
  expect(exported.data.toString()).toBe(first + "\n\nMeeting point: Boathouse\n\n• Bring a map");
  await button(page,"Done").click();
  await sync(page);
  await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
  const zip = await bytes(page,() => action(page,"Summer project","Download ZIP"));
  const files = unzipSync(zip.data);
  expect(Buffer.from(files["Summer project/Field journal.txt"]).equals(exported.data)).toBe(true);
  await button(page,"Recent").click();
  await open(page,name).click();
  await expect(text(page).locator(".bold")).toHaveText(heading);
});

test("an edit over the size limit can be undone without blocking the document",async({page,drive})=>{
  await register(page,drive.setup,"harbour");
  await newFolder(page,"Log");
  await open(page,"Log").click();
  await create(page,"Tides");
  await insert(page,"High water");
  await saved(page);
  const large="x".repeat(600_000), alert=dialog(page).getByRole("alert");
  await button(page,"Fields and list").click();
  const name=field(page,"Field name");
  await name.fill("k".repeat(256));
  await expect(name).toHaveValue("k".repeat(256));
  await expect(button(page,"Add field")).toBeDisabled();
  await name.fill("Notes");
  await field(page,"Field value").fill(large);
  await expect(button(page,"Add field")).toBeDisabled();
  expect((await field(page,"Field value").inputValue()).length).toBe(large.length);
  const item=field(page,"List item");
  await item.fill(large);
  await expect(button(page,"Add item")).toBeDisabled();
  expect((await item.inputValue()).length).toBe(large.length);
  await item.fill("Tide table");
  await item.press("Enter");
  await expect(item).toHaveValue("");
  await expect(dialog(page).getByText("Tide table",{exact:true})).toBeVisible();
  // Each value fits, but both don't.
  await field(page,"Field value").fill(large.slice(0,400_000));
  await button(page,"Add field").click();
  await expect(field(page,"Field value")).toHaveValue("");
  await field(page,"Field name").fill("More notes");
  await field(page,"Field value").fill(large.slice(0,300_000));
  await button(page,"Add field").click();
  await expect(alert).toContainText("size or history limit");
  await expect(alert).toContainText("The change wasn’t saved.");
  // The form keeps the value, so it can be shortened instead of retyped.
  await expect(field(page,"Field value")).toHaveValue(large.slice(0,300_000));
  await field(page,"Field value").fill("Slack at noon");
  await button(page,"Add field").click();
  await expect(alert).toHaveCount(0);
  await expect(dialog(page).getByText("Slack at noon",{exact:true})).toBeVisible();
  await button(page,"Close panel").click();
  await text(page).fill("High water"+large);
  await expect(alert).toContainText("512 KB");
  await text(page).fill("High water");
  await expect(alert).toHaveCount(0);
  await insert(page," at six");
  await saved(page);
  await button(page,"Done").click();
  await open(page,"Tides").click();
  await expect(text(page)).toHaveText("High water at six");
});

test("two editors show presence, preserve concurrent offline edits and converge after reconnect",async ({page,browser,drive}) => {
  diagnose(page);
  await register(page,drive.setup,"sam");
  const name = "Shared itinerary";
  await create(page,name);
  await text(page).fill("Day one");
  await button(page,"Done").click();
  await sync(page);
  const second = await browser.newPage({viewport:{width:1440,height:920}});
  try {
    diagnose(second);
    await pair(page,second,drive.origin,"sam","Laptop");
    await open(second,name).click();
    await expect(text(second)).toHaveText("Day one");
    await open(page,name).click();
    await expect(dialog(page)).toContainText("2 editing");
    await insert(page," · Departure");
    await expect(text(second)).toHaveText("Day one · Departure");
    await insert(second," from the station");
    await expect(text(page)).toHaveText("Day one · Departure from the station");
    // The long typing burst crosses several local saves while the second
    // browser inserts at the start. Neither an in-flight reply nor a remote
    // update should move ongoing typing onto another author's revision.
    await insert(page,". ");
    const detail = "Take the 08:15 train to the lake.";
    await Promise.all([page.keyboard.type(detail,{delay:36}),insert(second,"Friday · ",true)]);
    for (const p of [page,second]) {
      await expect(text(p)).toHaveText("Friday · Day one · Departure from the station. " + detail);
    }
    await select(page,"Day one");
    await button(page,"Bold").click();
    await expect(text(second).locator(".bold")).toHaveText("Day one");
    await screenshot(page,"document-collaborators");

    // Force a real partition for both transports, including existing sockets.
    await drive.stop();
    // Several distinct local saves on each side must not count as failed
    // reconnects. The host disappears without an OS network transition.
    await Promise.all([insert(page," / Pack maps"),insert(second," / Pack snacks")]);
    for (const item of [" and"," water",","," two"," warm"," coats","."]) {
      await Promise.all([saved(page),saved(second)]);
      await page.keyboard.insertText(item);
    }
    await Promise.all([saved(page),saved(second)]);
    await expect(text(page)).not.toContainText("Pack snacks");
    await expect(text(second)).not.toContainText("Pack maps");
    await drive.start(false);
    // Check both live editors before any foreground sync or navigation.
    await Promise.all([
      expect(text(page)).toContainText("Pack snacks",{timeout:25_000}),
      expect(text(second)).toContainText("Pack maps and water, two warm coats.",{timeout:25_000}),
    ]);
    await expect(dialog(page)).toContainText("2 editing");
    await Promise.all([button(page,"Done").click(),button(second,"Done").click()]);
    for (const p of [page,second,page]) await sync(p);
    await open(page,name).click();
    await open(second,name).click();
    for (const p of [page,second]) {
      await expect(text(p)).toContainText("Pack maps");
      await expect(text(p)).toContainText("Pack snacks");
      await expect(text(p).locator(".bold")).toHaveText("Day one");
    }
    expect(await text(page).textContent()).toBe(await text(second).textContent());
  } finally { await second.close(); }
});

test("an anonymous document link stays read-only and follows changes across a share",async ({page,drive,browser}) => {
  diagnose(page);
  await register(page,drive.setup,"nina");
  const name = "Trip notes";
  await create(page,name);
  const heading = "Morning ferry";
  const body = "Take the first boat from Malcesine. Meet by the pier at 08:15, then walk up to the castle.";
  const note = heading + "\n\n" + body;
  await text(page).fill(heading);
  await page.keyboard.press("Enter");
  await page.keyboard.press("Enter");
  await page.keyboard.insertText(body);
  await select(page,heading);
  await button(page,"Bold").click();
  await expect(text(page).locator(".bold")).toHaveText(heading);
  await select(page,"Malcesine");
  await button(page,"Italic").click();
  await expect(text(page).locator(".italic")).toHaveText("Malcesine");
  await select(page,"08:15");
  await button(page,"Highlight").click();
  await expect(text(page).locator(".highlight")).toHaveText("08:15");
  await button(page,"Done").click();
  const link = await createLink(page,name);
  const viewer = await browser.newPage({viewport:{width:390,height:844}});
  try {
    diagnose(viewer);
    await openLink(viewer,link);
    await expect(text(viewer)).toHaveText(note);
    await expect(text(viewer).locator(".italic")).toHaveText("Malcesine");
    await expect(text(viewer).locator(".highlight")).toHaveText("08:15");
    await expect(text(viewer)).toHaveAttribute("aria-readonly","true");
    await expect(button(viewer,"Share")).toHaveCount(0);
    await expect(button(viewer,"Document versions")).toHaveCount(0);
    await expect(button(viewer,"Writer copy")).toHaveCount(0);
    await screenshot(viewer,"document-shared");
    await open(page,name).click();
    const literal = " 🌲 <b>is text</b>";
    await insert(page,literal);
    await button(page,"Done").click();
    await sync(page); await sync(viewer);
    await expect(text(viewer)).toHaveText(note + literal);
    await expect(text(viewer).locator("b")).toHaveCount(0);
    const exported = await bytes(viewer,() => button(viewer,"Download").click());
    expect(exported.data.toString()).toBe(note + literal);
    expect(await viewer.evaluate(async () => (await indexedDB.databases()).length)).toBe(0);
  } finally { await viewer.close(); }
});

test("a Writer copy preserves formatting and unsaved text without changing the collaborative original",async({page})=>{
  const host=new Instance([],{DRIVE_OFFICE:"ask"});
  await host.start();
  try {
    await register(page,host.setup,"meadow");
    await newFolder(page,"River diary.odt");
    await create(page,"River diary");
    const start="A  walk by the river";
    await text(page).fill(start);
    await saved(page);
    await select(page,"walk");
    await button(page,"Bold").click();
    await expect(text(page).locator(".bold")).toHaveText("walk");
    await button(page,"Fields and list").click();
    await field(page,"Field name").fill("Route");
    await field(page,"Field value").fill("South & west");
    await button(page,"Add field").click();
    await field(page,"List item").fill("Pack lunch");
    await button(page,"Add item").click();
    await expect(dialog(page).getByText("Pack lunch",{exact:true})).toBeVisible();
    await button(page,"Close panel").click();
    const end=" & back <at noon> 🌿";
    await insert(page,end);
    await button(page,"Writer copy").click();
    const modal=page.getByRole("dialog",{name:"Make a Writer copy"});
    await expect(modal).toContainText("My drive");
    await expect(field(page,"Name")).toHaveValue("River diary");
    await button(page,"Cancel").click();
    await expect.poll(()=>text(page).textContent()).toBe(start+end);
    await button(page,"Writer copy").click();
    await button(page,"Create copy and edit").click();
    await expect(modal.getByRole("alert")).toBeVisible();
    await field(page,"Name").fill("Nature walk.odt");
    await button(page,"Create copy and edit").click();
    await expect(field(page,"Paragraph 1")).toHaveValue(start+end);
    await expect(field(page,"Paragraph 3")).toHaveValue("Route: South & west");
    await expect(field(page,"Paragraph 5")).toHaveValue("• Pack lunch");
    await field(page,"Paragraph 3").fill("Route: Round trip");
    await button(page,"Save").click();
    await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await button(page,"Close file").click();
    await open(page,"Nature walk.odt").click();
    const savedFile=await bytes(page,()=>button(page,"Download original").click());
    const xml=new TextDecoder().decode(unzipSync(savedFile.data)["content.xml"]);
    expect(xml).toContain('fo:font-weight="bold"');
    expect(xml).toMatch(/<text:span [^>]*>walk<\/text:span>/);
    expect(xml).toContain("&lt;at noon");
    expect(xml).toContain("Round trip");
    await button(page,"Close file").click();
    await open(page,"River diary").click();
    await expect.poll(()=>text(page).textContent()).toBe(start+end);
    await button(page,"Fields and list").click();
    await expect(dialog(page).getByText("South & west",{exact:true})).toBeVisible();
    await button(page,"Done").click();
    await sync(page);
  } finally {await host.cleanup();}
});

test("confirming composed text waits for a second Enter and pasted lines stay visible",async({page,drive})=>{
  await register(page,drive.setup,"voyage");
  await create(page,"Ports");
  await button(page,"Fields and list").click();
  await field(page,"Field name").fill("Route");
  for(const [label,value] of [["Field value","大阪\n東京"],["List item","Auckland\nWellington"]]){
    const input=field(page,label);
    await input.fill(value);
    // Some WebKit input methods finish composition before the keydown.
    const accepted=await input.evaluate(el=>{
      const event=new KeyboardEvent("keydown",{key:"Enter",bubbles:true,cancelable:true});
      Object.defineProperty(event,"keyCode",{value:229});
      return el.dispatchEvent(event);
    });
    expect(accepted).toBe(true);
    await expect(input).toHaveValue(value);
    await input.press("Enter");
    await expect(input).toHaveValue("");
    const shown=dialog(page).locator("bdi").filter({hasText:value.split("\n")[0]});
    await expect(shown).toHaveText(value);
    await expect(shown).toHaveCSS("white-space","pre-wrap");
  }
});
