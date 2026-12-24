// Explicit test-compose target only. Use two disposable projects, one
// public origin, and a new browser profile to rule out a local cache hit.
import { execFileSync } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { appendFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { action, add, button, bytes, field, heading, open, sync } from "./actions";
import { credentials, expect, register, test } from "./fixtures";
import { loopbackPort } from "./ports";
import { checkStorage } from "./storage-probe";

test("PostgreSQL 19, private admin rotation and a paired volume restore",async({browser,request})=>{
  const root=resolve("..");
  const temp=mkdtempSync(join(tmpdir(),"sync-restore-"));
  const archive=join(temp,"snapshot");
  const port=await loopbackPort();
  const origin="http://127.0.0.1:"+port;
  const source="sync-smoke-"+randomUUID();
  const target=source+"-restore";
  const tag=process.env.DRIVE_TEST_COMPOSE_TAG;
  const image=tag?"sync-ci/sync-host:"+tag:source+":test";
  function run(project:string,program:string,args:string[],extra:Record<string,string>={}) {
    // Never inherit an existing deployment's Compose configuration or secrets.
    const base=Object.fromEntries(Object.entries(process.env).filter(([key])=>!/^(FSYNC_|SYNC_|DRIVE_|COMPOSE_)/.test(key)));
    return execFileSync(program,args,{
      encoding:"utf8",cwd:root,maxBuffer:16*1024*1024,stdio:["ignore","pipe","pipe"],
      env:{...base,DRIVE_PUBLIC_URL:origin,DRIVE_PORT:port,COMPOSE_DISABLE_ENV_FILE:"1",
        COMPOSE_PROJECT_NAME:project,SYNC_IMAGE:image,...extra},
    }).trim();
  }
  const compose=(project:string,...args:string[])=>run(project,"docker",["compose","--project-name",project,"-f",resolve(root,"compose.yaml"),...args]);
  const storage=(project:string,operation:string)=>run(project,"sh",["deploy/compose/storage.sh",operation,archive]);
  const up=(project:string)=>compose(project,"up","--no-build","-d","--wait","--wait-timeout","150");
  const key=(project:string)=>compose(project,"exec","-T","drive","cat","/run/sync/admin/token");
  const admin=async (credential:string)=>{
    const response=await request.post(origin+"/admin/api/login",{headers:{Authorization:"Bearer "+credential}});
    return response.status();
  };
  try{
    if(tag) run(source,"docker",["image","inspect",image]);
    else compose(source,"build");
    up(source);
    const operator=key(source);
    expect(/^[a-f0-9]{64}$/.test(operator)).toBe(true);
    await checkStorage(request,origin,operator,false);
    expect(compose(source,"exec","-T","drive","id","-u")).toBe("10001");
    compose(source,"exec","-T","drive","test","!","-r","/run/sync/postgres/password");
    const sql=(query:string)=>compose(source,"exec","-T","--user","postgres","postgres","psql","-XAtq","-d","sync","-c",query);
    expect(sql("SHOW server_version_num")).toMatch(/^19\d{4}$/);
    expect(sql("SELECT rolsuper,rolcreatedb,rolcreaterole,rolreplication FROM pg_roles WHERE rolname='sync'")).toBe("f|f|f|f");
    const invite=compose(source,"exec","-T","drive","drive","invite");
    expect(invite.startsWith(origin+"/#setup=")).toBe(true);
    const page=await browser.newPage();
    const recovery=await register(page,invite,"casey");
    const data=randomBytes(1_250_000);
    const name="Field sample.bin";
    await add(page,name,data,"application/octet-stream");
    await sync(page);
    await page.close();
    expect(compose(source,"logs","--no-color").includes(operator)).toBe(false);
    expect(compose(source,"logs","--no-color").includes(invite)).toBe(false);

    compose(source,"run","-T","--rm","--no-deps","init","rotate-admin");
    compose(source,"restart","drive");
    up(source);
    expect(await admin(operator)).toBe(401);
    const current=key(source);
    expect(await admin(current)).toBe(200);
    const original=compose(source,"ps","--quiet","drive");
    storage(source,"backup");
    expect(compose(source,"ps","--quiet","drive")).toBe(original);
    expect(run(source,"docker",["inspect","-f","{{.State.Health.Status}}",original])).toBe("healthy");
    expect((await request.get(origin+"/readyz")).status()).toBe(200);
    expect(()=>storage(source,"restore")).toThrow(/running/);
    compose(source,"stop");
    expect(()=>storage(source,"restore")).toThrow(/database contains objects/);

    storage(target,"restore");
    up(target);
    expect(await admin(current)).toBe(401);
    await checkStorage(request,origin,key(target),false);
    const fresh=await browser.newPage();
    await fresh.goto(origin);
    await credentials(fresh,"casey",false);
    await button(fresh,"Use recovery key").click();
    await field(fresh,"Recovery key").fill(recovery);
    await button(fresh,"Recover access").click();
    await expect(heading(fresh,"My drive")).toBeVisible();
    await expect(open(fresh,name)).toBeVisible();
    const result=await bytes(fresh,()=>action(fresh,name,"Download"));
    expect(result.data.equals(data)).toBe(true);
    await fresh.close();

    // This disposable target has finished the restore check. A different
    // well-formed marker must keep the backup incomplete and the API offline.
    compose(target,"exec","-T","drive","sh","-ec","head -c 32 /dev/zero > /app/drive-data/postgres-volume");
    const wrong=join(temp,"wrong-volume");
    expect(()=>run(target,"sh",["deploy/compose/storage.sh","backup",wrong],
      {SYNC_BACKUP_KEEP_STOPPED:"true"})).toThrow(/do not match/);
    expect(compose(target,"ps","--status","running","--quiet","drive")).toBe("");
    expect(()=>run(target,"sh",["deploy/compose/storage.sh","restore",wrong])).toThrow(/Incomplete backup/);

    appendFileSync(join(archive,"metadata.dump"),"invalid");
    expect(()=>storage(source,"restore")).toThrow(/checksum mismatch/);
  }finally{
    for (const project of [target,source]) {
      try { compose(project,"down","--volumes","--remove-orphans"); }
      catch { console.warn("Cleanup failed for test project",project); }
    }
    if(!tag) {
      try {run(source,"docker",["image","rm",image]);} catch { /* an early build failure may leave no image */ }
    }
    rmSync(temp,{recursive:true,force:true});
  }
});
