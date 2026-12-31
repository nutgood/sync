import { unzipSync } from "fflate";
import { docx, odf, pptx, tableXlsx, xlsx } from "./office-fixtures";
import { credentials, expect, openLink, openSetup, register, test, Instance } from "./fixtures";
import { action, add, button, bytes, choose, createLink, dialog, field, heading, newFolder, open, pair, screenshot, signOut, sync } from "./actions";
import manifest from "../src/office/engine.json" with { type: "json" };
import { PreviewIndex } from "../src/office/preview-index";
import { blank, type NewFormat } from "../src/office/new";
import { formats } from "../src/office/formats";
import type { Page, Request as PlaywrightRequest } from "@playwright/test";
import { expectOfficeDownload, interruptOfficeBody } from "./office-download";
import { holdListings } from "./preview-reads";

// The ordinary suite must work without contacting a distribution server.
// The first-use cases below run their own hosts with controlled assets.
test.use({drive:async({},use)=>{
  const host=new Instance([],{DRIVE_OFFICE:"ask"});
  try {await host.start();await use(host);}
  finally {await host.cleanup();}
}});

function gate(){
  let resolve!:()=>void;
  const promise=new Promise<void>(release=>{resolve=release;});
  return {promise,resolve};
}

async function saveData(page:Page){
  await page.addInitScript(()=>Object.defineProperty(navigator,"connection",{value:{saveData:true}}));
}

function content(data:Buffer){
  return new TextDecoder().decode(unzipSync(data)["content.xml"]);
}

async function create(page:Page,kind:string,name:string) {
  await button(page,"More upload options").click();
  await choose(page,"New Office file");
  await page.getByRole("button",{name:new RegExp("^"+kind)}).click();
  await field(page,"Name").fill(name);
  await button(page,"Create and edit").click();
  await expect(button(page,"Save")).toBeEnabled();
}

async function upload(page:Page,ext:NewFormat) {
  await add(page,"Fieldwork."+ext,await odf(ext),formats[ext].mime);
}

test("blank document and slide packages contain no example text",async()=>{
  for(const ext of ["odt","odp"] as const){
    const xml=content(Buffer.from(await blank(ext).arrayBuffer()));
    expect(xml.replace(/<[^>]*>/g,"").trim()).toBe("");
  }
});

test("create, edit, download and reopen a document, spreadsheet and presentation without the full editor",async({page,drive})=>{
  const requests:string[]=[];
  page.on("request",r=>{if(r.url().startsWith("https://") || r.url().includes("/office/")) requests.push(r.url());});
  await register(page,drive.setup);
  expect(requests).toEqual([]);
  for(const [kind,ext,name,where,value] of [
    ["Document","odt","Field notes","Paragraph 1","A morning by the inlet"],
    ["Spreadsheet","ods","Water quality","A1","Salinity"],
    ["Presentation","odp","Briefing","Text 1","A year on the coast"],
  ]){
    const file=name+"."+ext;
    await create(page,kind,name);
    await expect(field(page,where)).toHaveValue("");
    await field(page,where).fill(value);
    await button(page,"Save").click();
    await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await button(page,"Close file").click();
    await open(page,file).click();
    await expect(page.getByText(value,{exact:true})).toBeVisible();
    const saved=await bytes(page,()=>button(page,"Download original").click());
    expect(saved.name).toBe(file);
    expect(content(saved.data)).toContain(value);
    if(ext!=="ods") expect(content(saved.data).replace(/<[^>]*>/g,"").trim()).toBe(value);
    if(ext==="odp"){
      await button(page,"Present").click();
      await expect(button(page,"End presentation")).toBeVisible();
      await button(page,"End presentation").click();
    }
    await button(page,"Close file").click();
    await sync(page);
  }
  expect(requests.filter(url=>url.includes("zetaoffice")||url.includes("/assets/")||url.endsWith("/download"))).toEqual([]);
});

test("an interrupted edit survives an offline tab close and can be recovered from another signed-in tab",async({page,drive,context})=>{
  await register(page,drive.setup);
  await upload(page,"odt");
  await sync(page);
  const second=await context.newPage();
  await openSetup(second,drive.origin);
  await expect(open(second,"Fieldwork.odt")).toBeVisible();
  await open(page,"Fieldwork.odt").click();
  await button(page,"Edit").click();
  await expect(field(page,"Paragraph 1")).toBeVisible();
  await open(second,"Fieldwork.odt").click();
  await button(second,"Edit").click();
  await expect(second.getByText(/being edited in another tab/)).toBeVisible();
  await button(second,"Close file").click();
  await drive.stop();
  try {
    await page.bringToFront();
    await field(page,"Paragraph 1").fill("Coordinates of the winter station");
    await expect(page.locator("dialog[open] .meta")).toContainText("Draft saved on this device");
    await page.close();
  } finally { await drive.start(false); }
  await open(second,"Fieldwork.odt").click();
  await expect(button(second,"Recover draft")).toBeVisible();
  await screenshot(second,"office-recovery");
  await button(second,"Recover draft").click();
  await expect(field(second,"Paragraph 1")).toHaveValue("Coordinates of the winter station");
  await button(second,"Save").click();
  await expect(second.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
  await button(second,"Close file").click();
  await sync(second);
});

test("sign-out in a different tab offers a standalone copy of the open Office edit",async({page,drive,context})=>{
  await register(page,drive.setup);
  await upload(page,"odt");
  const other=await context.newPage();
  await openSetup(other,drive.origin);
  await expect(open(other,"Fieldwork.odt")).toBeVisible();
  await open(page,"Fieldwork.odt").click();
  await button(page,"Edit").click();
  await field(page,"Paragraph 1").fill("Morning tide");
  await expect(page.locator("dialog[open] .meta")).toContainText("Draft saved on this device");
  await field(page,"Paragraph 2").fill("High water at eight");
  await signOut(other);
  await expect(page.getByRole("heading",{name:"Save your draft"})).toBeVisible();
  await expect(button(other,"Sign in")).toBeVisible();
  const copy=await bytes(page,()=>button(page,"Download draft").click());
  expect(copy.name).toBe("Fieldwork.odt");
  expect(content(copy.data)).toContain("Morning tide");
  expect(content(copy.data)).toContain("High water at eight");
  await button(page,"Return to sign in").click();
  await button(page,"Clear draft").click();
  await expect(button(page,"Sign in")).toBeVisible();
});

test("a removed browser can export its only local Office draft before clearing the device",async({page,drive,browser})=>{
  await register(page,drive.setup);
  await upload(page,"odt");
  await sync(page);
  const remote=await browser.newContext();
  try {
    const author=await remote.newPage();
    await pair(page,author,drive.origin);
    await open(author,"Fieldwork.odt").click();
    await button(author,"Edit").click();
    await field(author,"Paragraph 1").fill("Unpublished marsh observations");
    await expect(author.locator("dialog[open] .meta")).toContainText("Draft saved on this device");
    await author.close();
    await button(page,"Devices").click();
    await button(page,"Remove").click();
    await button(page,"Remove device").click();
    await expect(page.getByText("Second browser",{exact:true})).toHaveCount(0);
    await button(page,"Close").click();
    const revoked=await remote.newPage();
    await openSetup(revoked,drive.origin);
    await credentials(revoked,"robin",false);
    await expect(revoked.getByRole("heading",{name:"This browser was removed"})).toBeVisible();
    await expect(revoked.getByText(/No pending changes/)).toHaveCount(0);
    await expect(revoked.getByRole("region",{name:"Office drafts"})).toContainText("Fieldwork.odt");
    await button(revoked,"Clear removed device data").click();
    await button(revoked,"Keep local data").click();
    const draft=await bytes(revoked,()=>button(revoked,"Download draft").click());
    expect(draft.name).toBe("Fieldwork.odt");
    expect(content(draft.data)).toContain("Unpublished marsh observations");
    await button(revoked,"Clear removed device data").click();
    await button(revoked,"Discard and clear").click();
    await expect(button(revoked,"Sign in")).toBeVisible();
    await open(page,"Fieldwork.odt").click();
    await expect(page.getByText("Fieldwork",{exact:true})).toBeVisible();
  } finally {await remote.close();}
});

test("document search keeps earlier hits past the text cache and counts unavailable previews",()=>{
  const index=new PreviewIndex();
  const items=Array.from({length:600},(_,i)=>String(i)+":v1");
  const key=(s:string)=>s;
  for(let n=1;n<=10;n++){
    const {batch,remaining}=index.page("inlet",items,key,n*64);
    expect(batch.length).toBe(n===10?24:64);
    expect(remaining).toBe(Math.max(0,600-n*64));
    for(const id of batch) index.record(id,id==="2:v1"?undefined:id==="0:v1"||id==="599:v1"?"Inlet":"Other");
  }
  const finished=index.page("inlet",items,key,640);
  expect(finished.searched).toBe(599);
  expect(finished.batch).toEqual([]);
  expect([...finished.hits]).toEqual(["0:v1","599:v1"]);
  items[0]="0:v2";
  const changed=index.page("inlet",items,key,640);
  expect(changed.batch).toEqual(["0:v2"]);
  expect([...changed.hits]).toEqual(["599:v1"]);
  expect(index.page("seals",items,key,64).hits.size).toBe(0);
  const retry=new PreviewIndex();
  retry.page("inlet",["v1"],key,1);
  retry.failed();
  expect(retry.page("inlet",["v1"],key,1).remaining).toBe(1);
  expect(retry.page("inlet",["v1"],key,2).batch).toEqual(["v1"]);
});

test("encrypted previews can be searched on a second device and follow replacement versions",async({page,browser,drive})=>{
  await register(page,drive.setup);
  await upload(page,"odt");
  const item="Fieldwork.odt";
  await expect(open(page,item).locator("img.office-cover")).toBeVisible();
  await sync(page);
  const second=await browser.newPage();
  await pair(page,second,drive.origin);
  const search=field(second,"Search files and folders");
  await search.fill("Monitor the tide");
  await expect(open(second,item)).toBeVisible();
  await expect(open(second,item).locator("img.office-cover")).toBeVisible();
  await search.clear();
  await open(page,item).click();
  await button(page,"Edit").click();
  await field(page,"Paragraph 2").fill("Survey the inlets and harbours");
  await button(page,"Save").click();
  await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
  await button(page,"Close file").click();
  await expect(open(page,item).locator("img.office-cover")).toBeVisible();
  await sync(page);
  await search.fill("INLETS");
  await expect(open(second,item)).toBeVisible();
  await search.fill("Monitor the tide");
  await expect(open(second,item)).toHaveCount(0);
  await search.clear();
  await action(second,item,"Version history");
  await expect(button(second,"Restore")).toHaveCount(1);
  await button(second,"Close").click();
  await action(second,item,"Move to trash");
  await button(second,"Move to trash").click();
  await expect(open(second,item)).toHaveCount(0);
  await sync(second);
  await button(second,"Trash").click();
  await button(second,"Empty trash").click();
  await dialog(second).getByRole("button",{name:"Empty trash",exact:true}).click();
  await expect(heading(second,"Trash is empty")).toBeVisible();
  await sync(page);
  await expect(open(page,item)).toHaveCount(0);
  await field(page,"Search files and folders").fill("INLETS");
  await expect(open(page,item)).toHaveCount(0);
  await second.close();
});

test("a save based on an old version keeps both writers' files",async({page,browser,drive})=>{
  await register(page,drive.setup);
  await upload(page,"odt");
  await add(page,"Fieldwork (conflict copy).odt",await odf("odt"),formats.odt.mime);
  await sync(page);
  const remote=await browser.newContext();
  const second=await remote.newPage();
  await pair(page,second,drive.origin);
  for(const tab of [page,second]){
    await open(tab,"Fieldwork.odt").click();
    await button(tab,"Edit").click();
    await expect(field(tab,"Paragraph 1")).toBeVisible();
  }
  await field(page,"Paragraph 1").fill("First writer");
  await button(page,"Save").click();
  await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
  await button(page,"Close file").click();
  await sync(page);
  // Wait for the second replica to see the new head while its editor
  // deliberately keeps the old version open.
  const tab=await second.context().newPage();
  await openSetup(tab,drive.origin);
  await expect(open(tab,"Fieldwork.odt")).toBeVisible();
  await sync(tab);
  await open(tab,"Fieldwork.odt").click();
  await expect(tab.getByText("First writer",{exact:true})).toBeVisible();
  await tab.close();
  await second.bringToFront();
  await field(second,"Paragraph 1").fill("Second writer");
  await button(second,"Save").click();
  await expect(second.getByText(/The original changed/)).toBeVisible();
  await screenshot(second,"office-conflict");
  await button(second,"Save a copy to My drive").click();
  await expect(open(second,"Fieldwork (conflict copy 2).odt")).toBeVisible();
  for(const [name,title] of [["Fieldwork.odt","First writer"],["Fieldwork (conflict copy).odt","Fieldwork"],
      ["Fieldwork (conflict copy 2).odt","Second writer"]]){
    await open(second,name).click();
    await expect(second.getByText(title,{exact:true})).toBeVisible();
    await button(second,"Close file").click();
  }
  await remote.close();
});

test("a link recipient can read an Office file without an account or edit controls",async({page,browser,drive})=>{
  await register(page,drive.setup);
  await upload(page,"odp");
  await sync(page);
  const link=await createLink(page,"Fieldwork.odp");
  const guest=await browser.newPage();
  await openLink(guest,link);
  await button(guest,"Open preview").click();
  await expect(guest.getByText("Survey results",{exact:true})).toBeVisible();
  await expect(button(guest,"Edit")).toHaveCount(0);
  await expect(button(guest,"Version history")).toHaveCount(0);
  await expect(guest.locator("iframe")).toHaveCount(0);
  await guest.close();
});

// Writer may finish autosaving between two status checks. The downloaded
// document in each test is the assertion that the typed text survived.
async function waitForWriterSave(page:Page,offline=false) {
  const status=page.locator("dialog[open] .meta [aria-live]");
  await expect(status).toHaveText(offline
    ? /^(Draft saved on this device|Saved locally)$/
    : /^(Draft saved on this device|Saved locally|Saved)$/);
}

async function downloadParts(page:Page,name:string) {
  await button(page,"Save").click();
  await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
  await button(page,"Close file").click();
  await open(page,name).click();
  const {data}=await bytes(page,()=>button(page,"Download original").click());
  await button(page,"Close file").click();
  return Object.fromEntries(Object.entries(unzipSync(data)).map(([k,v])=>[k,new TextDecoder().decode(v)]));
}

test("quick editing keeps other package parts, slide order, shared strings and formulas intact",async({drive,page})=>{
  await register(page,drive.setup);
  await add(page,"Survey.docx",docx(),"application/octet-stream");
  await open(page,"Survey.docx").click();
  await expect(page.getByText("Survey notes",{exact:true})).toBeVisible();
  await button(page,"Next page").click();
  await expect(page.getByText("Second page",{exact:true})).toBeVisible();
  await button(page,"Previous page").click();
  await button(page,"Edit").click();
  await field(page,"Paragraph 1").fill("Survey & field notes");
  await field(page,"Paragraph 2").fill("North pier\nShallows  B\tC");
  const word=await downloadParts(page,"Survey.docx");
  expect(word["customXml/item1.xml"]).toContain("Preserve this content");
  expect(word["word/document.xml"]).toContain("<w:b");
  expect(word["word/document.xml"]).toContain("&amp;");
  expect(word["word/document.xml"]).toContain("<w:br/>");
  expect(word["word/document.xml"]).toContain("<w:tab/>");
  await open(page,"Survey.docx").click();
  await button(page,"Edit").click();
  await expect(field(page,"Paragraph 2")).toHaveValue("North pier\nShallows  B\tC");
  await button(page,"Close file").click();

  await add(page,"Results.xlsx",xlsx(),"application/octet-stream");
  await open(page,"Results.xlsx").click();
  await button(page,"Edit").click();
  await expect(field(page,"A1")).toHaveValue("North inlet");
  await field(page,"A1").fill("=B1");
  await field(page,"B2").fill("32");
  await expect(field(page,"A2")).toHaveValue("North inlet");
  await expect(field(page,"B3")).toHaveCount(0);
  for(const label of ["C1","C2","C3"]) await expect(field(page,label)).toHaveCount(0);
  await screenshot(page,"office-quick-sheet");
  await field(page,"B1").clear();
  const spreadsheet=await downloadParts(page,"Results.xlsx");
  const grid=spreadsheet["xl/worksheets/sheet2.xml"];
  expect(grid).toContain("<f>SUM(B1:B2)</f>");
  expect(grid).toContain("<v>32</v>");
  expect(grid).toContain('<c r="B1"/>');
  expect(grid).not.toContain("<v>16</v>");
  expect(grid).toContain('t="array" ref="C1:C3"');
  expect(grid).toContain('<c r="C2"/>');
  expect(grid).toContain('<c r="C3"/>');
  expect(spreadsheet["xl/worksheets/sheet3.xml"]).not.toContain("<v>16</v>");
  expect(spreadsheet["xl/workbook.xml"]).toContain('fullCalcOnLoad="1"');
  expect(grid).toContain('t="inlineStr"');
  expect(grid).toContain(">=B1</");
  expect(spreadsheet["xl/sharedStrings.xml"]).toContain("North inlet");

  await add(page,"Deck.pptx",pptx(),"application/octet-stream");
  await open(page,"Deck.pptx").click();
  await expect(page.getByText("Welcome",{exact:true})).toBeVisible();
  await button(page,"Next slide").click();
  await button(page,"Edit").click();
  await expect(field(page,"Text 1")).toHaveValue("Last slide");
  await field(page,"Text 1").fill("Thank you");
  await field(page,"Text 2").fill("Second line\nAnother");
  const deck=await downloadParts(page,"Deck.pptx");
  expect(deck["ppt/slides/slide1.xml"]).toContain("Thank you");
  expect(deck["ppt/slides/slide2.xml"]).toContain("Welcome");
  expect(deck["ppt/slides/slide1.xml"]).toContain('<a:t>Second line</a:t></a:r><a:br/><a:r><a:t>Another</a:t></a:r><a:endParaRPr');
  await sync(page);
  await expect(page.locator("img.office-cover")).toHaveCount(3);
  await screenshot(page,"office-grid");
});

test("Quick edit explains a rejected number and keeps the previous value",async({drive,page})=>{
  await register(page,drive.setup);
  await add(page,"Tides.xlsx",tableXlsx(),"application/octet-stream");
  await open(page,"Tides.xlsx").click();
  await button(page,"Edit").click();
  await expect(field(page,"A2")).toHaveValue("東京港");
  await expect(field(page,"C2")).toHaveValue("2026-01-05");
  await field(page,"B3").click();
  await page.keyboard.press("Control+a");
  await page.keyboard.type("1,250");
  await expect(page.getByRole("alert")).toContainText("B3 wasn’t changed");
  await field(page,"C2").fill("2026-1-6");
  await expect(field(page,"B3")).toHaveValue("4");
  await field(page,"A1").fill("Port");
  await expect(field(page,"C2")).toHaveValue("2026-01-06");
  await expect(page.getByRole("alert")).toHaveCount(0);
  const parts=await downloadParts(page,"Tides.xlsx");
  expect(parts["xl/worksheets/sheet2.xml"]).toContain('<c r="B3"><v>4</v></c>');
  expect(parts["xl/worksheets/sheet2.xml"]).toContain("<v>46028</v>");
  expect(parts["xl/tables/table1.xml"]).toContain('name="Port"');
});

test("Calc opens on the sheet being read, past a hidden one",async({page,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  await host.start();
  try {
    await saveData(page);
    await register(page,host.setup);
    await add(page,"Tides.xlsx",tableXlsx(),"application/octet-stream");
    await open(page,"Tides.xlsx").click();
    await field(page,"Sheet").selectOption("Notes");
    await button(page,"Edit").click();
    await field(page,"A1").fill("Read later");
    await button(page,"Get Office").click();
    await button(page,"Install Office").click();
    await expect(page.frameLocator('iframe[title="Office editor"]').locator("canvas")).toBeFocused({timeout:60_000});
    await page.keyboard.type("Typed in Calc");
    await page.keyboard.press("Enter");
    const parts=await downloadParts(page,"Tides.xlsx");
    const strings=[...parts["xl/sharedStrings.xml"].matchAll(/<si>(.*?)<\/si>/gs)].map(m=>m[1].replace(/<[^>]*>/g,""));
    const index=strings.indexOf("Typed in Calc");
    expect(index).toBeGreaterThanOrEqual(0);
    expect(parts["xl/worksheets/sheet3.xml"]).toContain("<v>"+index+"</v>");
  } finally {await host.cleanup();}
});

test("OpenDocument line breaks, hidden metadata and dependent cell values survive quick edits",async({page,drive})=>{
  await register(page,drive.setup);
  const comment='<office:annotation><text:p>Comment text</text:p></office:annotation>';
  const note='<text:note text:id="n1"><text:note-body><text:p>Footnote</text:p></text:note-body></text:note>';
  const removed='<text:tracked-changes><text:changed-region><text:deletion><text:p>Deleted words</text:p></text:deletion></text:changed-region></text:tracked-changes>';
  await add(page,"Survey.odt",await odf("odt",s=>s.replace("<office:text>","<office:text>"+removed)
    .replace("Fieldwork","Field"+comment+" notes"+note)),"application/octet-stream");
  await open(page,"Survey.odt").click();
  await button(page,"Edit").click();
  await expect(page.getByText("Field notes",{exact:true})).toBeVisible();
  await expect(page.getByText(/Comment text|Footnote|Deleted words/)).toHaveCount(0);
  await expect(field(page,"Paragraph 1")).toHaveCount(0);
  const body="  Inlet\nBirds  and fish\t9 ";
  await field(page,"Paragraph 2").fill(body);
  const result=(await downloadParts(page,"Survey.odt"))["content.xml"];
  for(const keep of [comment,note,removed,"<text:line-break/>","<text:tab/>",'<text:s text:c="2"/>']) expect(result).toContain(keep);
  await open(page,"Survey.odt").click();
  await button(page,"Edit").click();
  await expect(field(page,"Paragraph 2")).toHaveValue(body);
  await field(page,"Paragraph 2").fill(body.replace("Birds","Otters"));
  await expect((await downloadParts(page,"Survey.odt"))["content.xml"]).toContain("Otters");

  await add(page,"Counts.ods",await odf("ods",s=>s.replace("<table:table-row>","<table:table-row>"+
    '<table:table-cell office:value-type="float" office:value="14"><text:p>14</text:p></table:table-cell>'+
    '<table:table-cell table:formula="of:=[.A1]*2" office:value-type="float" office:value="28"><text:p>28</text:p></table:table-cell>'+
    '<table:table-cell/>'+
    '<table:table-cell table:formula="of:=[.A1:.B1]*2" table:number-matrix-columns-spanned="2" office:value-type="float" office:value="28"><text:p>28</text:p></table:table-cell>'+
    '<table:table-cell office:value-type="float" office:value="56"><text:p>56</text:p></table:table-cell>')),"application/octet-stream");
  await open(page,"Counts.ods").click();
  await button(page,"Edit").click();
  await field(page,"A1").fill("15");
  await expect(field(page,"D1")).toHaveCount(0);
  await expect(field(page,"E1")).toHaveCount(0);
  await field(page,"C1").fill("Count");
  await field(page,"C1").fill("Samples");
  const cells=(await downloadParts(page,"Counts.ods"))["content.xml"];
  expect(cells).toContain('table:formula="of:=[.A1]*2"');
  expect(cells).toContain('office:value="15"');
  expect(cells).not.toContain('office:value="28"');
  expect(cells).not.toContain(">28<");
  expect(cells).not.toContain('office:value="56"');
  expect(cells).not.toContain(">56<");
  expect(cells).not.toContain(">Count<");
  expect(cells).toContain(">Samples<");
});

test("protected documents remain read-only and invalid packages keep a download path",async({drive,page})=>{
  await register(page,drive.setup);
  const signed=docx({"_xmlsignatures/sig1.xml":"<Signature/>"});
  await add(page,"Signed.docx",signed,"application/octet-stream");
  await open(page,"Signed.docx").click();
  await expect(page.getByText(/limited to text preview/)).toBeVisible();
  await expect(button(page,"Edit")).toHaveCount(0);
  await button(page,"Close file").click();
  for(const [name,data] of [
    ["Broken.docx",Buffer.from("not a document")],
    ["Unsupported.docx",docx({"customXml/item2.xml":'<!DOCTYPE example><example/>'})],
  ] as const){
    await add(page,name,data,"application/octet-stream");
    await open(page,name).click();
    await expect(page.getByText("Preview unavailable")).toBeVisible();
    await expect(button(page,"Edit")).toHaveCount(0);
    const download=await bytes(page,()=>button(page,"Download original").click());
    expect(download.data.equals(data)).toBe(true);
    await button(page,"Close file").click();
  }
});

test("discard after failed full recovery leaves the original as the only Quick edit source",async({page,context,drive,browserName})=>{
  test.skip(browserName!=="chromium","Requires WebGL in a worker");
  await register(page,drive.setup);
  await upload(page,"odt");
  await sync(page);
  const tab=await context.newPage();
  await tab.route("**/office/v1/mode",route=>route.fulfill({body:"local"}));
  const mirror=gate();
  await tab.route("**/office/v1/assets/*",async route=>{
    await mirror.promise;
    await route.fulfill({body:"wrong version"});
  });
  await openSetup(tab,drive.origin);
  await expect(open(tab,"Fieldwork.odt")).toBeVisible();
  await open(page,"Fieldwork.odt").click();
  await button(page,"Edit").click();
  await field(page,"Paragraph 1").fill("Never save this part");
  await expect(page.locator("dialog[open] .meta")).toContainText("Draft saved on this device");
  await page.close();
  // Installed metadata with an incomplete cache forces recovery to go
  // through verification. The mirror cannot supply the missing build.
  await tab.evaluate(async entries=>{
    const cache=await caches.open("drive-office-v1");
    for(const asset of entries) await cache.put("/office/v1/verified/"+encodeURIComponent(asset.sha256),new Response("partial"));
  },manifest);
  await open(tab,"Fieldwork.odt").click();
  await button(tab,"Recover draft").click();
  await expect(tab.getByText("Opening editor…")).toBeVisible();
  mirror.resolve();
  await expect(tab.getByText(/matching Office mirror/)).toBeVisible();
  await button(tab,"Discard").click();
  await button(tab,"Discard draft").click();
  await button(tab,"File options").click();
  await button(tab,"Quick edit").click();
  await expect(field(tab,"Paragraph 1")).toHaveValue("Fieldwork");
  await field(tab,"Paragraph 2").fill("Later edit");
  const doc=await downloadParts(tab,"Fieldwork.odt");
  expect(doc["content.xml"]).toContain("Later edit");
  expect(doc["content.xml"]).not.toContain("Never save this part");
});

test("an incompatible Office mirror leaves Quick edit usable and caches nothing",async({drive,page,browserName})=>{
  test.skip(browserName!=="chromium","Requires WebGL in a worker");
  await saveData(page);
  await page.route("**/office/v1/mode",route=>route.fulfill({body:"local"}));
  await page.route("**/office/v1/assets/*",route=>route.fulfill({body:"unexpected release"}));
  await register(page,drive.setup);
  await upload(page,"odt");
  await open(page,"Fieldwork.odt").click();
  await button(page,"Get Office").click();
  await button(page,"Install Office").click();
  await expect(page.getByRole("alert")).toContainText("matching Office mirror");
  expect(await page.evaluate(async()=>(await (await caches.open("drive-office-v1")).keys()).length)).toBe(0);
  await button(page,"Done").click();
  await button(page,"Edit").click();
  await expect(field(page,"Paragraph 1")).toHaveValue("Fieldwork");
});

test("optional full editor renders, exports, saves offline and reuses verified browser assets",async({page,context,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  await host.start();
  try {
    const files:string[]=[];
    const thirdParty:string[]=[];
    context.on("request",r=>{
      const url=new URL(r.url());
      if(url.pathname.startsWith("/office/v1/assets/")) files.push(url.pathname);
      if(/^https?:$/.test(url.protocol) && url.origin!==host.origin) thirdParty.push(url.origin);
    });
    await register(page,host.setup);
    await upload(page,"odt");
    await open(page,"Fieldwork.odt").click();
    await expect(page.locator("dialog[open] canvas")).toBeVisible({timeout:60_000});
    await button(page,"File options").click();
    const pdf=await bytes(page,()=>button(page,"Export PDF").click());
    expect(pdf.data.subarray(0,5).toString()).toBe("%PDF-");
    await button(page,"Edit").click();
    await expect(button(page,"Save")).toBeEnabled();
    const frame=page.frames().find(f=>f.url().endsWith("/office/v1/editor"))!;
    await expect(frame.locator("canvas")).toBeFocused();
    await host.stop();
    try {
      await page.keyboard.type("Revised ");
      await waitForWriterSave(page,true);
      await button(page,"Save").click();
      await expect(page.getByText("Saved locally",{exact:true})).toBeVisible();
    } finally {await host.start(false);}
    await button(page,"Close file").click();
    await sync(page);
    await open(page,"Fieldwork.odt").click();
    await expect(page.locator("dialog[open] canvas")).toBeVisible();
    const saved=await bytes(page,()=>button(page,"Download original").click());
    expect(content(saved.data)).toContain("Revised ");
    await button(page,"Close file").click();
    await sync(page);
    await page.reload();
    await open(page,"Fieldwork.odt").click();
    await button(page,"Edit").click();
    await expect(page.getByText("Full editor",{exact:true})).toBeVisible({timeout:40_000});
    await button(page,"Close file").click();
    // Text in Calc's input line is not yet a cell value. None of these
    // actions should require Enter, or silently revert the current cell.
    await upload(page,"ods");
    for(const [method,value] of [["button","Inlet"],["shortcut","Cove"],["close","Harbor"]]){
      await open(page,"Fieldwork.ods").click();
      await button(page,"Edit").click();
      await expect(page.getByText("Full editor",{exact:true})).toBeVisible();
      await page.keyboard.type(value);
      await expect(page.getByText(/Editing cell/)).toBeVisible();
      if(method!=="close"){
        if(method==="button") await button(page,"Save").click();
        else await page.keyboard.press("Control+s");
        await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
      }
      await button(page,"Close file").click();
      await open(page,"Fieldwork.ods").click();
      const sheet=await bytes(page,()=>button(page,"Download original").click());
      expect(content(sheet.data)).toContain(value);
      await button(page,"Close file").click();
    }
    // A long burst must produce a recoverable draft even with another
    // cell's uncommitted text still in the input line.
    const peer=await context.newPage();
    await openSetup(peer,host.origin);
    await expect(open(peer,"Fieldwork.ods")).toBeVisible();
    await page.bringToFront();
    await create(page,"Spreadsheet","Rapid entry");
    await expect(page.getByText("Full editor",{exact:true})).toBeVisible();
    for(let i=0;i<20;i++){
      await page.keyboard.type("N"+i);
      await page.keyboard.press("Enter");
    }
    await page.keyboard.type("Next");
    await expect(page.getByText(/Editing cell/)).toBeVisible();
    await expect(open(peer,"Rapid entry.ods")).toBeVisible();
    await expect.poll(async()=>{
      await open(peer,"Rapid entry.ods").click();
      await expect(button(peer,"Close file")).toBeEnabled();
      let complete=false;
      try {
        if(await button(peer,"Download draft").waitFor({timeout:1200}).then(()=>true,()=>false)){
          const copy=await bytes(peer,()=>button(peer,"Download draft").click());
          const xml=content(copy.data);
          complete=Array.from({length:20},(_,i)=>">N"+i+"<").every(value=>xml.includes(value));
        }
      } finally {await button(peer,"Close file").click();}
      return complete;
    },{timeout:15_000}).toBe(true);
    await page.close();
    await open(peer,"Rapid entry.ods").click();
    await expect(button(peer,"Download draft")).toBeVisible();
    const recovered=await bytes(peer,()=>button(peer,"Download draft").click());
    expect(content(recovered.data)).toContain(">N19<");
    await peer.close();
    expect(files.length).toBe(4);
    expect(thirdParty).toEqual([]);
  } finally {await host.cleanup();}
});

test("installing Office during Quick edit keeps the open document and its unsaved text",async({page,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  await host.start();
  try {
    await saveData(page);
    await register(page,host.setup);
    await create(page,"Document","Shoreline survey");
    await field(page,"Paragraph 1").fill("Shoreline survey");
    await field(page,"Paragraph 2").fill("Values recorded before the full editor started.");
    await button(page,"Get Office").click();
    await button(page,"Install Office").click();
    const frame=page.frameLocator('iframe[title="Office editor"]');
    await expect(page.getByText("Writer",{exact:true})).toBeVisible({timeout:60_000});
    await expect(button(page,"Save")).toBeEnabled();
    await expect(frame.locator("canvas")).toBeFocused();
    await expect(field(page,"Paragraph 1")).toHaveCount(0);
    await page.keyboard.type("January ");
    await waitForWriterSave(page);
    await screenshot(page,"office-quick-to-writer");
    const files=await downloadParts(page,"Shoreline survey.odt");
    // Writer can put the inserted words in a separate styled span.
    expect(files["content.xml"].replace(/<[^>]*>/g,"")).toContain("January Shoreline survey");
    expect(files["content.xml"]).toContain("Values recorded before the full editor started.");
  } finally {await host.cleanup();}
});

test("an imported DOCX and a saved Quick edit file can both move into Writer after installation",async({page,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  const assets:string[]=[];
  await host.start();
  try {
    page.on("request",r=>{if(r.url().startsWith(host.origin+"/office/v1/assets/")) assets.push(r.url());});
    await saveData(page);
    await register(page,host.setup);
    await create(page,"Document","Morning tides");
    await field(page,"Paragraph 1").fill("Morning tides");
    await field(page,"Paragraph 2").fill("Saved before installation.");
    await button(page,"Save").click();
    await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await button(page,"Close file").click();
    await sync(page);
    await add(page,"Survey.docx",docx(),"application/octet-stream");
    await open(page,"Survey.docx").click();
    await button(page,"Edit").click();
    await field(page,"Paragraph 2").fill("Imported from the pier.");
    expect(assets).toHaveLength(0);
    await button(page,"Get Office").click();
    await button(page,"Install Office").click();
    const editor=page.frameLocator('iframe[title="Office editor"]').locator("canvas");
    await expect(page.getByText("Writer",{exact:true}).or(page.getByRole("alert"))).toBeVisible({timeout:60_000});
    await expect(page.getByRole("alert")).toHaveCount(0);
    await expect(button(page,"Save")).toBeEnabled();
    await expect(editor).toBeFocused();
    await page.keyboard.type("April ");
    const word=await downloadParts(page,"Survey.docx");
    const text=word["word/document.xml"].replace(/<[^>]*>/g,"");
    expect(text).toContain("April Survey notes");
    expect(text).toContain("Imported from the pier.");
    await sync(page);
    await page.reload();
    await open(page,"Morning tides.odt").click();
    await button(page,"Edit").click();
    await expect(editor).toBeFocused({timeout:40_000});
    await expect(page.getByText("Full editor",{exact:true})).toBeVisible();
    await page.keyboard.type("Spring ");
    const odt=await downloadParts(page,"Morning tides.odt");
    expect(odt["content.xml"].replace(/<[^>]*>/g,"")).toContain("Spring Morning tides");
    expect(odt["content.xml"]).toContain("Saved before installation.");
    expect(assets).toHaveLength(manifest.length);
  } finally {await host.cleanup();}
});

test("Office starts on first use, contacts the vendor directly, and respects cancellation",async({page,context,browserName})=>{
  test.skip(browserName!=="chromium","Requires WebGL in a worker");
  const host=new Instance();
  const hold=gate();
  const urls:string[]=[];
  const headers:Record<string,string>[]=[];
  const local:string[]=[];
  await host.start();
  try {
    page.on("request",r=>{if(r.url().startsWith(host.origin+"/office/v1/assets/")) local.push(r.url());});
    await context.route("https://cdn.zetaoffice.net/**",async route=>{
      urls.push(route.request().url());
      headers.push(route.request().headers());
      await hold.promise;
      await route.abort().catch(()=>{});
    });
    await register(page,host.setup);
    await upload(page,"odt");
    await sync(page);
    expect(urls).toEqual([]);
    await open(page,"Fieldwork.odt").click();
    await expect(page.getByRole("progressbar",{name:"Office download"})).toBeVisible();
    await expect.poll(()=>urls.length).toBe(manifest.length);
    expect(urls.sort()).toEqual(manifest.map(c=>"https://cdn.zetaoffice.net/zetaoffice_latest/"+c.name).sort());
    for(const h of headers){
      expect(h.cookie).toBeUndefined();
      expect(h.authorization).toBeUndefined();
      expect(h.referer).toBeUndefined();
    }
    expect(local).toEqual([]);
    await button(page,"Edit").click();
    // Open the second tab before there is a draft. It would offer to
    // recover that draft instead of the installer.
    const waiting=await context.newPage();
    await openSetup(waiting,host.origin);
    await open(waiting,"Fieldwork.odt").click();
    await expect(waiting.getByText("Waiting for Office…")).toBeVisible();
    await page.bringToFront();
    await field(page,"Paragraph 1").fill("Before cancel");
    await button(page,"Cancel Office download").click();
    hold.resolve();
    await expect(button(waiting,"Get Office")).toBeVisible();
    await waiting.close();
    await expect(button(page,"Get Office")).toBeVisible();
    await field(page,"Paragraph 2").fill("After cancel");
    const doc=await downloadParts(page,"Fieldwork.odt");
    expect(doc["content.xml"]).toContain("Before cancel");
    expect(doc["content.xml"]).toContain("After cancel");
    await page.reload();
    await open(page,"Fieldwork.odt").click();
    await expect(button(page,"Get Office")).toBeVisible();
    expect(urls).toHaveLength(manifest.length);
  } finally {hold.resolve();await host.cleanup();}
});

test("a background installation keeps the active field and offers Writer without reopening",async({page,context,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  const requested:string[]=[];
  const hold=gate();
  await host.start();
  try {
    await context.route("**/office/v1/assets/*",async route=>{
      requested.push(new URL(route.request().url()).pathname.split("/").at(-1)!);
      if(route.request().url().endsWith("/soffice.data")) await hold.promise;
      await route.continue();
    });
    await register(page,host.setup);
    await create(page,"Document","Morning log");
    await expect.poll(()=>requested.length).toBe(4);
    const title=field(page,"Paragraph 1");
    await title.fill("Survey notes");
    await expect(page.getByRole("progressbar",{name:"Office download"})).toBeVisible();
    await screenshot(page,"office-background-download");
    hold.resolve();
    await expect(button(page,"Open in Writer")).toBeEnabled({timeout:60_000});
    await expect(title).toBeFocused();
    await page.keyboard.type(" for April");
    await expect(title).toHaveValue("Survey notes for April");
    await screenshot(page,"office-ready-in-quick");
    await button(page,"Open in Writer").click();
    await expect(button(page,"Save")).toBeEnabled();
    const frame=page.frameLocator('iframe[title="Office editor"]');
    await expect(frame.locator("canvas")).toBeFocused();
    await page.keyboard.type("Final ");
    await button(page,"Save").click();
    await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await screenshot(page,"office-full-writer");
    await button(page,"Close file").click();
    await open(page,"Morning log.odt").click();
    const doc=await bytes(page,()=>button(page,"Download original").click());
    expect(content(doc.data).replace(/<[^>]*>/g,"")).toContain("Final Survey notes for April");
    await button(page,"Close file").click();
    // Replacing a single evicted component should not redownload the suite.
    const missing=manifest.find(item=>item.name==="soffice.js")!;
    await page.evaluate(async digest=>{
      await (await caches.open("drive-office-v1")).delete("/office/v1/verified/"+encodeURIComponent(digest));
    },missing.sha256);
    await page.reload();
    await open(page,"Morning log.odt").click();
    await expect.poll(()=>requested.length).toBe(5);
    expect(requested.at(-1)).toBe(missing.name);
    await button(page,"Edit").click();
    await expect(page.getByText("Writer",{exact:true})).toBeVisible({timeout:60_000});
    await expect(button(page,"Save")).toBeEnabled();
    expect(requested).toHaveLength(5);
  } finally {hold.resolve();await host.cleanup();}
});

test("a fresh browser can fetch the pinned vendor package directly and open Writer",async({browserName,page})=>{
  test.skip(process.env.DRIVE_TEST_OFFICE_CDN!=="1" || browserName!=="chromium","Opt-in download of the public Office build");
  test.setTimeout(360_000);
  const host=new Instance();
  await host.start();
  try {
    const files:PlaywrightRequest[]=[];
    const external=new Set<string>();
    page.on("request",req=>{
      const url=new URL(req.url());
      if(url.origin==="https://cdn.zetaoffice.net") files.push(req);
      else if(/^https?:$/.test(url.protocol) && url.origin!==host.origin) external.add(url.origin);
    });
    await register(page,host.setup);
    await create(page,"Document","Work log");
    const writer=page.getByText("Writer",{exact:true});
    await expect(writer.or(page.getByRole("alert"))).toBeVisible({timeout:300_000});
    await expect(page.getByRole("alert")).toHaveCount(0);
    await expect(button(page,"Save")).toBeEnabled();
    await expect(page.frameLocator('iframe[title="Office editor"]').locator("canvas")).toBeFocused();
    await page.keyboard.type("Direct entry");
    const doc=await downloadParts(page,"Work log.odt");
    expect(doc["content.xml"].replace(/<[^>]*>/g,"")).toContain("Direct entry");
    await expectOfficeDownload(files);
    expect([...external]).toEqual([]);
  } finally {await host.cleanup();}
});

test("two simultaneous Office tabs install once and switch live edits into Calc and Impress",async({page,context,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  const requested:string[]=[];
  const hold=gate();
  await host.start();
  try {
    await context.route("**/office/v1/assets/*",async route=>{
      requested.push(new URL(route.request().url()).pathname.split("/").at(-1)!);
      if(route.request().url().endsWith("/soffice.wasm")) await hold.promise;
      await route.continue();
    });
    await register(page,host.setup);
    await create(page,"Spreadsheet","Conditions");
    await field(page,"A1").fill("Morning");
    await expect.poll(()=>requested.length).toBe(4);
    const deck=await context.newPage();
    await openSetup(deck,host.origin);
    await create(deck,"Presentation","April briefing");
    await field(deck,"Text 1").fill("North shore in April");
    await expect(deck.getByText("Waiting for Office…")).toBeVisible();
    hold.resolve();
    await expect(button(page,"Open in Calc")).toBeVisible({timeout:60_000});
    await expect(button(deck,"Open in Impress")).toBeVisible({timeout:60_000});
    expect(requested.sort()).toEqual(manifest.map(item=>item.name).sort());
    await button(deck,"Open in Impress").click();
    await expect(button(deck,"Save")).toBeEnabled();
    await expect(deck.frameLocator('iframe[title="Office editor"]').locator("canvas")).toBeFocused();
    await screenshot(deck,"office-initial-impress");
    // Click the first slide thumbnail. Enter inserts a slide in the slide pane.
    await deck.frameLocator('iframe[title="Office editor"]').locator("canvas").click({position:{x:96,y:188}});
    await deck.keyboard.press("Enter");
    await button(deck,"Save").click();
    await expect(deck.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await screenshot(deck,"office-full-impress");
    await button(deck,"Close file").click();
    await open(deck,"April briefing.odp").click();
    const saved=await bytes(deck,()=>button(deck,"Download original").click());
    expect(content(saved.data)).toContain("North shore in April");
    expect(content(saved.data).match(/<draw:page\s/g)).toHaveLength(2);
    await deck.close();
    await page.bringToFront();
    await button(page,"Open in Calc").click();
    await expect(button(page,"Save")).toBeEnabled();
    await expect(page.frameLocator('iframe[title="Office editor"]').locator("canvas")).toBeFocused();
    // Start the formula immediately after navigation. If the arrow is
    // applied late, Calc writes "=123+4B1" into A1, losing its old value.
    await page.keyboard.press("ArrowRight");
    await page.keyboard.type("=123+4");
    await button(page,"Save").click();
    await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await screenshot(page,"office-full-calc");
    await button(page,"Close file").click();
    await open(page,"Conditions.ods").click();
    const sheet=await bytes(page,()=>button(page,"Download original").click());
    expect(content(sheet.data)).toContain("Morning");
    expect(content(sheet.data)).toContain('office:value="127"');
    expect(content(sheet.data)).toContain('table:formula="of:=123+4"');
    expect(requested).toHaveLength(4);
  } finally {hold.resolve();await host.cleanup();}
});

test("a browser without isolation gets an explanation and still edits locally",async({page,drive})=>{
  await register(page,drive.setup);
  await page.evaluate(()=>Object.defineProperty(window,"crossOriginIsolated",{value:false}));
  await create(page,"Document","Isolated");
  await expect(page.getByText(/Full Office needs an isolated browser tab/)).toBeVisible();
  await expect(page.locator("iframe")).toHaveCount(0);
  await field(page,"Paragraph 1").fill("Lightweight");
  const doc=await downloadParts(page,"Isolated.odt");
  expect(doc["content.xml"]).toContain("Lightweight");
});

test("retry after a failed Office download opens the edited file without losing new text",async({page,context,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  const hold=gate();
  const interrupt=gate();
  const requests:string[]=[];
  let tries=0;
  await host.start();
  try {
    page.on("request",r=>{
      if(r.url().startsWith(host.origin+"/office/v1/assets/")) requests.push(new URL(r.url()).pathname);
    });
    await context.route("**/office/v1/assets/soffice.wasm",async route=>{
      if(++tries===1){await interrupt.promise;return route.abort();}
      await hold.promise;
      await route.continue();
    });
    await register(page,host.setup);
    await create(page,"Document","Roadmap");
    const kept=manifest.filter(v=>v.name!=="soffice.wasm").reduce((n,v)=>n+v.size,0);
    const progress=page.getByRole("progressbar",{name:"Office download"});
    await expect(progress).toHaveJSProperty("value",kept,{timeout:30_000});
    await field(page,"Paragraph 1").fill("First draft");
    interrupt.resolve();
    await button(page,"Retry Office").click();
    await expect.poll(()=>tries).toBe(2);
    await expect(progress).toHaveJSProperty("value",kept);
    expect(requests.filter(path=>!path.endsWith("/soffice.wasm"))).toHaveLength(3);
    await field(page,"Paragraph 2").fill("Typed during retry");
    hold.resolve();
    await expect(page.getByText("Writer",{exact:true})).toBeVisible({timeout:60_000});
    await expect(button(page,"Save")).toBeEnabled();
    await page.keyboard.type("Final ");
    const parts=await downloadParts(page,"Roadmap.odt");
    const body=parts["content.xml"].replace(/<[^>]*>/g,"");
    expect(body).toContain("Final First draft");
    expect(body).toContain("Typed during retry");
    expect(requests).toHaveLength(5);
  } finally {interrupt.resolve();hold.resolve();await host.cleanup();}
});

test("a collaborative document started before installation opens as an independent file in Writer",async({page,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  test.setTimeout(120_000);
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  await host.start();
  try {
    const requested:string[]=[];
    page.on("request",req=>{if(req.url().includes("/office/v1/assets/")) requested.push(req.url());});
    await register(page,host.setup);
    await button(page,"New document").click();
    await field(page,"Document name").fill("Coastal walk");
    await button(page,"Create document").click();
    const editor=page.getByRole("textbox",{name:"Document text"});
    const original="Walk north along the coast.";
    await editor.fill(original);
    expect(requested).toHaveLength(0);
    await button(page,"Writer copy").click();
    await expect(field(page,"Name")).toHaveValue("Coastal walk");
    await screenshot(page,"office-writer-copy");
    await button(page,"Create copy and edit").click();
    await expect(page.getByText("Writer",{exact:true})).toBeVisible({timeout:60_000});
    const frame=page.frameLocator('iframe[title="Office editor"]');
    await expect(frame.locator("canvas")).toBeFocused();
    await page.keyboard.type("Day 1. ");
    await waitForWriterSave(page);
    const docs=await downloadParts(page,"Coastal walk.odt");
    expect(docs["content.xml"].replace(/<[^>]*>/g,"")).toContain("Day 1. "+original);
    expect(requested).toHaveLength(manifest.length);
    await open(page,"Coastal walk").click();
    await expect(editor).toHaveText(original);
  } finally {await host.cleanup();}
});

test("switching from New document to Office keeps the chosen name and folder",async({page,drive})=>{
  await register(page,drive.setup);
  await newFolder(page,"Fieldwork");
  await open(page,"Fieldwork").click();
  await button(page,"New document").click();
  await field(page,"Document name").fill("Wildlife survey");
  await button(page,"create an Office file instead").click();
  await expect(field(page,"Name")).toHaveValue("Wildlife survey");
  await expect(page.getByRole("dialog",{name:"New Office file"})).toContainText("Fieldwork");
  await button(page,"Create and edit").click();
  await expect(field(page,"Paragraph 1")).toBeEditable();
  await button(page,"Close file").click();
  await expect(open(page,"Wildlife survey.odt")).toBeVisible();
  await expect(open(page,"Wildlife survey")).toHaveCount(0);
});

test("Writer recovers a lost open reply from cache before allowing input",async({page,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror||browserName!=="chromium","Requires the verified Office package and worker WebGL");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  await host.start();
  try {
    const requests:string[]=[];
    page.on("request",r=>{
      const path=new URL(r.url()).pathname;
      if(path.startsWith("/office/v1/assets/")) requests.push(path);
    });
    await register(page,host.setup);
    await upload(page,"odt");
    await open(page,"Fieldwork.odt").click();
    await expect(page.locator("dialog[open] canvas")).toBeVisible({timeout:60_000});
    const downloads=[...requests];
    expect(downloads.length).toBeGreaterThan(0);
    const state=await page.evaluateHandle(()=>{
      const probe={opens:0,activations:0,dropped:false};
      const send=MessagePort.prototype.postMessage;
      MessagePort.prototype.postMessage=new Proxy(send,{
        apply(target,port,args){
          const {op,id}=args[0]??{};
          if(op==="activate") probe.activations++;
          if(op==="open" && ++probe.opens===1){
            const receive=port.onmessage;
            port.onmessage=(event:MessageEvent)=>{
              if(event.data?.id!==id) return receive.call(port,event);
              probe.dropped=true;
              port.onmessage=receive;
            };
          }
          return Reflect.apply(target,port,args);
        },
      });
      return probe;
    });
    await button(page,"Edit").click();
    const canvas=page.frameLocator('iframe[title="Office editor"]').locator("canvas");
    await expect.poll(()=>state.evaluate(s=>s.dropped)).toBe(true);
    await expect(canvas).toHaveJSProperty("inert",true);
    await expect(button(page,"Save")).toBeEnabled({timeout:40_000});
    await expect(canvas).toBeFocused();
    expect(await state.jsonValue()).toEqual({opens:2,activations:1,dropped:true});
    expect(requests).toEqual(downloads);
    await page.keyboard.type("After recovery ");
    await waitForWriterSave(page);
    const saved=await downloadParts(page,"Fieldwork.odt");
    expect(saved["content.xml"]).toContain("After recovery ");
  } finally {await host.cleanup();}
});

test("late download progress cannot hide Retry Office or interrupt Quick edit",async({drive,page,browserName})=>{
  test.skip(browserName!=="chromium","Requires WebGL in a worker");
  await page.route("**/office/v1/mode",route=>route.fulfill({body:"local"}));
  await register(page,drive.setup);
  // The mirror serves assets in parallel. A sibling stream can have a
  // decoded chunk queued when the first request fails and aborts the rest.
  const flush=await page.evaluateHandle(()=>{
    const original=window.fetch.bind(window);
    let deliver:()=>void;
    window.fetch=async(input,init)=>{
      const url=new URL(input instanceof Request?input.url:input,location.href);
      if(!url.pathname.startsWith("/office/v1/assets/")) return original(input,init);
      if(url.pathname.endsWith("soffice.data")){
        return new Response(new ReadableStream({start(controller){
          deliver=()=>{
            if(!init?.signal?.aborted) throw Error("Expected a canceled download");
            controller.enqueue(new Uint8Array(1024*1024));
            controller.close();
          };
        }}));
      }
      return new Response(null,{status:503});
    };
    return ()=>{window.fetch=original;deliver();};
  });
  await create(page,"Document","Late progress");
  await expect(button(page,"Retry Office")).toBeVisible();
  await flush.evaluate(deliver=>deliver());
  await field(page,"Paragraph 1").fill("Still editing");
  await expect(button(page,"Retry Office")).toBeVisible();
  await expect(page.getByRole("progressbar",{name:"Office download"})).toHaveCount(0);
  await expect(field(page,"Paragraph 1")).toHaveValue("Still editing");
});

test("reopening a saved presentation reads the new version before the folder refresh finishes",async({page,drive})=>{
  await register(page,drive.setup);
  await create(page,"Presentation","Routes");
  await expect(page.locator('[aria-label="Open Routes.odp"]')).toBeAttached();
  const resume=await holdListings(page);
  try {
    await field(page,"Text 1").fill("Follow the river");
    await button(page,"Save").click();
    await expect(page.getByText(/^(Saved locally|Saved)$/)).toBeVisible();
    await expect(page.locator("html")).toHaveAttribute("data-listing","waiting");
    await button(page,"Close file").click();
    await open(page,"Routes.odp").click();
    await expect(page.getByText("Follow the river",{exact:true})).toBeVisible();
    const saved=await bytes(page,()=>button(page,"Download original").click());
    expect(content(saved.data)).toContain("Follow the river");
  } finally {await resume();}
});

test("Office progress keeps completed files when a network change restarts one download",async({page,context,browserName})=>{
  test.skip(browserName!=="chromium","Requires WebGL in a worker");
  const host=new Instance();
  const hold=gate();
  const complete=manifest.find(part=>part.name==="soffice.data.js.metadata")!;
  const headers={"Access-Control-Allow-Origin":"*","Cross-Origin-Resource-Policy":"cross-origin"};
  let attempts=0;
  await host.start();
  try {
    await interruptOfficeBody(context,true);
    await context.route("https://cdn.zetaoffice.net/**",async route=>{
      const url=route.request().url();
      if(url.endsWith("/"+complete.name)) return route.fulfill({headers,body:Buffer.alloc(complete.size)});
      if(url.endsWith("/soffice.data") && ++attempts===1) return route.fulfill({status:202,headers});
      await hold.promise;
      await route.abort().catch(()=>{});
    });
    await register(page,host.setup);
    await create(page,"Document","Trip log");
    const progress=page.getByRole("progressbar",{name:"Office download"});
    await expect(progress).toHaveJSProperty("value",complete.size+1024*1024);
    await field(page,"Paragraph 1").fill("Keep this text");
    const installer=page.frameLocator('iframe[title="Office installation"]');
    await installer.locator("html").evaluate(()=>window.dispatchEvent(new Event("drop-office-body")));
    await expect.poll(()=>attempts).toBe(2);
    await expect(progress).toHaveJSProperty("value",complete.size);
    await button(page,"Cancel Office download").click();
    await expect(progress).toHaveCount(0);
    await expect(field(page,"Paragraph 1")).toHaveValue("Keep this text");
    expect(await page.evaluate(async()=>(await (await caches.open("drive-office-v1")).keys()).length)).toBe(0);
  } finally {hold.resolve();await host.cleanup();}
});

test("removing a partial Office download keeps the draft and stops automatic downloads in other tabs",async({page,context,browserName})=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires a verified local Office mirror and WebGL in a worker");
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  const interrupt=gate();
  const pending=gate();
  const complete=manifest.find(part=>part.name==="soffice.js")!;
  const stored=()=>page.evaluate(async()=>(await (await caches.open("drive-office-v1")).keys()).length);
  await host.start();
  try {
    await context.route("**/office/v1/assets/*",async route=>{
      if(route.request().frame().page()===page){
        if(route.request().url().endsWith("/"+complete.name)) return route.continue();
        await interrupt.promise;
      } else await pending.promise;
      await route.abort().catch(()=>{});
    });
    await register(page,host.setup);
    await upload(page,"odt");
    await sync(page);
    await create(page,"Document","Weather");
    await expect(page.getByRole("progressbar",{name:"Office download"})).toHaveJSProperty("value",complete.size);
    await field(page,"Paragraph 1").fill("Wind from the west");
    interrupt.resolve();
    await expect(button(page,"Retry Office")).toBeVisible();
    expect(await stored()).toBe(1);
    await button(page,"File options").click();
    await button(page,"Office settings").click();
    await expect(page.getByText("This browser has 1 of 4 Office files")).toBeVisible();
    const next=await context.newPage();
    await openSetup(next,host.origin);
    await open(next,"Fieldwork.odt").click();
    await expect(next.getByRole("progressbar",{name:"Office download"})).toHaveJSProperty("value",complete.size);
    await page.bringToFront();
    await button(page,"Remove partial download").click();
    await expect(button(page,"Get Office")).toBeVisible();
    await expect(button(next,"Get Office")).toBeVisible();
    await button(next,"Get Office").click();
    await expect(button(next,"Install Office")).toBeEnabled();
    await expect(button(next,"Remove partial download")).toHaveCount(0);
    await next.close();
    expect(await stored()).toBe(0);
    await expect(field(page,"Paragraph 1")).toHaveValue("Wind from the west");
    await button(page,"Get Office").click();
    const automatic=page.getByRole("checkbox",{name:/Download automatically/});
    await expect(automatic).toBeVisible();
    await expect(automatic).not.toBeChecked();
    await expect(button(page,"Remove partial download")).toHaveCount(0);
  } finally {interrupt.resolve();pending.resolve();await host.cleanup();}
});
