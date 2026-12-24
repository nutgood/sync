import { strToU8, zipSync, type Zippable } from "fflate";
import { expect, register, test } from "./fixtures";
import { add, button, dialog, field, open, screenshot } from "./actions";
import { observe } from "./preview-reads";

const xhtml=(body:string)=>strToU8('<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE html><html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Field notes</title></head><body>'+body+'</body></html>');
function book(nav=true){
  const data:Zippable={
    mimetype:[strToU8("application/epub+zip"),{level:0}],
    "META-INF/container.xml":strToU8('<container><rootfiles><rootfile full-path="EPUB/package.opf" media-type="application/oebps-package+xml"/></rootfiles></container>'),
    "EPUB/package.opf":strToU8('<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata>'+
      '<dc:title>Notes from the north shore</dc:title><dc:creator>Field journal</dc:creator></metadata>'+
      '<manifest><item id="index" href="contents.xhtml" properties="nav" media-type="application/xhtml+xml"/>'+
      '<item id="a" href="chapters/A%20view.xhtml" media-type="application/xhtml+xml"/>'+
      '<item id="w" href="chapters/Winter.xhtml" media-type="application/xhtml+xml"/>'+
      '<item id="p" href="media/picture.png" media-type="image/png"/></manifest>'+
      '<spine><itemref idref="w"/><itemref idref="a"/></spine></package>'),
    "EPUB/chapters/Winter.xhtml":xhtml('<h1>Before the tide turns</h1>'+
      '<p>At six the water was still out. A line of small, dark stones marked the edge of the bay, and beyond them the sand shone like wet glass. We left our boots on the steps.</p>'+
      '<p>“Listen,” said Ada. I could hear the wind in the grass and, underneath it, the thin rattle of shells being carried back to sea.</p>'+
      '<blockquote><p>The first rule of this beach was to keep an eye on the path home.</p></blockquote>'+
      '<p>By the time we reached the <em>old pier</em>, the first pool was full. We opened the notebook at yesterday&rsquo;s sketch and marked the waterline in blue.</p>'+
      '<p><a href="A%20view.xhtml#ridge">The view from the ridge</a></p>'),
    "EPUB/chapters/A view.xhtml":xhtml('<h2 id="ridge">The view from the ridge</h2>'+
      '<p>The bay disappeared behind us.</p><img alt="Station map" src="../media/picture.png"/>'+
      '<img src="https://outside.invalid/photo" alt="Remote picture"/><script src="https://outside.invalid/reader.js">external script</script>'+
      '<p><a href="//outside.invalid/page">Outside the book</a></p>'),
    "EPUB/media/picture.png":Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=","base64"),
    "EPUB/media/unused.dat":[new Uint8Array(nav?2*1024*1024:100),{level:0}],
  };
  if(nav)data["EPUB/contents.xhtml"]=xhtml('<nav epub:type="toc"><ol><li><a href="chapters/Winter.xhtml">At low tide</a></li><li><a href="chapters/A%20view.xhtml">The ridge</a></li></ol></nav>');
  return Buffer.from(zipSync(data));
}

test("EPUB follows the spine, renders selected chapters and local images without loading remote resources",async({drive,page})=>{
  await observe(page);
  const requests:string[]=[];
  await page.route(/outside\.invalid/,r=>{requests.push(r.request().url());return r.abort();});
  await register(page,drive.setup);
  const name="Winter walks.epub";
  await add(page,name,book(),"application/epub+zip");
  await open(page,name).click();
  const reader=page.getByRole("article",{name:"Book reader"});
  const chapter=field(page,"Chapter");
  await expect(reader.getByRole("heading")).toHaveText("Before the tide turns");
  await expect(chapter.locator("option:checked")).toHaveText("1 · At low tide");
  await button(page,"Paper background").click();
  await expect(reader).toHaveCSS("background-color","rgb(251, 243, 228)");
  await screenshot(page,"epub-reader");
  await button(page,"Larger text").click();
  await expect(reader).toHaveCSS("font-size","21px");
  await button(page,"The view from the ridge").click();
  await expect(chapter.locator("option:checked")).toHaveText("2 · The ridge");
  await expect(reader.getByRole("heading")).toHaveText("The view from the ridge");
  await expect(reader.getByRole("img",{name:"Station map"})).toHaveAttribute("src",/^blob:/);
  await expect(reader.getByRole("img")).toHaveCount(1);
  await expect(reader).not.toContainText("external script");
  await expect(reader.getByRole("link")).toHaveCount(0);
  await expect(button(page,"Next chapter")).toBeDisabled();
  expect(requests).toHaveLength(0);
  const reads=await page.evaluate(()=>window.requestedRanges);
  expect(reads).not.toContain(null);
  expect(reads.reduce((s,r)=>s+r![1]-r![0],0)).toBeLessThan(128*1024);
  await button(page,"Previous chapter").click();
  await page.setViewportSize({width:390,height:780});
  await expect(reader.getByRole("heading")).toHaveText("Before the tide turns");
  expect(await dialog(page).evaluate(el=>el.scrollWidth<=el.clientWidth)).toBe(true);
  await screenshot(page,"epub-mobile");
  await chapter.selectOption({index:1});
  await expect(reader.getByRole("heading")).toHaveText("The view from the ridge");
});

test("EPUB remains readable when the optional table of contents is missing",async({drive,page})=>{
  await register(page,drive.setup);
  await add(page,"Book.epub",book(false),"application/octet-stream");
  await open(page,"Book.epub").click();
  await expect(field(page,"Chapter").locator("option:checked")).toHaveText("1 · Winter");
  await button(page,"Next chapter").click();
  await expect(page.getByRole("article").getByRole("heading")).toHaveText("The view from the ridge");
});
