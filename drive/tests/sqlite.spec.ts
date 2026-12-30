import type { Page } from "@playwright/test";
import type { WorkerMessage } from "../src/types";
import type { Requests } from "../src/database/api";
import { readableHome, inspectWorker, credentials, diagnose, expect, register, test, type Instance } from "./fixtures";
import { action, button, bytes, clearCache, createLink, dialog, field, heading, newFolder, open, pair, screenshot, signOut, sync } from "./actions";

const app = async (page: Page) => {
  await button(page,"App data").click();
  await expect(heading(page,"Databases")).toBeVisible();
};
const sample = async (page: Page, create=true) => {
  await app(page);
  await button(page,create?"Try trip planner":"Open trip planner").click();
  await expect(button(page,"Vote for Lago di Braies").or(dialog(page).getByRole("alert")))
    .toBeVisible();
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
};

const sql = async (page:Page, statement:string) => {
  await button(page,"SQL").click();
  await field(page,"SQL editor").fill(statement);
  await button(page,"Run SQL").click();
};
const grid=(page:Page)=>dialog(page).locator("tbody");

test("SQLite planner, SQL results, recovery of both names and export use the same encrypted data",async ({page,drive})=>{
  diagnose(page);
  await register(page,drive.setup,"marin");
  await app(page);
  await expect(button(page,"Try trip planner")).toBeEnabled();
  await screenshot(page,"database-home");
  await button(page,"Try trip planner").click();
  await expect(dialog(page)).toContainText("Lago di Braies");
  await expect(field(page,"Camera")).toBeChecked();
  await screenshot(page,"database-trip");
  await button(page,"Vote for Lago di Braies").click();
  await expect(button(page,"Vote for Lago di Braies")).toContainText("5 votes");
  await field(page,"Water bottle").click();
  await expect(field(page,"Water bottle")).toBeChecked();
  await button(page,"SQL").click();
  await button(page,"Run SQL").click();
  await expect(grid(page).locator("tr").nth(1).locator("td")).toHaveText(["Lago di Braies","1","5","2","3"]);
  await screenshot(page,"database-sql");
  await button(page,"Try a merge").click();
  await button(page,"Run merge").click();
  await expect(heading(page,"Merged row")).toBeVisible();
  await expect(dialog(page).locator(".result")).toContainText("Early start. Meet by the trail. Pack water.");
  await expect(dialog(page).locator(".result b")).toHaveText(["5 votes","hike","lake"]);
  await screenshot(page,"database-merge");
  await button(page,"Review names").click();
  await expect(dialog(page).locator(".option")).toHaveCount(2);
  await screenshot(page,"database-resolve");
  await dialog(page).locator(".option").filter({hasText:"Dawn walk"}).getByRole("button").click();
  await expect(heading(page,"No unresolved conflicts")).toBeVisible();
  await sql(page,"SELECT name,votes FROM stops WHERE day=4;");
  await expect(grid(page).locator("td")).toHaveText(["Dawn walk","5"]);
  const file=await bytes(page,()=>button(page,"Export SQLite").click());
  expect(file.name).toBe("Trip planner.sqlite");
  expect(file.data.subarray(0,16).toString()).toBe("SQLite format 3\0");
  await button(page,"All databases").click();
  await expect(button(page,"Import SQLite")).toBeEnabled();
  await field(page,"SQLite file").setInputFiles({name:"Restored.db",mimeType:"application/vnd.sqlite3",buffer:file.data});
  await expect(field(page,"Schema SQL").or(dialog(page).getByRole("alert"))).toBeVisible();
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
  await expect(field(page,"Schema SQL")).toHaveValue(/CREATE TABLE stops/);
  await button(page,"Check schema").click();
  await button(page,"Import database").click();
  await expect(heading(page,"Restored")).toBeVisible();
  await sql(page,"SELECT name,votes FROM stops WHERE day=4;");
  await expect(grid(page).locator("td")).toHaveText(["Dawn walk","5"]);
});

test("two disconnected profiles keep independent text, tag and vote edits and resolve competing names",async ({page,drive,browser})=>{
  diagnose(page);
  await inspectWorker(page);
  await register(page,drive.setup,"quinn");
  const second=await browser.newPage({viewport:{width:1440,height:920}});
  const sentinels=["Dawn rendezvous","Evening rendezvous","CREATE TABLE stops","UPDATE stops SET","Bring waterproof boots."];
  const exposed:string[]=[];
  try {
    diagnose(second);
    for(const p of [page,second])p.context().on("request",r=>{
      const body=r.postDataBuffer();
      for(const text of sentinels)if(r.url().includes(encodeURIComponent(text))||body?.includes(text))exposed.push(text);
    });
    await sample(page);
    await button(page,"Close").click();
    await sync(page);
    await inspectWorker(second);
    await pair(page,second,drive.origin,"quinn");
    await Promise.all([sample(page,false),sample(second,false)]);
    await drive.stop();
    await Promise.all([page,second].map(async(p,i)=>{
      await button(p,"Vote for Lago di Braies").click();
      await expect.poll(async()=> (await dialog(p).getByRole("alert").allInnerTexts()).join() ||
        await button(p,"Vote for Lago di Braies").innerText(),{timeout:6000,message:"Save offline vote in profile "+i}).toContain("5 votes");
      await button(p,"Edit stop").click();
      await field(p,"Stop name").fill(sentinels[i]);
      await field(p,"Tags, separated by commas").fill(i?"photography, kayak":"lake, photography, ridge");
      const note=field(p,"Notes");
      const start=await note.inputValue();
      await note.fill(i?start+" Bring waterproof boots.":"First light. "+start);
      await button(p,"Save stop").click();
      await expect(button(p,"Vote for "+sentinels[i])).toBeVisible();
      await expect(dialog(p)).not.toContainText(sentinels[1-i]);
    }));
    await drive.start(false);
    for(const p of [page,second]){
      await expect(dialog(p).locator(".vote")).toContainText("6 votes",{timeout:30000});
      await expect(dialog(p).locator(".tags span")).toHaveText(["kayak","photography","ridge"]);
      await expect(dialog(p).locator(".notes")).toHaveText("First light. Meet at the boathouse before the first boats go out. Bring waterproof boots.");
      await dialog(p).getByRole("button",{name:/^Conflicts/}).click();
      await expect(dialog(p).locator(".option")).toHaveCount(2);
    }
    await screenshot(page,"database-paired");
    await dialog(second).locator(".option").filter({hasText:sentinels[0]}).getByRole("button").click();
    for(const p of [page,second]){
      await expect(heading(p,"No unresolved conflicts")).toBeVisible();
      await button(p,"Planner").click();
      await expect(button(p,"Vote for "+sentinels[0])).toContainText("6 votes");
    }
    await second.setViewportSize({width:390,height:844});
    await expect(dialog(second).locator(".notes")).toBeVisible();
    expect(await dialog(second).evaluate(el=>el.scrollWidth-el.clientWidth)).toBeLessThanOrEqual(1);
    await screenshot(second,"database-mobile");
    if (readableHome) {
      expect(exposed).toEqual(expect.arrayContaining(sentinels.slice(0,2)));
    } else expect(exposed).toEqual([]);
  } finally {await second.close();}
});

test("custom schema, typed grid, triggers, atomic SQL and exact numeric and blob round trips",async ({page,drive})=>{
  diagnose(page);
  await register(page,drive.setup,"darcy");
  await app(page);
  await button(page,"New database").click();
  await field(page,"Database name").fill("Field collections");
  await field(page,"Schema SQL").fill(`CREATE TABLE "site notes" (
  "site id" TEXT NOT NULL,
  observation INTEGER NOT NULL,
  caption TEXT NOT NULL,
  votes INTEGER NOT NULL DEFAULT 0,
  signature BLOB,
  PRIMARY KEY ("site id", observation)
) WITHOUT ROWID;
CREATE TABLE visits (
  site TEXT PRIMARY KEY,
  count INTEGER NOT NULL
);
CREATE TRIGGER note_added AFTER INSERT ON "site notes" BEGIN
  INSERT INTO visits VALUES (new."site id",1)
  ON CONFLICT(site) DO UPDATE SET count=count+1;
END;`);
  await button(page,"Check schema").click();
  await field(page,"Merge rule for site notes.caption").selectOption("text");
  await field(page,"Merge rule for site notes.votes").selectOption("counter");
  await field(page,"Merge rule for visits.count").selectOption("counter");
  await screenshot(page,"database-rules");
  await button(page,"Create database").click();
  await button(page,"Insert row").click();
  for(const [fieldName,type,value] of [
    ["site id","TEXT","O'Brien 🌲"],["observation","INTEGER","9223372036854775807"],
    ["caption","TEXT","Pine martens"],["signature","BLOB","00abff"]
  ]){
    await field(page,"Type of "+fieldName).selectOption(type);
    await field(page,"Value of "+fieldName).fill(value);
  }
  await button(page,"Save row").click();
  await expect(grid(page)).toContainText("9223372036854775807");
  await expect(grid(page)).toContainText("Pine martens");
  await screenshot(page,"database-table");
  await button(page,"Edit row 1").click();
  await expect(field(page,"Value of observation")).toBeDisabled();
  await field(page,"Value of caption").fill("Long-tailed martens");
  await button(page,"SQL").click();
  await button(page,"Keep editing").click();
  await button(page,"Save row").click();
  await expect(grid(page)).toContainText("Long-tailed martens");
  const query='SELECT caption, hex(signature), observation, count FROM "site notes" JOIN visits ON "site id"=site';
  await sql(page,query);
  await expect(grid(page).locator("td")).toHaveText(["Long-tailed martens","00ABFF","9223372036854775807","1"]);
  await sql(page,'UPDATE "site notes" SET votes=2; SELECT * FROM missing_table;');
  await expect(dialog(page).getByRole("alert")).toContainText("missing_table");
  await sql(page,'SELECT votes FROM "site notes"');
  await expect(grid(page).locator("td")).toHaveText(["0"]);
  await sql(page,"ATTACH DATABASE 'forbidden.db' AS other");
  await expect(dialog(page).getByRole("alert")).toBeVisible();
  await button(page,"Close").click();
  await sync(page);
  await app(page);
  await dialog(page).getByRole("button",{name:/Field collections/}).click();
  await expect(heading(page,"Review shared schema")).toBeVisible();
  await button(page,"Review merge rules").click();
  await button(page,"Open database").click();
  await sql(page,query);
  await expect(grid(page).locator("td")).toHaveText(["Long-tailed martens","00ABFF","9223372036854775807","1"]);
  await button(page,"Tables").click();
  await button(page,"Edit row 1").click();
  await button(page,"Delete row").click();
  await button(page,"Confirm delete").click();
  await expect(dialog(page)).toContainText("No matching rows");
});

// Make an independent space before putting application data into it.
async function enterSpace(page:Page, name:string) {
  await newFolder(page,name);
  await createLink(page,name);
  await action(page,name,"Share");
  await button(page,"Revoke link").click();
  await button(page,"Confirm removal").click();
  await expect(button(page,"Create view-only link")).toBeEnabled();
  await button(page,"Close").click();
  await open(page,name).click();
  await expect(heading(page,name)).toBeVisible();
}

test("offline SQLite survives cache eviction, reviews the schema and exports without chunk reads",async ({page,drive,context})=>{
  diagnose(page);
  await inspectWorker(page);
  await register(page,drive.setup,"finley");
  await enterSpace(page,"Field research");
  await app(page);
  await button(page,"New database").click();
  await field(page,"Database name").fill("Field recordings");
  await field(page,"Version").fill("2");
  const ddl="CREATE TABLE recordings (id TEXT PRIMARY KEY, species TEXT NOT NULL, sample BLOB NOT NULL) STRICT;";
  await field(page,"Schema SQL").fill(ddl);
  await button(page,"Check schema").click();
  await button(page,"Create database").click();
  const marker="Western meadowlark";
  await sql(page,"INSERT INTO recordings VALUES ('ridge', '"+marker+"', randomblob(1572864));");
  await expect(dialog(page)).toContainText("Transaction saved on this device.");
  await expect(dialog(page).getByText("Synced",{exact:true})).toBeVisible({timeout:30_000});
  const original=await bytes(page,()=>button(page,"Export SQLite").click());
  expect(original.data.length).toBeGreaterThan(1_572_864);
  await button(page,"Keep database offline").click();
  await expect(button(page,"Remove offline database")).toBeEnabled();
  await button(page,"Schema").click();
  const copy=dialog(page).getByRole("region",{name:"Offline copy"});
  await expect(copy).toContainText("Available offline");
  await expect(copy).toContainText(/events? · .* MB of data/);
  await screenshot(page,"database-offline-schema");
  await button(page,"Remove offline database").click();
  await expect(button(page,"Keep database offline")).toBeEnabled();
  await button(page,"Keep offline").click();
  await expect(copy).toContainText("Available offline");
  await button(page,"Close").click();
  await sync(page);
  await signOut(page);
  expect(await clearCache(page,marker)).toBeGreaterThan(1);

  await page.reload();
  await credentials(page,"finley",false);
  await expect(heading(page,"My drive")).toBeVisible();
  const chunks:string[]=[];
  context.on("request",r=>{if (new URL(r.url()).pathname.endsWith("/chunks/read")) chunks.push(r.method());});
  // WebKit can already report no Internet on a local network. Offline
  // emulation alone can leave the worker's live connection open.
  await drive.stop();
  await context.setOffline(true);
  try {
    await button(page,"Offline files").click();
    const label="Field recordings v2 in Field research";
    const entry=button(page,"Open offline database "+label);
    await expect(entry).toBeEnabled();
    await expect(entry).toContainText("Available offline");
    await expect(heading(page,"No offline files yet")).toHaveCount(0);
    const usage=page.getByRole("progressbar",{name:"Offline storage used"});
    expect(Number(await usage.getAttribute("value"))).toBeGreaterThan(1_048_576);
    await expect(button(page,"Sync details")).toHaveText("Offline");
    await expect(page.locator(".storage")).not.toContainText("Checking space");
    await screenshot(page,"database-offline");
    for (const width of [320,390]) {
      await page.setViewportSize({width,height:844});
      expect(await page.locator(".scroller").evaluate(el=>el.scrollWidth<=el.clientWidth)).toBe(true);
    }
    await expect(button(page,"Sync details")).toHaveAccessibleDescription("Offline");
    await screenshot(page,"database-offline-mobile");
    await entry.click();
    // A saved stream does not grant permission to execute its SQL.
    await expect(heading(page,"Review shared schema")).toBeVisible();
    await expect(field(page,"Schema SQL")).toHaveValue(ddl);
    await button(page,"Review merge rules").click();
    await button(page,"Open database").click();
    await expect(button(page,"Remove offline database")).toBeEnabled();
    await sql(page,"SELECT species, length(sample) AS bytes FROM recordings;");
    await expect(grid(page).locator("td")).toHaveText([marker,"1572864"]);
    await expect(dialog(page).getByText("Offline",{exact:true})).toBeVisible();
    expect(await dialog(page).evaluate(el=>el.scrollWidth-el.clientWidth)).toBeLessThanOrEqual(1);
    await screenshot(page,"database-offline-query-mobile");
    const exported=await bytes(page,()=>button(page,"Export SQLite").click());
    expect(exported.name).toBe("Field recordings.sqlite");
    expect(exported.data.equals(original.data)).toBe(true);
    await button(page,"Close").click();
    await button(page,"Remove offline database "+label).click();
    await expect(entry).toHaveCount(0);
    await expect(heading(page,"No offline files yet")).toBeVisible();
    await expect(usage).toHaveAttribute("value","0");
    expect(chunks).toHaveLength(0);
    await expect(page.getByRole("alert")).toHaveCount(0);
    await button(page,"Sync now").click();
    await expect(page.getByRole("alert")).toContainText("Could not reach the drive");
  } finally {
    await drive.start(false);
    await context.setOffline(false);
  }
  await expect(button(page,"Sync details")).toHaveText("Synced");
  await expect(page.getByRole("alert")).toHaveCount(0);
});

async function grantTrip(page:Page, guest:Page, drive:Instance, role:"reader"|"writer", beforeGrant?:()=>Promise<void>) {
    diagnose(guest);
    await register(guest,drive.invite(),"cora");
    await enterSpace(page,"Excursions");
    await sample(page);
    await button(page,"Vote for Lago di Braies").click();
    await expect(button(page,"Vote for Lago di Braies")).toContainText("5 votes");
    await button(page,"Close").click();
    await sync(page);
    await page.getByRole("navigation").getByRole("button",{name:"My drive"}).click();
    await beforeGrant?.();
    await action(page,"Excursions","Share");
    await field(page,"Username or email").fill("cora");
    await field(page,"Permission").selectOption(role);
    await field(page,"Include version history").uncheck();
    await button(page,"Create invitation").click();
    const url=await field(page,"Private invitation").inputValue();
    await button(page,"Manage access").click();
    await button(guest,"Shared").click();
    await button(guest,"Open invitation").click();
    await field(guest,"Invitation link").fill(url);
    await button(guest,"Check invitation").click();
    await button(guest,"Accept invitation").click();
    const id=await dialog(guest).locator("code").innerText();
    await button(guest,"Done").click();
    await button(page,"Refresh access").click();
    await button(page,"Review request").click();
    await expect(dialog(page).locator("code").first()).toHaveText(id);
    await button(page,"Grant access").click();
    await expect(field(page,"Member permission")).toHaveValue(role);
    await button(page,"Close").click();
    await sync(page);
    await sync(guest);
    await open(guest,"Excursions").click();
    await app(guest);
}

test("a grant without history requires an explicit current database copy and keeps the guest read-only",async ({page,drive,browser})=>{
  diagnose(page);
  await register(page,drive.setup,"darwin");
  const guest=await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await grantTrip(page,guest,drive,"reader");
    await expect(dialog(guest)).toContainText("View only");
    await expect(button(guest,"Open trip planner")).toHaveCount(0);
    await expect(button(guest,"New database")).toHaveCount(0);
    await open(page,"Excursions").click();
    await app(page);
    await button(page,"Open trip planner").click();
    await expect(button(page,"Share current rows")).toBeEnabled();
    await screenshot(page,"database-grant");
    await button(page,"Share current rows").click();
    await button(page,"Confirm sharing").click();
    await expect(dialog(page)).toContainText("Current members can now find this database");
    await button(page,"Schema").click();
    const old=await bytes(page,()=>button(page,"Export earlier copy").click());
    expect(old.data.subarray(0,16).toString()).toBe("SQLite format 3\0");
    await button(page,"Close").click();
    await sync(page);
    await button(guest,"Close").click();
    await sync(guest);
    await app(guest);
    await button(guest,"Open trip planner").click();
    await expect(dialog(guest).locator(".vote")).toContainText("5 votes");
    await expect(button(guest,"Edit stop")).toHaveCount(0);
    await sql(guest,"UPDATE stops SET votes=100");
    await expect(dialog(guest).getByRole("alert")).toBeVisible();
    await sql(guest,"SELECT votes FROM stops WHERE name='Lago di Braies'");
    await expect(grid(guest).locator("td")).toHaveText(["5"]);
    await screenshot(guest,"database-reader");
  } finally {await guest.close();}
});

test("a damaged SQLite import is rejected before creating a catalogue entry",async({page,drive})=>{
  await register(page,drive.setup,"gabriel");
  await app(page);
  await expect(button(page,"Import SQLite")).toBeEnabled();
  await field(page,"SQLite file").setInputFiles({name:"Damaged.db",mimeType:"application/octet-stream",buffer:Buffer.from("SQLite format 3\0garbage")});
  await expect(dialog(page).getByRole("alert")).toContainText("SQLite 3 database");
  await expect(dialog(page).locator(".db-row")).toHaveCount(0);
});

test("two offline inserts can combine, then resolve exact REAL values",async({page,browser,drive})=>{
  await register(page,drive.setup,"sam");
  const phone=await browser.newPage({viewport:{width:1440,height:920}});
  try{
    await app(page);
    await button(page,"New database").click();
    await field(page,"Database name").fill("Bird sightings");
    await field(page,"Schema SQL").fill("CREATE TABLE species(id TEXT PRIMARY KEY, score REAL, seen INTEGER, habitats TEXT, notes TEXT);");
    await button(page,"Check schema").click();
    await field(page,"Merge rule for species.seen").selectOption("counter");
    await field(page,"Merge rule for species.habitats").selectOption("set");
    await field(page,"Merge rule for species.notes").selectOption("text");
    await button(page,"Create database").click();
    await expect(button(page,"Insert row")).toBeVisible();
    await button(page,"Close").click();
    await sync(page);
    await pair(page,phone,drive.origin,"sam");
    for(const p of [page,phone]){
      await app(p);
      await dialog(p).locator(".db-row").filter({hasText:"Bird sightings"}).click();
      await button(p,"Review merge rules").click();
      await button(p,"Open database").click();
      await expect(button(p,"Insert row")).toBeVisible();
    }
    await drive.stop();
    await sql(page,`INSERT INTO species VALUES ('Egret',3.0,2,'["marsh"]','Flew west. ');`);
    await sql(phone,`INSERT INTO species VALUES ('Egret',4.0,3,'["lake"]','Two juveniles. ');`);
    for(const p of [page,phone])await expect(dialog(p)).toContainText("Transaction saved");
    await drive.start(false);
    for(const p of [page,phone]){
      await dialog(p).getByRole("button",{name:/^Conflicts/}).click();
      await expect(button(p,"Combine rows")).toBeVisible({timeout:30000});
    }
    await drive.stop();
    for(const [p,index] of [[page,0],[phone,1]] as const){
      await dialog(p).locator(".option").nth(index).getByRole("button").click();
      await expect(heading(p,"No unresolved conflicts")).toBeVisible();
    }
    await drive.start(false);
    for(const p of [page,phone]){
      await expect(dialog(p).locator(".option")).toHaveCount(2,{timeout:30000});
      await expect(button(p,"Combine rows")).toBeVisible();
    }
    await button(page,"Combine rows").click();
    await screenshot(page,"database-combine");
    await button(page,"Confirm combination").click();
    await expect(dialog(phone)).toContainText("species.score",{timeout:30000});
    await dialog(phone).locator(".option").filter({has:phone.locator(".values bdi",{hasText:/^4$/})}).getByRole("button").click();
    for(const p of [page,phone]){
      await expect(heading(p,"No unresolved conflicts")).toBeVisible();
      await sql(p,"SELECT score,typeof(score),seen,habitats,notes FROM species;");
      await expect(grid(p).locator("td")).toHaveText(["4","real","5",'["lake","marsh"]',/Flew west|Two juveniles/]);
      await expect(grid(p)).toContainText("Flew west.");
      await expect(grid(p)).toContainText("Two juveniles.");
    }
  } finally {await phone.close();}
});

test("previewing a migration is local, its source is read-only, and both versions remain available",async({page,drive})=>{
  diagnose(page);
  await register(page,drive.setup,"ryan");
  await sample(page);
  await button(page,"Schema").click();
  await button(page,"New schema version").click();
  const ddl=`CREATE TABLE destinations (
  place TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  day INTEGER NOT NULL,
  votes INTEGER NOT NULL,
  gear INTEGER NOT NULL
) STRICT;`;
  const copy=`INSERT INTO destinations
  SELECT s.id, s.name, s.day, s.votes, count(p.item)
  FROM previous.stops s
  LEFT JOIN previous.packing p ON s.id = p.stop_id
  GROUP BY s.id;`;
  await field(page,"New schema SQL").fill(ddl);
  await field(page,"Copy SQL").fill("DELETE FROM previous.stops;");
  await button(page,"Check new schema").click();
  await button(page,"Preview migration").click();
  await expect(dialog(page).getByRole("alert")).toBeVisible();
  await button(page,"Back").click();
  await field(page,"Copy SQL").fill(copy);
  await screenshot(page,"database-migration");
  await button(page,"Check new schema").click();
  await field(page,"Merge rule for destinations.votes").selectOption("counter");
  await button(page,"Preview migration").click();
  await expect(heading(page,"Migration preview").or(dialog(page).getByRole("alert"))).toBeVisible();
  await expect(dialog(page)).toContainText("3 rows in 1 table");
  await expect(grid(page)).toContainText("Lago di Braies");
  await screenshot(page,"database-preview");
  await button(page,"Save version 2").click();
  await expect(button(page,"Insert row")).toBeVisible();
  await sql(page,"SELECT name,votes,gear FROM destinations ORDER BY day");
  await expect(grid(page).locator("tr").first().locator("td")).toHaveText(["Lago di Braies","4","3"]);
  await sql(page,"DELETE FROM destinations;");
  await expect(dialog(page)).toContainText("Transaction saved");
  await button(page,"All databases").click();
  await expect(dialog(page).locator(".db-row")).toHaveCount(2);
  await button(page,"Open trip planner").click();
  await expect(button(page,"Vote for Lago di Braies")).toContainText("4 votes");
});

// Reach the worker directly, as an earlier version of the app could.
async function captureWorker(page: Page) {
  await inspectWorker(page);
  await page.addInitScript(()=>{
    const Base=window.Worker;
    window.Worker=class extends Base {
      postMessage(packet:WorkerMessage, options?:StructuredSerializeOptions|Transferable[]) {
        if("request" in packet && packet.request.op==="sql")
          Object.assign(window,{databases:{worker:this,space:packet.request.space}});
        super.postMessage(packet,Array.isArray(options)?{transfer:options}:options);
      }
    };
  });
  let id=1_000_000;
  return <K extends keyof Requests>(kind:K, data:Requests[K][0], file?:Buffer) => page.evaluate(({id,action,bytes})=>
    new Promise<unknown>((resolve,reject)=>{
      const {worker,space}=(window as unknown as {databases:{worker:Worker; space:string}}).databases;
      worker.addEventListener("message",function reply({data}){
        if(data?.id!==id || "transferred" in data) return;
        worker.removeEventListener("message",reply);
        if(data.error) reject(new Error(data.error)); else resolve(data.value);
      });
      const blob=bytes ? new Blob([Uint8Array.from(bytes)]) : undefined;
      worker.postMessage({id,request:{op:"sql",space,action},blob});
    }),{id:id++,action:{kind,...data},bytes:file ? Array.from(file) : undefined}) as Promise<Requests[K][1]>;
}

test("a database with a broken trigger still opens and migrates, but a new one is refused",async({page,drive})=>{
  const command=await captureWorker(page);
  await register(page,drive.setup,"wren");
  await app(page);
  const ddl=(value:string)=>`CREATE TABLE nests (id INTEGER PRIMARY KEY, eggs INTEGER, state TEXT);
CREATE TRIGGER counted AFTER UPDATE OF eggs ON nests BEGIN
  UPDATE nests SET state=${value} WHERE id=NEW.id;
END;`;
  const schema={version:1,ddl:ddl('"counted"'),rules:[]};
  const problem=dialog(page).getByText(/Some UPDATE statements on nests would fail/);
  await button(page,"New database").click();
  await field(page,"Database name").fill("Nest survey");
  await field(page,"Schema SQL").fill(schema.ddl);
  await button(page,"Check schema").click();
  await expect(problem).toBeVisible();
  await expect(button(page,"Create database")).toHaveCount(0);
  await button(page,"Back").click();
  await button(page,"Discard edit").click();
  await expect(heading(page,"Databases")).toBeVisible();
  const seed="INSERT INTO nests VALUES (1,2,'new')";
  for(const source of [{},{seed}])
    await expect(command("open",{name:"Nest survey",schema,create:true,...source})).rejects.toThrow("would fail");
  expect(await command("catalogue",{})).toEqual([]);

  // Earlier versions could write to and list this schema.
  const {handle,generation}=await command("open",{name:"Nest survey",schema,create:false});
  await command("run",{handle,sql:seed});
  await command("publish",{handle,generation,rows:false});
  await command("close",{handle});
  await button(page,"Refresh databases").click();
  await dialog(page).locator(".db-row").filter({hasText:"Nest survey"}).click();
  await button(page,"Review merge rules").click();
  await expect(problem).toBeVisible();
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
  await screenshot(page,"database-trigger");
  await button(page,"Open database").click();
  await expect(grid(page)).toContainText("new");
  // An old database can still be exported. Importing the same schema into
  // a fresh database has to pass the stricter creation check.
  const file=await bytes(page,()=>button(page,"Export SQLite").click());
  expect(file.data.subarray(0,16).toString()).toBe("SQLite format 3\0");
  await expect(command("open",{name:"Copy",schema,create:true,import:true},file.data)).rejects.toThrow("would fail");
  expect(await command("catalogue",{})).toHaveLength(1);
  await sql(page,"UPDATE nests SET state='visited'");
  await expect(dialog(page)).toContainText("Transaction saved");
  await sql(page,"UPDATE nests SET eggs=3");
  await expect(dialog(page).getByRole("alert")).toContainText("counted");

  await button(page,"Schema").click();
  await button(page,"New schema version").click();
  await button(page,"Check new schema").click();
  await expect(problem).toBeVisible();
  await field(page,"New schema SQL").fill(ddl("'counted'"));
  await button(page,"Check new schema").click();
  await button(page,"Preview migration").click();
  await expect(dialog(page)).toContainText("1 row in 1 table");
  await button(page,"Save version 2").click();
  await expect(button(page,"Insert row")).toBeVisible();
  await sql(page,"UPDATE nests SET eggs=3");
  await expect(dialog(page)).toContainText("Transaction saved");
  await sql(page,"SELECT eggs,state FROM nests");
  await expect(grid(page).locator("td")).toHaveText(["3","counted"]);
});

test("a newly invited writer can use the planner without overwriting an unpublished copy", async ({page,drive,browser})=>{
  diagnose(page);
  await register(page,drive.setup,"darwin");
  const guest=await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await grantTrip(page,guest,drive,"writer");
    await button(guest,"Try trip planner").click();
    await expect(button(guest,"Vote for Lago di Braies")).toContainText("4 votes");
    await sql(guest,"UPDATE stops SET votes=votes+2 WHERE day=2");
    await expect(dialog(guest)).toContainText("Transaction saved");
    await button(guest,"Close").click();
    await sync(guest);
    await sync(page);
    await open(page,"Excursions").click();
    await app(page);
    await button(page,"Open trip planner").click();
    await expect(dialog(page)).toContainText("Newer edits are waiting.");
    await expect(dialog(page).locator(".vote").first()).toContainText("5 votes");
    await screenshot(page,"database-publish-merge");
    await button(page,"Share current rows").click();
    await button(page,"Confirm sharing").click();
    await expect(dialog(page)).toContainText("Current members can now find this database");
    await dialog(page).getByRole("button",{name:/^Conflicts/}).click();
    await expect(dialog(page).locator(".option")).toHaveCount(2);
    await screenshot(page,"database-seed-conflict");
    await dialog(page).locator(".option").filter({has:page.locator(".values bdi",{hasText:/^5$/})}).getByRole("button").click();
    await expect(heading(page,"No unresolved conflicts")).toBeVisible();
    await button(page,"Close").click();
    await sync(page);
    await sync(guest);
    await sample(guest,false);
    await sql(guest,"SELECT votes FROM stops ORDER BY day");
    await expect(grid(guest).locator("td")).toHaveText(["5","4","6"]);
  } finally {await guest.close();}
});

test("verified history recovers a deleted offline edit as the writer saw it without changing live rows",async({page,browser,drive})=>{
  diagnose(page);
  await register(page,drive.setup,"billie");
  const phone=await browser.newPage({viewport:{width:1440,height:920}});
  try{
    await sample(page);
    await button(page,"Close").click();
    await sync(page);
    await inspectWorker(phone);
    await pair(page,phone,drive.origin,"billie");
    await Promise.all([sample(page,false),sample(phone,false)]);
    await drive.stop();
    await phone.context().setOffline(true);
    await button(phone,"Vote for Lago di Braies").click();
    await expect(button(phone,"Vote for Lago di Braies")).toContainText("5 votes");
    await sql(phone,"UPDATE stops SET notes='Meet at first light with a camera.' WHERE id='lake'");
    await expect(dialog(phone)).toContainText("Transaction saved");
    await sql(page,"DELETE FROM stops WHERE id='lake'");
    await expect(dialog(page)).toContainText("Transaction saved");
    await button(phone,"History").click();
    await expect(dialog(phone)).toContainText("2 waiting for sync");
    await drive.start(false);
    await button(page,"Close").click();
    await sync(page);
    await phone.context().setOffline(false);
    await expect(dialog(phone)).toContainText("4 verified",{timeout:30000});
    await expect(dialog(phone).getByRole("group",{name:"Verified transactions"}).getByRole("button")).toHaveCount(4);
    await button(phone,"Close").click();
    await sync(phone);
    await sync(page);
    await app(page);
    await button(page,"Open trip planner").click();
    await button(page,"History").click();
    await expect(dialog(page)).toContainText("4 verified");
    const editor=field(page,"Historical query");
    await editor.fill("SELECT name, votes, notes FROM stops ORDER BY day");
    await button(page,"Run query").click();
    await expect(grid(page).locator("tr")).toHaveCount(2);
    await expect(grid(page)).not.toContainText("Lago di Braies");
    for(const width of [1440,1050,770,710,390]) {
      await page.setViewportSize({width,height:920});
      const overflow=await dialog(page).evaluate(el=>Math.max(0,...[el,el.querySelector(".modal-inner")!,el.querySelector(".versions")!].map(e=>e.scrollWidth-e.clientWidth)));
      expect(overflow,"Readable transaction history at "+width+" px").toBeLessThanOrEqual(1);
    }
    await page.setViewportSize({width:1440,height:920});
    await screenshot(page,"database-history-merged");
    await button(page,"As written").click();
    await expect(grid(page).locator("tr").first().locator("td")).toHaveText(["Lago di Braies","5","Meet at first light with a camera."]);
    await screenshot(page,"database-history-writer");
    const file=await bytes(page,()=>button(page,"Export this copy").click());
    expect(file.name).toMatch(/^Trip planner-[0-9]+-device\.sqlite$/);
    expect(file.data.includes("Meet at first light with a camera.")).toBeTruthy();
    await page.setViewportSize({width:390,height:844});
    expect(await dialog(page).evaluate(el=>el.scrollWidth-el.clientWidth)).toBeLessThanOrEqual(1);
    await screenshot(page,"database-history-mobile");
    await page.setViewportSize({width:1440,height:920});
    await editor.fill("DELETE FROM stops;");
    await button(page,"Run query").click();
    await expect(dialog(page).getByRole("alert")).toBeVisible();
    await editor.fill("SELECT name, votes FROM stops ORDER BY day");
    await dialog(page).getByRole("button",{name:/Initial copy/}).click();
    await expect(grid(page).locator("tr").first().locator("td")).toHaveText(["Lago di Braies","4"]);
    await sql(page,"SELECT COUNT(*) FROM stops");
    await expect(grid(page).locator("td")).toHaveText(["2"]);
  }finally{await phone.close();}
});

test("a shared database keeps both duplicate inserts and repairs an invisible row",async({page,browser,drive})=>{
  await register(page,drive.setup,"linden");
  const phone=await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await app(page);
    await button(page,"New database").click();
    await field(page,"Database name").fill("Bird count");
    await field(page,"Schema SQL").fill(`CREATE TABLE sightings (
  id INTEGER PRIMARY KEY,
  species TEXT NOT NULL,
  count INTEGER NOT NULL CHECK (count <= 12)
) STRICT;`);
    await button(page,"Check schema").click();
    await field(page,"Merge rule for sightings.count").selectOption("counter");
    await button(page,"Create database").click();
    await sql(page,"INSERT INTO sightings VALUES (1,'Wood thrush',10)");
    await expect(dialog(page)).toContainText("Transaction saved");
    await button(page,"Close").click();
    await sync(page);
    await pair(page,phone,drive.origin,"linden");
    for(const p of [page,phone]){
      await app(p);
      await dialog(p).locator(".db-row").filter({hasText:"Bird count"}).click();
      await button(p,"Review merge rules").click();
      await button(p,"Open database").click();
      await expect(grid(p)).toContainText("Wood thrush");
    }
    await drive.stop();
    for (const [p,species] of [[page,"Black duck"],[phone,"Song sparrow"]] as const) {
      await sql(p,"UPDATE sightings SET count=count+2 WHERE id=1; INSERT INTO sightings VALUES(2,'"+species+"',1)");
      await expect(dialog(p)).toContainText("Transaction saved");
    }
    await drive.start(false);
    for(const p of [page,phone]){
      await dialog(p).getByRole("button",{name:/^Conflicts/}).click();
      await expect(button(p,"Repair row")).toBeVisible({timeout:30000});
      await expect(button(p,"Keep both rows")).toBeVisible({timeout:30000});
    }
    await sql(page,"INSERT INTO sightings VALUES (1,'Mallard',1)");
    await expect(dialog(page).getByRole("alert")).toContainText("A hidden row");
    await dialog(page).getByRole("button",{name:/^Conflicts/}).click();
    await button(page,"Repair row").click();
    await expect(field(page,"Value of count")).toHaveValue("14");
    await field(page,"Value of count").fill("13");
    await button(page,"Save repair").click();
    await expect(dialog(page).getByRole("alert")).toContainText("constraint");
    await field(page,"Value of count").fill("12");
    await screenshot(page,"database-repair");
    await button(page,"Save repair").click();
    await expect(button(phone,"Repair row")).toHaveCount(0);
    await button(phone,"Keep both rows").click();
    await field(phone,"Value of id").fill("3");
    await screenshot(phone,"database-keep-both");
    await button(phone,"Move current row").click();
    for (const p of [phone,page]){
      await expect(heading(p,"No unresolved conflicts")).toBeVisible();
      await sql(p,"SELECT species, count FROM sightings ORDER BY species");
      await expect(grid(p).locator("td")).toHaveText(["Black duck","1","Song sparrow","1","Wood thrush","12"]);
    }
    await screenshot(page,"database-repaired");
  } finally {await phone.close();}
});

test("repairing a REAL column accepts a whole number",async({page,browser,drive})=>{
  await register(page,drive.setup,"rowan");
  const phone=await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await app(page);
    await button(page,"New database").click();
    await field(page,"Database name").fill("Price list");
    await field(page,"Schema SQL").fill("CREATE TABLE item(id TEXT PRIMARY KEY, price REAL, discount REAL, CHECK(discount<=price));");
    await button(page,"Check schema").click();
    await button(page,"Create database").click();
    await sql(page,"INSERT INTO item VALUES ('Lamp',9,2)");
    await expect(dialog(page)).toContainText("Transaction saved");
    await button(page,"Close").click();
    await sync(page);
    await pair(page,phone,drive.origin,"rowan");
    for(const p of [page,phone]){
      await app(p);
      await dialog(p).locator(".db-row").filter({hasText:"Price list"}).click();
      await button(p,"Review merge rules").click();
      await button(p,"Open database").click();
      await expect(grid(p)).toContainText("Lamp");
    }
    await drive.stop();
    for(const [p,change] of [[page,"price=5"],[phone,"discount=8"]] as const){
      await sql(p,"UPDATE item SET "+change);
      await expect(dialog(p)).toContainText("Transaction saved");
    }
    await drive.start(false);
    await dialog(page).getByRole("button",{name:/^Conflicts/}).click();
    await expect(button(page,"Repair row")).toBeVisible({timeout:30000});
    await button(page,"Repair row").click();
    await expect(field(page,"Value of price")).toHaveValue("5");
    await expect(field(page,"Type of price")).toHaveValue("REAL");
    await field(page,"Value of price").fill("10");
    // The declared type also applies to a value entered as an INTEGER.
    await field(page,"Type of price").selectOption("INTEGER");
    await button(page,"Save repair").click();
    for(const p of [page,phone]){
      await dialog(p).getByRole("button",{name:/^Conflicts/}).click();
      await expect(heading(p,"No unresolved conflicts")).toBeVisible({timeout:30000});
      await sql(p,"SELECT price,typeof(price),discount FROM item");
      await expect(grid(p).locator("td")).toHaveText(["10","real","8"]);
    }
  } finally {await phone.close();}
});

test("an offline writer privately recovers drafts after a current-only invitation",async({page,browser,drive})=>{
  await register(page,drive.setup,"darwin");
  const guest=await browser.newPage({viewport:{width:1440,height:920}});
  const phone=await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await grantTrip(page,guest,drive,"reader",async()=>{
      await inspectWorker(phone);
      await pair(page,phone,drive.origin,"darwin");
      await sync(phone);
      await open(phone,"Excursions").click();
      await expect(heading(phone,"Excursions")).toBeVisible();
      await sample(phone,false);
      await drive.stop();
      await phone.context().setOffline(true);
      await button(phone,"Vote for Lago di Braies").click();
      await expect(button(phone,"Vote for Lago di Braies")).toContainText("6 votes");
      await sql(phone,"UPDATE stops SET notes='Private itinerary for Sunday' WHERE id='lake'");
      await expect(dialog(phone)).toContainText("Transaction saved");
      await drive.start(false);
    });
    await open(page,"Excursions").click();
    await app(page);
    await button(page,"Open trip planner").click();
    await button(page,"Share current rows").click();
    await button(page,"Confirm sharing").click();
    await expect(dialog(page)).toContainText("Current members can now find this database");
    await button(page,"Close").click();
    await sync(page);
    await phone.context().setOffline(false);
    await expect(button(phone,"Review drafts")).toBeVisible({timeout:30000});
    await button(phone,"Review drafts").click();
    await expect(dialog(phone)).toContainText("Private drafts · 2",{timeout:30000});
    await button(phone,"Inspect private draft").click();
    await field(phone,"Private draft query").fill("");
    await expect(field(phone,"Private draft query")).toBeEditable();
    await expect(button(phone,"Run draft query")).toBeDisabled();
    await field(phone,"Private draft query").fill("SELECT name, votes, notes FROM stops WHERE id='lake';");
    await button(phone,"Run draft query").click();
    await expect(grid(phone).locator("td")).toHaveText(["Lago di Braies","6","Private itinerary for Sunday"]);
    await screenshot(phone,"database-private-drafts");
    const local = await bytes(phone,()=>button(phone,"Export draft SQLite").click());
    expect(local.data.subarray(0,16).toString()).toBe("SQLite format 3\0");
    expect(local.data.includes("Private itinerary for Sunday")).toBe(true);
    const raw=await bytes(phone,()=>button(phone,"Export raw change").click());
    expect(raw.name.endsWith(".cbor")).toBe(true);
    expect(raw.data.length).toBeGreaterThan(50);
    await button(guest,"Close").click();
    await sync(guest);
    await app(guest);
    await button(guest,"Open trip planner").click();
    await sql(guest,"SELECT votes, notes FROM stops WHERE id='lake'");
    await expect(grid(guest).locator("td").first()).toHaveText("5");
    await expect(dialog(guest)).not.toContainText("Private itinerary");
    await expect(button(guest,"Review drafts")).toHaveCount(0);
  } finally {await phone.close(); await guest.close();}
});

test("concurrent primary-key moves follow one row, with typed choices and a single touch per update",async({page,browser,drive})=>{
  await register(page,drive.setup,"nell");
  const second=await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await app(page);
    await button(page,"New database").click();
    await field(page,"Database name").fill("Habitat survey");
    await field(page,"Schema SQL").fill(`CREATE TABLE samples (
  number INTEGER, place TEXT, count INTEGER, last_seen TEXT, edits INTEGER DEFAULT 0,
  PRIMARY KEY(place, number)
) WITHOUT ROWID;
CREATE TRIGGER touch AFTER UPDATE ON samples BEGIN
  UPDATE samples SET last_seen='Recorded', edits=edits+1 WHERE place=NEW.place AND number=NEW.number;
END;`);
    await button(page,"Check schema").click();
    await field(page,"Merge rule for samples.count").selectOption("counter");
    await field(page,"Merge rule for samples.edits").selectOption("counter");
    await button(page,"Create database").click();
    await sql(page,"INSERT INTO samples(number,place,count) VALUES(1,'Lake',3)");
    await expect(dialog(page)).toContainText("Transaction saved");
    await button(page,"Close").click();
    await sync(page);
    await pair(page,second,drive.origin,"nell");
    for(const p of [page, second]){
      await app(p);
      await dialog(p).locator(".db-row").filter({hasText:"Habitat survey"}).click();
      await button(p,"Review merge rules").click();
      await button(p,"Open database").click();
      await expect(grid(p)).toContainText("Lake");
    }
    await drive.stop();
    for (const [p,place,no] of [[page,"Wetlands",7],[second,"River",8]] as const) {
      await sql(p,"UPDATE samples SET number="+no+",place='"+place+"',count=count+1");
      await expect(dialog(p)).toContainText("Transaction saved");
    }
    await drive.start(false);
    for(const p of [page,second]){
      await dialog(p).getByRole("button",{name:/^Conflicts/}).click();
      await expect(button(p,"Use this key")).toHaveCount(2,{timeout:45000});
      const card=dialog(p).locator(".option").filter({hasText:"Wetlands"});
      await expect(card.locator(".field-label")).toHaveText(["place","number"]);
      await expect(card.locator("bdi")).toHaveText(["Wetlands","7"]);
    }
    await screenshot(page,"database-key-moves");
    const change=dialog(page).locator(".option").first();
    const expected=await change.locator("bdi").allTextContents();
    await change.getByRole("button",{name:"Use this key"}).click();
    for (const p of [page,second]){
      await expect(heading(p,"No unresolved conflicts")).toBeVisible();
      await sql(p,"SELECT place,number,count,last_seen,edits FROM samples");
      await expect(grid(p).locator("td")).toHaveText([...expected,"5","Recorded","3"]);
    }
    await screenshot(page,"database-key-resolved");
  }finally{await second.close();}
});

// Hold a real reply after it leaves the worker. The UI remains interactive.
async function controlRefresh(page: Page) {
  await inspectWorker(page);
  await page.addInitScript(()=>{
    const Base=window.Worker;
    window.Worker=class extends Base {
      private refresh?: number;
      postMessage(packet:WorkerMessage, options?:StructuredSerializeOptions|Transferable[]) {
        if("request" in packet && packet.request.op==="sql"){
          const {kind}=packet.request.action;
          if(kind==="refresh" && document.documentElement.dataset.refresh==="delay")this.refresh=packet.id;
          if(kind==="history" && document.documentElement.dataset.history==="fail"){
            const data={id:packet.id,error:"History unavailable"};
            queueMicrotask(()=>this.dispatchEvent(new MessageEvent("message",{data})));
            return;
          }
        }
        super.postMessage(packet,Array.isArray(options)?{transfer:options}:options);
      }
      constructor(...args: ConstructorParameters<typeof Worker>) {
        super(...args);
        this.addEventListener("message",event=>{
          if(this.refresh===undefined || event.data?.id!==this.refresh)return;
          this.refresh=undefined;
          event.stopImmediatePropagation();
          window.addEventListener("finish-refresh",()=>{
            this.dispatchEvent(new MessageEvent("message",{data:event.data}));
          },{once:true});
          document.documentElement.dataset.refresh="held";
        });
      }
    };
  });
}

test("an offline database action can finish during refresh and a late snapshot cannot undo it",async ({page,drive})=>{
  await controlRefresh(page);
  await register(page,drive.setup,"sora");
  await sample(page);
  await button(page,"Keep database offline").click();
  await expect(button(page,"Remove offline database")).toBeEnabled();
  await button(page,"Close").click();
  await sync(page);
  await page.evaluate(()=>{document.documentElement.dataset.refresh="delay";});
  await sample(page,false);
  await button(page,"Schema").click();
  await expect(page.locator("html")).toHaveAttribute("data-refresh","held");
  const remove=button(page,"Remove offline database");
  const keep=button(page,"Keep database offline");
  try {
    await expect(remove).toBeEnabled({timeout:2_000});
    await remove.click();
    await expect(keep).toBeEnabled();
    await expect(button(page,"Keep offline")).toBeEnabled();
  } finally {await page.evaluate(()=>window.dispatchEvent(new Event("finish-refresh")));}
  await expect(button(page,"Refresh database")).toBeEnabled();
  await expect(keep).toBeEnabled();
  await button(page,"Keep offline").click();
  await expect(remove).toBeEnabled();
  await expect(dialog(page).getByRole("region",{name:"Offline copy"})).toContainText("Available offline");
});

test("a database refresh during a click keeps the row editor and its confirmation in place",async ({page,drive})=>{
  await controlRefresh(page);
  await register(page,drive.setup,"klaas");
  await sample(page);
  await button(page,"Close").click();
  await sync(page);
  await page.evaluate(()=>{document.documentElement.dataset.refresh="delay";});
  await sample(page,false);
  await button(page,"Tables").click();
  await expect(page.locator("html")).toHaveAttribute("data-refresh","held");
  await button(page,"Edit row 1").click();
  const remove=button(page,"Delete row");
  const notice=dialog(page).getByText(/A refresh is waiting/);
  await remove.hover();
  await expect(notice).toBeHidden();
  const before=await remove.boundingBox();
  await page.mouse.down();
  try {
    await page.evaluate(()=>window.dispatchEvent(new Event("finish-refresh")));
    await expect(notice).toBeVisible();
    expect(await remove.boundingBox()).toEqual(before);
  } finally {await page.mouse.up();}
  await expect(button(page,"Confirm delete")).toBeVisible();
  await button(page,"Cancel").click();
  await expect(remove).toBeVisible();
  await button(page,"Cancel").click();
  await expect(button(page,"Edit row 1")).toBeVisible();
});

test("an unchanged database refresh keeps a history query clickable",async ({page,drive})=>{
  await controlRefresh(page);
  await register(page,drive.setup,"dara");
  await sample(page);
  await button(page,"Close").click();
  await sync(page);
  await page.evaluate(()=>{document.documentElement.dataset.refresh="delay";});
  await sample(page,false);
  await button(page,"History").click();
  await expect(page.locator("html")).toHaveAttribute("data-refresh","held");
  await expect(button(page,"Export this copy")).toBeEnabled();
  await field(page,"Historical query").fill("SELECT 42");
  const run=button(page,"Run query");
  await run.hover();
  await page.mouse.down();
  try {
    // Even a brief disabled state between press and release can swallow the click.
    const interrupted=await run.evaluateHandle(el=>{
      let changed=false;
      const observer=new MutationObserver(()=>{changed=true;});
      observer.observe(el,{attributes:true,attributeFilter:["disabled"]});
      window.dispatchEvent(new Event("finish-refresh"));
      return ()=>{observer.disconnect();return changed;};
    });
    await expect(button(page,"Refresh database")).toBeEnabled();
    expect(await interrupted.evaluate(check=>check())).toBe(false);
  } finally {await page.mouse.up();}
  await expect(grid(page).locator("td")).toHaveText(["42"]);
});

test("the history list can recover on refresh or retry without a new transaction",async ({page,drive})=>{
  await controlRefresh(page);
  await register(page,drive.setup,"lin");
  await sample(page);
  await button(page,"Close").click();
  await sync(page);
  await page.evaluate(()=>{document.documentElement.dataset.refresh="delay";});
  await sample(page,false);
  await expect(page.locator("html")).toHaveAttribute("data-refresh","held");
  const setFailure=(fail:boolean)=>page.evaluate(fail=>{
    document.documentElement.dataset.history=fail?"fail":"";
  },fail);
  const error=dialog(page).getByRole("alert");
  const first=dialog(page).getByRole("button",{name:/Initial copy/});
  await setFailure(true);
  await button(page,"History").click();
  await expect(error).toContainText("History unavailable");
  await setFailure(false);
  await page.evaluate(()=>window.dispatchEvent(new Event("finish-refresh")));
  await expect(first).toBeEnabled();
  await setFailure(true);
  await button(page,"Refresh database").click();
  await expect(error).toContainText("History unavailable");
  const retry=button(page,"Retry history");
  // A repeated failure must not remove and reannounce the alert.
  const notice=await error.evaluateHandle(el=>el);
  await retry.click();
  await expect(retry).toBeEnabled();
  expect(await notice.evaluate(el=>el.isConnected)).toBe(true);
  await setFailure(false);
  await retry.click();
  await expect(first).toBeEnabled();
  await expect(error).toHaveCount(0);
  await expect(grid(page)).toContainText("Lago di Braies");
});

test("a refresh between pressing and releasing New schema version keeps the draft open",async ({page,drive})=>{
  await controlRefresh(page);
  await register(page,drive.setup,"darya");
  await sample(page);
  await button(page,"Schema").click();
  const refresh=button(page,"Refresh database");
  const create=button(page,"New schema version");
  await expect(refresh).toBeEnabled();
  await create.hover();
  await page.mouse.down();
  try {
    // Start the same read as the refresh timer while the pointer is down.
    await expect.poll(()=>refresh.evaluate(el=>{
      const control=el as HTMLButtonElement;
      if(control.disabled)return false;
      document.documentElement.dataset.refresh="delay";
      control.click();
      return true;
    })).toBe(true);
    await expect(page.locator("html")).toHaveAttribute("data-refresh","held");
  } finally {await page.mouse.up();}
  const draft=field(page,"New schema SQL");
  try {
    await expect(draft).toBeVisible();
    await draft.fill("CREATE TABLE places(id TEXT PRIMARY KEY);");
  } finally {await page.evaluate(()=>window.dispatchEvent(new Event("finish-refresh")));}
  await expect(dialog(page).getByText(/A refresh is waiting/)).toBeVisible();
  await expect(draft).toHaveValue("CREATE TABLE places(id TEXT PRIMARY KEY);");
  await button(page,"Cancel migration").click();
  await expect(create).toBeEnabled();
  await expect(refresh).toBeEnabled();
});
