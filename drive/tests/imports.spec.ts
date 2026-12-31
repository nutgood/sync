import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { unzipSync } from "fflate";
import { add, button, bytes, field, open, screenshot } from "./actions";
import { expect, Instance, register, test } from "./fixtures";
import { docx, odf } from "./office-fixtures";

test("Graphviz and gettext source files keep their text editors",async({drive,page})=>{
  await register(page,drive.setup);
  for(const [name,text,media] of [
    ["paths.dot","graph { A -- B }","text/vnd.graphviz"],
    ["fr.pot",'msgid "Open"',"text/x-gettext-translation-template"],
    ["roads.dot","graph { X -- Y }","application/msword"],
    ["messages.pot",'msgid "Home"',"application/vnd.ms-powerpoint"],
    ["empty.dot","graph {}",""],["empty.pot","# hello","application/octet-stream"],
  ]){
    await add(page,name,text,media);
    await open(page,name).click();
    await button(page,"Edit").click();
    await expect(field(page,"Contents")).toHaveValue(text);
    await button(page,"Cancel").click();
  }
});

test("flat documents become editable copies without installing the full suite",async({page})=>{
  const host=new Instance([],{DRIVE_OFFICE:"off"});
  try {
    await host.start();
    await register(page,host.setup);
    const files=unzipSync(await odf("odt"));
    const flat=new TextDecoder().decode(files["content.xml"])
      .replace("office:document-content","office:document office:mimetype=\"application/vnd.oasis.opendocument.text\"")
      .replace("</office:document-content>","</office:document>");
    const scripts='<office:scripts><office:script><ooo:libraries xmlns:ooo="http://openoffice.org/2004/office"/></office:script></office:scripts>';
    const sample=flat.replace("<office:body>",scripts+"<office:body>");
    await add(page,"Observations.fodt",sample,"application/xml");
    await open(page,"Observations.fodt").click();
    await expect(page.getByText("Monitor the tide at the pier.")).toBeVisible();
    await button(page,"Edit a copy").click();
    await expect(field(page,"Copy name")).toHaveValue("Observations");
    await button(page,"Create and edit").click();
    await expect(button(page,"Save")).toBeVisible();
    await button(page,"Close file").click();
    await expect(open(page,"Observations.odt")).toBeVisible();
    await expect(open(page,"Observations.fodt")).toBeVisible();

    // Hold this file's inspection until the user presses Download original.
    const scan=await page.evaluateHandle(size=>{
      const read=Blob.prototype.arrayBuffer;
      let release!:()=>void;
      const gate=new Promise<void>(resolve=>{release=resolve;});
      const state={held:false,release};
      Blob.prototype.arrayBuffer=async function(){
        if(this.size===size){
          Blob.prototype.arrayBuffer=read;
          state.held=true;
          await gate;
        }
        return read.call(this);
      };
      return state;
    },Buffer.byteLength(sample));
    await open(page,"Observations.fodt").click();
    await expect.poll(()=>scan.evaluate(s=>s.held)).toBe(true);
    await button(page,"Download original").hover();
    const result=await bytes(page,async()=>{
      await page.mouse.down();
      try {
        await scan.evaluate(s=>s.release());
        await expect(button(page,"Edit a copy")).toBeVisible();
      } finally { await page.mouse.up(); }
    });
    expect(result.data.toString()).toBe(sample);
    await button(page,"Close file").click();
    await add(page,"Macros.fodt",sample.replace("<ooo:libraries","<ooo:module xmlns:ooo=\"http://openoffice.org/2004/office\"/><ooo:libraries"),"application/xml");
    await open(page,"Macros.fodt").click();
    await expect(page.getByText("Preview unavailable")).toBeVisible();
    await expect(button(page,"Edit a copy")).toHaveCount(0);
  } finally {await host.cleanup();}
});

test("a macro document shows text but never offers in-place edits or conversion",async({page,drive})=>{
  await register(page,drive.setup);
  await add(page,"Notes.docm",docx(),"application/octet-stream");
  await open(page,"Notes.docm").click();
  await expect(page.getByText(/limited to text preview/)).toBeVisible();
  await expect(button(page,"Edit a copy")).toHaveCount(0);
  await expect(button(page,"Edit")).toHaveCount(0);
});

const samples={
  odt:["doc","dot","dotx","rtf","ott","fodt"],
  ods:["xls","xlt","xltx","ots","fods"],
  odp:["ppt","pot","pps","potx","ppsx","otp","fodp"]
};

// Generate real binary Office files and templates without shipping any
// desktop application, user profile or proprietary sample document.
async function examples(dir:string,soffice:string){
  mkdirSync(dir,{recursive:true});
  const profile=pathToFileURL(join(dir,"profile")).href;
  for(const format of ["odt","ods","odp"] as const){
    const input=join(dir,"sample."+format);
    writeFileSync(input,await odf(format,s=>format==="ods"?s.replace("<text:p/>","<text:p>Survey results</text:p>"):s));
    for(const ext of samples[format]){
      execFileSync(soffice,["-env:UserInstallation="+profile,"--headless","--convert-to",ext,"--outdir",dir,input],{timeout:30000});
    }
  }
}

test("the local suite converts imports into editable copies and preserves the uploaded bytes",async({page,browserName},info)=>{
  const mirror=process.env.DRIVE_TEST_OFFICE_DIR;
  test.skip(!mirror || browserName!=="chromium","Requires the verified local Office suite and WebGL");
  test.setTimeout(360000);
  const soffice=process.env.DRIVE_TEST_SOFFICE;
  const dir=soffice?info.outputPath("imports"):process.env.DRIVE_TEST_IMPORT_DIR;
  if(soffice && dir) await examples(dir,soffice);
  const inputs=dir?Object.values(samples).flat():["rtf"];
  const host=new Instance([],{DRIVE_OFFICE:mirror});
  try {
    await host.start();
    await register(page,host.setup);
    for(const ext of inputs) await test.step(ext,async()=>{
      const name="Fieldwork "+ext+"."+ext;
      const original=dir?readFileSync(join(dir,"sample."+ext)):Buffer.from("{\\rtf1\\ansi Fieldwork\\par A short survey.}");
      await add(page,name,original,"application/octet-stream");
      await open(page,name).click();
      await expect(button(page,"Edit a copy"),ext).toBeEnabled({timeout:60000});
      await expect(page.locator("dialog[open] canvas"),ext).toBeVisible({timeout:30000});
      const result=await bytes(page,()=>button(page,"Download original").click());
      expect(result.data.equals(original)).toBe(true);
      if(["rtf","doc","xls","ppt","fods"].includes(ext)){
        if(ext==="doc") await screenshot(page,"word-import");
        await button(page,"Edit a copy").click();
        // The first copy must go straight to the editor. A hidden render
        // of that same file can block the next interactive open. Record
        // command names only, without inspecting the document bytes.
        const commands=ext===inputs[0] ? await page.evaluateHandle(()=>{
          const seen:string[]=[];
          const send=MessagePort.prototype.postMessage;
          MessagePort.prototype.postMessage=new Proxy(send,{
            apply(target,port,args){
              const op=args[0]?.op;
              if(op==="render" || op==="open" || op==="activate") seen.push(op);
              return Reflect.apply(target,port,args);
            },
          });
          return ()=>{MessagePort.prototype.postMessage=send;return seen;};
        }) : undefined;
        await button(page,"Create and edit").click();
        await expect(button(page,"Save")).toBeEnabled({timeout:30000});
        if(commands){
          const issued=await commands.evaluate(finish=>finish());
          expect(issued).not.toContain("render");
          expect([["open","activate"],["open","open","activate"]]).toContainEqual(issued);
          await commands.dispose();
        }
        const frame=page.frames().find(f=>f.url().endsWith("/office/v1/editor"))!;
        await expect(frame.locator("canvas")).toBeFocused({timeout:30000});
        if(ext==="doc") await screenshot(page,"writer-copy");
      }
      await button(page,"Close file").click();
      await expect(open(page,name)).toBeVisible();
    });
  } finally {await host.cleanup();}
});
