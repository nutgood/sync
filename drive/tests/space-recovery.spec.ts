// Only run by scripts/test-space-recovery.py with a new PostgreSQL database
// and a disposable loopback bucket. No real account or endpoint is involved.
import { randomBytes } from "node:crypto";
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer, request as forward } from "node:http";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { action, add, approvePair, button, bytes, dialog, field, heading, open, sync } from "./actions";
import { expect, finishSetup, readableHome, openSetup, test } from "./fixtures";
import { clusterBackend, Replicas } from "./replicas";

// Finish one real S3 PUT but hold back its HTTP response. The test stops
// the publisher in that exact window, before it can persist a receipt.
async function publicationGate(dir:string) {
  const port = /^http:\/\/127\.0\.0\.1:(\d+)$/.exec(process.env.FSYNC_TEST_S3_ENDPOINT ?? "")?.[1];
  if (!port || process.env.FSYNC_TEST_S3_BUCKET !== "drill-test" ||
      process.env.FSYNC_TEST_S3_PREFIX !== "testing") throw Error("Expected the loopback drill bucket");
  let reached = false;
  const gate = createServer((req, res) => {
    const upstream = forward({
      hostname: "127.0.0.1", port, method: req.method, path: req.url, headers: req.headers,
    }, response => {
      const status = response.statusCode!;
      if (!reached && req.method === "PUT" && status >= 200 && status < 300 &&
          req.url?.split("?",1)[0].endsWith("/files/Handoff.txt")) {
        reached = true;
        response.resume();
        return;
      }
      res.writeHead(status, response.headers);
      response.on("error", () => res.destroy());
      response.pipe(res);
    });
    upstream.on("error", () => res.destroy());
    res.on("close", () => upstream.destroy());
    req.pipe(upstream);
  });
  await new Promise<void>((ok, fail)=>{
    gate.once("error", fail);
    gate.listen(0,"127.0.0.1",ok);
  });
  const bound = gate.address();
  if (!bound || typeof bound === "string") throw Error("Missing test bucket endpoint");
  const config = join(dir,"pools.toml");
  writeFileSync(config, [
    "[defaults]",
    'plaintext = {pool="library", layout="native"}',
    'e2ee = {pool="library", layout="native"}',
    "[pools.library]",
    'driver="s3"',
    "[pools.library.config]",
    'bucket="drill-test"',
    'region="us-east-1"',
    'prefix="paired"',
    'allow_http=true',
    'endpoint="http://127.0.0.1:'+bound.port+'"',
    'access_key_id_file='+JSON.stringify(process.env.FSYNC_TEST_S3_ACCESS_KEY_ID_FILE),
    'secret_access_key_file='+JSON.stringify(process.env.FSYNC_TEST_S3_SECRET_ACCESS_KEY_FILE),
  ].join("\n"), {flag:"wx",mode:0o600});
  return {
    config, reached:()=>reached,
    close() { gate.close(); gate.closeAllConnections(); },
  };
}

async function verify(page:Page, name:string, expected:Buffer) {
  await expect(open(page,name)).toBeVisible({timeout:40_000});
  const copy = await bytes(page,()=>action(page,name,"Download"),45_000);
  expect(copy.data.equals(expected)).toBe(true);
}

test("a new publisher takes over an unacknowledged S3 write and a paired restore survives a cold start",
  async ({page, browser, request})=>{
    const dir=process.env.DRIVE_TEST_SPACE_RECOVERY;
    test.skip(!dir,"Run scripts/test-space-recovery.py");
    expect(readableHome).toBe(true);
    expect(clusterBackend).toBe("PostgreSQL");
    test.setTimeout(420_000);
    const fixture=dir!;
    const stage=async (name:string)=>{
      writeFileSync(join(fixture,name+".requested"),"",{flag:"wx"});
      await expect.poll(()=>existsSync(join(fixture,name+".done")),{timeout:90_000}).toBe(true);
    };
    const replicas=new Replicas();
    const gate=await publicationGate(fixture);
    const original=randomBytes(1_234_567);
    const secret=randomBytes(1_567_890);
    const handoff=Buffer.from("Write acknowledged only by S3");
    const imported=Buffer.from("Recovered by the second publisher");
    const publication=page.locator(".publication button");
    const published=()=>expect(publication).toContainText("Published",{timeout:50_000});
    try {
      await replicas.start(gate.config);
      const url=replicas.origin;
      const api=url+"/admin/api";
      const session=await request.post(api+"/login",{headers:{Authorization:"Bearer "+replicas.key}});
      expect(session.status()).toBe(200);
      const headers={Authorization:"Bearer "+(await session.json()).session};
      async function leader(index:number) {
        replicas.target=index;
        const res=await request.get(api+"/summary",{headers});
        expect(res.status()).toBe(200);
        return (await res.json()).host.workerLeader as boolean;
      }
      await test.step("publish a readable home and an opaque vault through both API replicas",async()=>{
        await openSetup(page,url);
        await button(page,"Continue with Northwind").click();
        await finishSetup(page);
        await add(page,"Original.bin",original,"application/octet-stream");
        await sync(page);
        await expect(publication).toContainText("Review access");
        await publication.click();
        await button(page,"Allow external access").click();
        await published();
        await button(page,"New space").click();
        await field(page,"Space name").fill("Vault");
        await dialog(page).locator("input[value=e2ee]").check();
        await button(page,"Create encrypted space").click();
        await expect(heading(page,"Vault")).toBeVisible();
        await add(page,"Confidential.bin",secret,"application/octet-stream");
        await sync(page);
        await published();
        await button(page,"My drive").first().click();
        await expect(open(page,"Original.bin")).toBeVisible();
        expect(replicas.hits.every(n=>n>10)).toBe(true);
      });
      await test.step("lose the original leader while the publication is in flight",async()=>{
        const roles=async()=>[await leader(0),await leader(1)];
        await expect.poll(roles).toContain(true);
        const active=await roles();
        expect(active.filter(Boolean)).toHaveLength(1);
        const old=active.indexOf(true);
        const next=1-old;
        replicas.target=next;
        await add(page,"Handoff.txt",handoff);
        await sync(page);
        await expect.poll(gate.reached,{timeout:30_000}).toBe(true);
        const start=performance.now();
        await replicas.stop(old,"SIGKILL");
        await expect.poll(()=>leader(next),{timeout:30_000}).toBe(true);
        const leaderMs=Math.round(performance.now()-start);
        await stage("external");
        await expect(open(page,"External.txt")).toBeVisible({timeout:175_000});
        await published();
        const recoveryMs=Math.round(performance.now()-start);
        await verify(page,"External.txt",imported);
        await verify(page,"Handoff.txt",handoff);
        await replicas.resume(old);
        replicas.target=undefined;
        console.log("Publisher takeover",JSON.stringify({leaderMs,recoveryMs}));
      });
      await test.step("restore PostgreSQL and the matching bucket with no writer cache",async()=>{
        await page.context().setOffline(true);
        await Promise.all([replicas.stop(0),replicas.stop(1)]);
        await stage("restore");
        for (const node of replicas.nodes) {
          rmSync(join(node.data,"native-replicas"),{recursive:true,force:true});
        }
        const ids=JSON.parse(readFileSync(join(fixture,"spaces.json"),"utf8"));
        for (const [space,count] of [[ids.home,3],[ids.vault,1]] as const) {
          expect(space).toMatch(/^[0-9a-f]{32}$/);
          const review=await replicas.nodes[0].verifyNativeRestore(space);
          expect(review.files).toBe(count);
          expect(review.rebind_required).toBe(false);
          expect(review.revision).toBeGreaterThan(0);
        }
        await replicas.resume(0);
        await replicas.resume(1);
        await page.context().setOffline(false);
        await page.reload();
        await expect(heading(page,"My drive")).toBeVisible({timeout:40_000});
        await published();
        await stage("edit");
        await expect(open(page,"Restored.txt")).toBeVisible({timeout:45_000});
        await published();
      });
      await test.step("download each file in a newly approved browser",async()=>{
        const fresh=await browser.newPage();
        try {
          await openSetup(fresh,url);
          await button(fresh,"Continue with Northwind").click();
          await approvePair(page,fresh);
          await verify(fresh,"Original.bin",original);
          await verify(fresh,"Handoff.txt",handoff);
          await verify(fresh,"External.txt",imported);
          await verify(fresh,"Restored.txt",Buffer.from("Created after restoring the pair"));
          await button(fresh,"Vault").click();
          await verify(fresh,"Confidential.bin",secret);
        } finally {await fresh.close();}
      });
    } finally {
      await replicas.cleanup();
      gate.close();
    }
  });
