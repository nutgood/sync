// Explicit test-helm target only. Every resource used by the test is in
// a new namespace on the selected disposable kind cluster.
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { action, add, button, bytes, field, heading, open, screenshot, sync } from "./actions";
import { credentials, expect, register, test } from "./fixtures";
import { loopbackPort } from "./ports";
import { checkStorage } from "./storage-probe";

test("PostgreSQL 19 cold start, primary replacement, restore and Drive recovery", async ({browser,request}) => {
  const context = process.env.DRIVE_TEST_KIND_CONTEXT;
  if (!context || !/^kind-[a-z0-9-]+$/.test(context)) throw new Error("Select a disposable kind context");
  const ns = "sync-smoke-" + randomUUID();
  const port = await loopbackPort();
  const origin = "http://127.0.0.1:" + port;
  const image = process.env.DRIVE_TEST_HELM_IMAGE ?? "sync-host:local";
  if (!/^[a-z0-9._/-]+:[\w.-]+$/.test(image)) throw new Error("Load a local repository:tag in kind");
  const [repository,tag] = image.split(":");
  const run = (tool: string, ...args: string[]) => execFileSync(tool,args,{
    encoding:"utf8",stdio:["ignore","pipe","pipe"],timeout:540_000
  }).trim();
  const kube = ["--context",context,"-n",ns];
  const kubectl = (...args: string[]) => run("kubectl",...kube,...args);
  const helm = (...args: string[]) => run("helm",...args,"--kube-context",context,"-n",ns);
  const cluster = "cluster.postgresql.cnpg.io/drive-sync-db";
  const primary = () => kubectl("get",cluster,"-o","jsonpath={.status.currentPrimary}");
  const sql = (query: string) => kubectl("exec",primary(),"-c","postgres","--",
    "psql","-XAtq","-d","sync","-U","postgres","-c",query);
  const inDrive = (...args: string[]) => kubectl("exec","deploy/drive-sync","-c","drive","--",...args);
  let forward: ChildProcess | undefined;
  const online = async () => {
    try { return (await request.get(origin + "/readyz",{timeout:5000})).ok(); }
    catch { return false; }
  };
  // Refuse to reuse a namespace, even on an interrupted test run.
  kubectl("create","namespace",ns);
  try {
    kubectl("label","namespace",ns,"pod-security.kubernetes.io/enforce=restricted");
    const chart = resolve("../charts/sync");
    const settings = ["--wait","--timeout","8m",
      "--set-string","image.repository="+repository,"--set-string","image.tag="+tag,
      "--set-string","publicUrl="+origin,"--set","persistence.size=1Gi","--set","database.cnpg.storage.size=2Gi"];
    helm("install","drive",chart,...settings);
    kubectl("wait","--for=condition=Ready",cluster,"--timeout=5m");
    helm("test","drive","--logs");
    const app = () => kubectl("get","pods","-l","app.kubernetes.io/component=drive",
      "-o","jsonpath={.items[0].metadata.uid}/{.items[0].status.containerStatuses[0].restartCount}");
    const original = app();
    expect(original).toMatch(/\/0$/);
    expect(sql("SHOW server_version_num")).toMatch(/^19\d{4}$/);
    expect(sql("SHOW synchronous_standby_names")).toContain("ANY 1");
    expect(sql("SELECT bool_and(ssl) FROM pg_stat_ssl JOIN pg_stat_activity USING (pid) WHERE usename='sync'")).toBe("t");
    async function connect(deployment: string) {
      forward = spawn("kubectl",[...kube,"port-forward","--address=127.0.0.1","svc/"+deployment,port+":8080"],
        {stdio:"ignore"});
      await expect.poll(online,{timeout:30_000}).toBe(true);
    }
    await connect("drive-sync");
    const operatorKey=()=>inDrive("cat","/data/operator/token");
    await checkStorage(request,origin,operatorKey(),true);
    const invite = inDrive("drive","--data","/data/sync","invite");
    expect(invite.startsWith(origin+"/#setup=")).toBe(true);
    const page = await browser.newPage();
    const recovery = await register(page,invite,"casey");
    const data = randomBytes(1_250_000);
    const name = "Field sample.bin";
    await add(page,name,data,"application/octet-stream");
    await sync(page);
    const leader = primary();
    expect(leader).toMatch(/^drive-sync-db-[1-9]\d*$/);
    kubectl("delete","pod",leader,"--wait=false");
    await expect.poll(() => {
      const current = primary();
      return current !== leader && /^drive-sync-db-[1-9]\d*$/.test(current);
    },{timeout:180_000,intervals:[1000,2000]}).toBe(true);
    kubectl("wait","--for=condition=Ready",cluster,"--timeout=5m");
    await expect.poll(online,{timeout:90_000}).toBe(true);
    expect(app()).toBe(original);
    await checkStorage(request,origin,operatorKey(),true);
    await add(page,"After failover.txt","Recorded on the new primary.");
    await sync(page);
    await page.close();

    async function verify(screen: string) {
      const fresh = await browser.newPage();
      await fresh.goto(origin);
      await credentials(fresh,"casey",false);
      await button(fresh,"Use recovery key").click();
      await field(fresh,"Recovery key").fill(recovery);
      await button(fresh,"Recover access").click();
      await expect(heading(fresh,"My drive")).toBeVisible();
      await expect(open(fresh,"After failover.txt")).toBeVisible();
      await expect(open(fresh,name)).toBeVisible();
      const result = await bytes(fresh,()=>action(fresh,name,"Download"));
      expect(result.data.equals(data)).toBe(true);
      await sync(fresh);
      await screenshot(fresh,screen);
      await fresh.close();
    }
    await verify("helm-recovery");
    forward?.kill();
    const temp = mkdtempSync(resolve(tmpdir(),"sync-helm-"));
    const storage = (command: string, deployment: string) => run("sh",resolve("../deploy/helm/storage.sh"),
      command,resolve(temp,"snapshot"),context,ns,deployment);
    const maintenance = (name: string, enabled: boolean) =>
      helm("upgrade",name,chart,"--reuse-values","--set","maintenance="+enabled,"--wait","--timeout","5m");
    try {
      expect(()=>storage("backup","drive-sync")).toThrow(/maintenance=true/);
      maintenance("drive",true);
      storage("backup","drive-sync");
      expect(()=>storage("restore","drive-sync")).toThrow(/database contains objects/);
      helm("install","restored",chart,...settings,"--set","maintenance=true","--set","database.cnpg.instances=1");
      storage("restore","restored-sync");
      maintenance("restored",false);
      helm("test","restored","--logs");
      await connect("restored-sync");
      await verify("helm-restore");
    } finally {
      rmSync(temp,{recursive:true,force:true});
    }
  } finally {
    forward?.kill();
    kubectl("delete","namespace",ns,"--wait=false");
  }
});
