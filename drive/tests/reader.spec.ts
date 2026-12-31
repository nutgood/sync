import { expect, openLink, register, test } from "./fixtures";
import { action, add, button, bytes, choose, createLink, dialog, field, open, screenshot, sync } from "./actions";
import { formattedJson, language, parts } from "../src/reader/text";

const note=[
  "# Field notebook",
  "",
  "## Day 2 · North shore",
  "",
  "Walk the **upper strand** at low tide. Mark the outer edge of the eelgrass before the return crossing.",
  "",
  "> Meet at the west pier at 08:30. Bring the blue survey kit.",
  "",
  "| Station | Depth | Visibility |",
  "| :--- | ---: | ---: |",
  "| Outer reef | 7.4 m | 5.1 m |",
  "| Sand bar | 2.6 m | 2.2 m |",
  "",
  "## Checklist",
  "",
  "- [x] Calibrate the meter",
  "- [ ] Photograph the transects",
  "",
].join("\n");

test("read, search and edit a Markdown notebook without changing its encoding",async({drive,page})=>{
  await register(page,drive.setup);
  const name="North shore.md";
  const original="\ufeff"+note.replaceAll("\n","\r\n");
  await add(page,name,original,"text/markdown");
  await open(page,name).click();
  const reader=page.getByRole("article",{name:"Markdown preview"});
  await expect(reader.getByRole("heading",{name:"Field notebook"})).toBeVisible();
  await expect(reader.getByRole("cell",{name:"7.4 m"})).toBeVisible();
  await expect(reader.getByRole("checkbox")).toHaveCount(2);
  await expect(reader.getByRole("checkbox").first()).toBeChecked();
  await screenshot(page,"markdown-reader");
  await field(page,"Jump to heading").selectOption("2");
  await button(page,"Source").click();
  expect(await dialog(page).locator("pre").textContent()).toBe(note);
  await field(page,"Find in file").fill("meter");
  await expect(dialog(page).locator("mark")).toHaveText("meter");
  await button(page,"Edit").click();
  const input=field(page,"Contents");
  await button(page,"Split").click();
  await input.evaluate((el:HTMLTextAreaElement)=>{
    const i=el.value.indexOf("eelgrass");
    el.setSelectionRange(i,i+8);
  });
  await button(page,"Bold").click();
  await expect(reader.locator("strong").last()).toHaveText("eelgrass");
  await screenshot(page,"markdown-edit");
  await button(page,"Save version").click();
  await expect(dialog(page)).toHaveCount(0);
  await sync(page);
  const file=await bytes(page,()=>action(page,name,"Download"));
  expect(file.data.equals(Buffer.from(original.replace("eelgrass","**eelgrass**")))).toBe(true);
  await page.setViewportSize({width:390,height:780});
  await open(page,name).click();
  await expect(reader.locator("strong").last()).toHaveText("eelgrass");
  await expect(dialog(page)).toBeVisible();
  expect(await dialog(page).evaluate(el=>el.scrollWidth<=el.clientWidth)).toBe(true);
  await screenshot(page,"markdown-mobile");
  await button(page,"Edit").click();
  await button(page,"Preview").click();
  await expect(reader.getByRole("heading",{name:"Field notebook"})).toBeVisible();
  await button(page,"Write").click();
  await expect(input).toHaveValue(note.replace("eelgrass","**eelgrass**"));
  await input.fill("\nsecond\nthird");
  await input.evaluate((el:HTMLTextAreaElement)=>el.setSelectionRange(0,0));
  await button(page,"Heading").click();
  await expect(input).toHaveValue("## \nsecond\nthird");
  await input.evaluate((el:HTMLTextAreaElement)=>el.setSelectionRange(4,11));
  await button(page,"Quote").click();
  await expect(input).toHaveValue("## \n> second\nthird");
});

test("Markdown keeps the source readable and retries an interrupted preview",async({drive,page})=>{
  await register(page,drive.setup);
  const name="Notebook.md";
  await add(page,name,note,"text/markdown");
  await sync(page);
  // Interrupt both initial attempts and the first manual attempt. Only
  // Markdown is affected. Delay the real worker's final startup message
  // beyond the parse budget to exercise the two independent timers.
  await page.evaluate(()=>{
    let failures=3;
    const NativeWorker=window.Worker;
    window.Worker=class extends NativeWorker {
      constructor(...args:ConstructorParameters<typeof Worker>) {
        const markdown=String(args[0]).includes("markdown.worker-");
        if(markdown && failures>0) {
          failures--;
          throw new DOMException("Preview could not load","NetworkError");
        }
        super(...args);
        if(markdown) {
          this.addEventListener("message",event=>{
            event.stopImmediatePropagation();
            setTimeout(()=>this.dispatchEvent(new MessageEvent("message",{data:event.data})),3900);
          },{once:true});
        }
      }
    };
  });
  await open(page,name).click();
  const retry=button(page,"Retry preview");
  await expect(retry).toBeVisible();
  await expect(dialog(page).locator("pre")).toHaveText(note);
  await screenshot(page,"markdown-retry");
  await retry.click();
  const reader=page.getByRole("article",{name:"Markdown preview"});
  await expect(reader.getByRole("heading",{name:"Field notebook"})).toBeVisible();
  await expect(retry).toHaveCount(0);
  await screenshot(page,"markdown-recovered");
  await button(page,"Source").click();
  expect(await dialog(page).locator("pre").textContent()).toBe(note);
});

test("Markdown is inert on a shared link and HTML remains source text",async({drive,page,browser})=>{
  await register(page,drive.setup);
  const name="Read me.md";
  const sample=[
    "# Station notes",
    "![Photo](https://pictures.invalid/remote.png)",
    '<img src="https://pictures.invalid/image.png">',
    "<b>Displayed literally</b>",
    "[Remote](https://reference.invalid/photo)",
    "[Relative](other.md)",
    "[Local](file:///local.txt)",
    "~~~sh\necho test\n~~~",
  ].join("\n\n");
  await button(page,"More upload options").click();
  await choose(page,"New Markdown file");
  await field(page,"Name").fill(name);
  await field(page,"Contents").fill(sample);
  await button(page,"Create file").click();
  await expect(open(page,name)).toBeVisible();
  await sync(page);
  const link=await createLink(page,name);
  const guest=await browser.newPage();
  const calls:string[]=[];
  await guest.route(/\.invalid\//,r=>{calls.push(r.request().url());return r.abort();});
  try{
    await openLink(guest,link);
    const reader=guest.getByRole("article",{name:"Markdown preview"});
    await expect(reader).toContainText("Displayed literally");
    await expect(reader.locator("img,b,iframe,object")).toHaveCount(0);
    await expect(reader.getByRole("link")).toHaveCount(1);
    await expect(reader.getByRole("link")).toHaveAttribute("rel",/noreferrer/);
    await expect(reader.getByRole("button",{name:"Copy code"})).toBeVisible();
    await expect(button(guest,"Edit")).toHaveCount(0);
    expect(calls).toEqual([]);
  }finally{await guest.close();}
});

test("JSON preserves big integers, exponent text and duplicate keys while formatting",async({drive,page})=>{
  await register(page,drive.setup);
  const name="Stations.json";
  const raw=String.raw`{"area":"North shore","station":9007199254740993,"depth":7.401e+01,"depth":2.60,"note":"one { text } \" quote","markers":["a","b","aa"],"readings":[],"checked":true}`;
  await add(page,name,raw,"application/json");
  await open(page,name).click();
  const code=dialog(page).locator("pre");
  await expect(code).toContainText("9007199254740993");
  expect(await code.textContent()).toContain('\n  "depth": 7.401e+01,\n  "depth": 2.60,');
  await field(page,"Find in file").fill("depth");
  await expect(code.locator("mark")).toHaveCount(2);
  await button(page,"Next match").click();
  await expect(code.locator("mark").last()).toHaveClass(/current/);
  await screenshot(page,"json-preview");
  await button(page,"Source").click();
  expect(await code.textContent()).toBe(raw);
  await button(page,"Edit").click();
  await expect(field(page,"Contents")).toHaveValue(raw);
});

test("bounded formatting, extensionless files and literal search strings",async()=>{
  expect(formattedJson("[".repeat(512)+"0"+"]".repeat(512))).toBeUndefined();
  expect(formattedJson("{bad}")).toBeUndefined();
  expect(formattedJson('{"ok":true}')).toEqual('{\n  "ok": true\n}');
  expect(language({name:"Makefile"})).toBe("Makefile");
  expect(language({name:"Graph.svelte"})).toBe("Svelte");
  expect(language({name:"example",media:"application/geo+json"})).toBe("JSON");
  for(const query of ["[","]","\\","a.b","$","*","{1}","?","(+)"]){
    expect(parts(query+query,true,query).count).toBe(2);
  }
  expect(parts("!".repeat(3000),false,"!").more).toBe(true);
});
