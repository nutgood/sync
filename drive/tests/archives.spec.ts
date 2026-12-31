import { readFileSync } from "node:fs";
import { strToU8, zipSync, type Zippable } from "fflate";
import { expect, openLink, register, test } from "./fixtures";
import { add, button, bytes, createLink, dialog, field, open, screenshot, sync } from "./actions";
import { observe } from "./preview-reads";
import { writeDocument } from "./pdf-fixture";
import { openArchive } from "../src/reader/zip";

const pack=(files:Zippable)=>Buffer.from(zipSync(files));
const text="# Field recordings\n\nRecorded during the **winter survey** at low tide.\n";
const tiny=Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=","base64");

test("browse, search and extract individual entries by range, including in a guest tab",async({drive,page,browser})=>{
  const name="Winter survey.zip";
  const payload=pack({
    "Field notes/Summary.md":strToU8(text),
    "Field notes/Stations.csv":strToU8("Name,Depth\nLagoon,3.1\nSand bar,2.6\n"),
    "Charts/Temperatures.json":strToU8('{"water": 9.1}'),
    "Photographs/Coast.png":tiny,
    "Measurements.tsv":strToU8("name\tdepth\ntide\t3\n"),
    "Read me.txt":strToU8("Start with the summary."),
    "Soundings.bin":[new Uint8Array(12*1024*1024),{level:0}],
    "Sample list.csv":strToU8("id,sample\n1,A\n"),
    "Timeline.md":strToU8("Dec 24"),
  });
  await observe(page);
  await register(page,drive.setup);
  await add(page,name,payload,"application/zip");
  await sync(page);
  await open(page,name).click();
  await expect(open(page,"Field notes")).toBeVisible();
  await screenshot(page,"zip-reader");
  await open(page,"Field notes").click();
  await open(page,"Summary.md").click();
  await expect(dialog(page).getByRole("heading",{name:"Field recordings"})).toBeVisible();
  const reads=await page.evaluate(()=>window.requestedRanges);
  expect(reads).not.toContain(null);
  const requested=reads.reduce((s,r)=>s+r![1]-r![0],0);
  expect(requested).toBeGreaterThan(0);
  expect(requested).toBeLessThan(128*1024);
  console.log(JSON.stringify({archive:payload.length,requested}));
  const file=await bytes(page,()=>button(page,"Download Field notes/Summary.md").click());
  expect(file.name).toBe("Summary.md");
  expect(file.data.toString()).toBe(text);
  await button(page,"Back to archive").click();
  await button(page,"Parent folder").click();
  await field(page,"Search archive").fill("stations");
  await open(page,"Field notes/Stations.csv").click();
  await expect(dialog(page).getByText("Lagoon")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog(page)).toHaveCount(0);
  const link=await createLink(page,name);
  const guest=await browser.newPage({viewport:{width:390,height:780}});
  try{
    await openLink(guest,link);
    await open(guest,"Charts").click();
    await open(guest,"Temperatures.json").click();
    await expect(guest.getByRole("button",{name:"Formatted"})).toBeVisible();
    expect(await guest.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  }finally{await guest.close();}
});

test("embedded iWork PDFs have page controls and CBZ orders images numerically",async({page,drive},info)=>{
  await register(page,drive.setup);
  const pdf=info.outputPath("preview.pdf");
  writeDocument(pdf,64);
  await add(page,"Guide.pages",pack({"QuickLook/Preview.pdf":readFileSync(pdf)}),"application/vnd.apple.pages");
  await open(page,"Guide.pages").click();
  await expect(dialog(page).locator('canvas[aria-label="Page 1"]')).toBeVisible();
  await button(page,"Next page").click();
  await expect(dialog(page).locator('canvas[aria-label="Page 2"]')).toBeVisible();
  await button(page,"Show selectable text").click();
  await expect(page.getByRole("article")).toContainText("Recording observations");
  await page.keyboard.press("Escape");
  await add(page,"Sketches.cbz",pack({"10.png":tiny,"2.png":tiny,"__MACOSX/._2.png":tiny}),"application/vnd.comicbook+zip");
  await open(page,"Sketches.cbz").click();
  await expect(dialog(page).getByRole("img",{name:"2.png"})).toBeVisible();
  await button(page,"Next image").click();
  await expect(dialog(page).getByRole("img",{name:"10.png"})).toBeVisible();
  await expect(button(page,"Next image")).toBeDisabled();
});

test("the browser reports a damaged file and a password-protected member without downloading either",async({drive,page})=>{
  await register(page,drive.setup);
  const payload=pack({"broken.txt":strToU8("Text"),"private.txt":strToU8("Other")});
  const first=payload.readUInt32LE(payload.length-6);
  payload[first+16]^=1;
  payload[first+46+"broken.txt".length+8]|=1;
  await add(page,"Bundle.zip",payload,"application/zip");
  await open(page,"Bundle.zip").click();
  await open(page,"broken.txt").click();
  await expect(dialog(page)).toContainText("could not be verified");
  await button(page,"Back to archive").click();
  await open(page,"private.txt").click();
  await expect(dialog(page)).toContainText("requires an archive password");
  await expect(button(page,"Download private.txt")).toHaveCount(0);
});

test("directory bounds and ZIP64 offsets are checked before any extraction",async()=>{
  const {signal}=new AbortController();
  const read=(b:Buffer)=>openArchive(b.length,async(s,e)=>new Blob([new Uint8Array(b.subarray(s,e))]),signal);
  await expect(read(pack({"../file.txt":strToU8("x")}))).rejects.toThrow("can’t read");
  const ordinary=pack({"a.txt":[new Uint8Array(128*1024),{level:0}]});
  const start=ordinary.readUInt32LE(ordinary.length-6);
  const directory=Buffer.from(ordinary.subarray(start,-22));
  const entry=Buffer.from(ordinary.subarray(0,start));
  const end=Buffer.from(ordinary.subarray(-22));
  const extra=Buffer.alloc(12);
  extra.writeUInt16LE(1);extra.writeUInt16LE(8,2);
  directory.writeUInt16LE(12,30);
  directory.writeUInt32LE(0xffffffff,42);
  const records=Buffer.alloc(76);
  records.writeUInt32LE(0x06064b50);
  records.writeBigUInt64LE(44n,4);
  records.writeBigUInt64LE(1n,24);
  records.writeBigUInt64LE(1n,32);
  records.writeBigUInt64LE(BigInt(directory.length+12),40);
  records.writeBigUInt64LE(BigInt(start),48);
  records.writeUInt32LE(0x07064b50,56);
  records.writeBigUInt64LE(BigInt(start+directory.length+12),64);
  records.writeUInt32LE(1,72);
  end.fill(255,8,20);
  const book=Buffer.concat([entry,directory,extra,records,end]);
  expect((await read(book)).members.get("a.txt")?.offset).toBe(0);
  // Put the ZIP64 locator across the initial read boundary, then put the
  // entire end record outside it with the longest legal ZIP comment.
  for(const length of [16*1024-22-7,0xffff]){
    const commented=Buffer.concat([book,Buffer.alloc(length)]);
    commented.writeUInt16LE(length,book.length-2);
    const ranges:number[][]=[];
    const archive=await openArchive(commented.length,async(s,e)=>{
      ranges.push([s,e]);
      return new Blob([new Uint8Array(commented.subarray(s,e))]);
    },signal);
    expect(archive.members.get("a.txt")?.size).toBe(128*1024);
    expect(ranges.length).toBeGreaterThan(1);
    for(let i=1;i<ranges.length;i++)expect(ranges[i][1]).toBe(ranges[i-1][0]);
  }
  book.writeBigUInt64LE(1n<<48n,book.length-22-76+40);
  await expect(read(book)).rejects.toThrow("too large");
});

test("opening a large ZIP with a small directory stays within budget after two short reads",async()=>{
  const data=pack({"chapter.txt":strToU8(text),"unused.bin":[new Uint8Array(512*1024),{level:0}]});
  const ranges:number[][]=[];
  const archive=await openArchive(data.length,async(s,e)=>{
    ranges.push([s,e]);
    const stop=ranges.length<=2?s+1:e;
    return new Blob([new Uint8Array(data.subarray(s,stop))]);
  },new AbortController().signal);
  expect(archive.members.get("chapter.txt")?.size).toBe(strToU8(text).length);
  expect(ranges).toEqual([ranges[0],ranges[0],ranges[0]]);
  expect(ranges[0][1]).toBe(data.length);
  expect(ranges.reduce((sum,[s,e])=>sum+e-s,0)).toBeLessThan(128*1024);
});

test("a large ZIP directory reads only the bytes missing from the first range",async()=>{
  const files:Zippable={"data.bin":[new Uint8Array(128*1024),{level:0}]};
  for(let i=0;i<400;i++)files[`logs/record-${i}.txt`]=new Uint8Array(0);
  const data=pack(files);
  const directory=data.readUInt32LE(data.length-6);
  const ranges:number[][]=[];
  const archive=await openArchive(data.length,async(s,e)=>{
    ranges.push([s,e]);
    return new Blob([new Uint8Array(data.subarray(s,e))]);
  },new AbortController().signal);
  expect(archive.members.size).toBe(401);
  expect(ranges).toHaveLength(2);
  expect(ranges[0][1]).toBe(data.length);
  expect(ranges[1]).toEqual([directory,ranges[0][0]]);
});
