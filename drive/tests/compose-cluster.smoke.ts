// Run on demand with Docker Compose, OpenSSL and curl. Creates a separate
// TLS object store, network, database, volumes and browser profiles.
// No external bucket, credentials or existing deployment are accepted.
import { spawnSync } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import type { ReplicasSample } from "../src/admin/api";
import { action, add, button, bytes, field, heading, open, sync } from "./actions";
import { credentials, expect, register, test } from "./fixtures";
import { loopbackPorts } from "./ports";

const rustfs = "rustfs/rustfs:1.1.0@sha256:2b7ab5b97481d4670de29826b09999ec809ad94e1825cec39642023477742620";

test("split Drive survives losing the elected API behind HAProxy", async ({browser, request}) => {
  const tag = process.env.DRIVE_TEST_COMPOSE_TAG;
  test.skip(!tag, "Build the runtime images and set DRIVE_TEST_COMPOSE_TAG to their local tag");
  const [apiPort, webPort, bucketPort] = await loopbackPorts(3);
  const api = "http://127.0.0.1:" + apiPort;
  const site = "http://127.0.0.1:" + webPort;
  const admin = api + "/admin/api";
  const project = "sync-cluster-" + randomUUID();
  const root = resolve("..");
  const dir = mkdtempSync(join(tmpdir(), "drive-cluster-"));
  const store = join(dir, "object-store.json");
  const bare = {
    ...Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(DRIVE_|SYNC_|FSYNC_|COMPOSE_)/.test(k))),
    COMPOSE_DISABLE_ENV_FILE: "1", COMPOSE_PROJECT_NAME: project, DRIVE_PORT: apiPort,
  };
  const env = {
    ...bare, DRIVE_UI_PORT: webPort, DRIVE_PUBLIC_URL: site, FSYNC_PUBLIC_URL: api,
    SYNC_API_IMAGE: "sync-ci/sync:" + tag, DRIVE_WEB_IMAGE: "sync-ci/drive:" + tag, SYNC_API_REPLICAS: "1",
    FSYNC_S3_BUCKET: "test-ciphertext", FSYNC_S3_PREFIX: "test/files", FSYNC_S3_REGION: "us-east-1",
    FSYNC_S3_ENDPOINT: "https://objects:9000", FSYNC_S3_CA_FILE: "/run/sync/admin/s3-ca",
  };
  const config = ["compose", "-p", project, "-f", "compose.yaml", "-f", "deploy/compose/split.yaml",
    "-f", "deploy/compose/s3.yaml", "-f", "deploy/compose/cluster.yaml", "-f", store];
  function run(program: string, args: string[], input?: string) {
    const result = spawnSync(program, args, { cwd: root, env, input, encoding: "utf8", stdio: "pipe",
      maxBuffer: 16 * 1024 * 1024, timeout: 900_000 });
    if (result.error) throw result.error;
    // Secrets, session tokens and invitation URLs must stay out of test reports.
    if (result.status !== 0) {
      const step = program === "docker" ? args[config.length] || args[0] : args[0];
      throw new Error(program + " " + step + " failed with status " + result.status);
    }
    return result.stdout.trim();
  }
  const compose = (...args: string[]) => run("docker", [...config, ...args]);
  const up = () => compose("up", "--no-build", "-d", "--wait", "--wait-timeout", "150");
  const tls = join(dir, "tls");
  function provision() {
    for (const image of [env.SYNC_API_IMAGE, env.DRIVE_WEB_IMAGE]) run("docker", ["image", "inspect", image]);
    const ca = join(dir, "ca.crt"), caKey = join(dir, "ca.key"), csr = join(dir, "server.csr");
    const extensions = join(dir, "extensions"), key = join(tls, "rustfs_key.pem");
    const access = randomBytes(12).toString("hex"), secret = randomBytes(24).toString("hex");
    const settings = join(dir, "rustfs.env");
    mkdirSync(tls, {mode: 0o755});
    const options = ["-newkey", "rsa:2048", "-nodes"];
    run("openssl", ["req", "-x509", ...options, "-keyout", caKey, "-out", ca, "-days", "2",
      "-subj", "/CN=Test authority", "-addext", "basicConstraints=critical,CA:TRUE"]);
    run("openssl", ["req", ...options, "-keyout", key, "-out", csr, "-subj", "/CN=objects"]);
    writeFileSync(extensions, "basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:objects,IP:127.0.0.1\n");
    run("openssl", ["x509", "-req", "-days", "1", "-CA", ca, "-CAkey", caKey, "-CAcreateserial",
      "-in", csr, "-out", join(tls, "rustfs_cert.pem"), "-extfile", extensions]);
    // Only this private directory and the unprivileged RustFS test container see the leaf key.
    chmodSync(tls, 0o755);
    for (const name of ["rustfs_key.pem", "rustfs_cert.pem"]) chmodSync(join(tls, name), 0o444);
    writeFileSync(settings, "RUSTFS_ACCESS_KEY=" + access + "\nRUSTFS_SECRET_KEY=" + secret + "\n", {mode:0o600});
    writeFileSync(store, JSON.stringify({services:{objects:{
      image: rustfs, env_file: [settings], ports: ["127.0.0.1:" + bucketPort + ":9000"],
      environment: {RUSTFS_CONSOLE_ENABLE:"false", RUSTFS_VOLUMES:"/data", RUSTFS_TLS_PATH:"/keys"},
      tmpfs: ["/data:rw,mode=0700,uid=10001,gid=10001,size=1g"],
      volumes: [{type:"bind", source:tls, target:"/keys", read_only:true}],
    }}}));
    compose("up", "--no-build", "-d", "objects");
    const local = "https://127.0.0.1:" + bucketPort;
    const curl = ["-q", "--noproxy", "*", "--cacert", ca, "--max-time", "5", "--fail", "--silent"];
    run("curl", [...curl, "--retry", "35", "--retry-all-errors", "--retry-delay", "1", local + "/health"]);
    run("curl", [...curl, "--aws-sigv4", "aws:amz:us-east-1:s3", "--config", "-", "-X", "PUT",
      local + "/" + env.FSYNC_S3_BUCKET], 'user = "' + access + ':' + secret + '"\n');
    for (const [name,value] of [["s3-access-key-id",access], ["s3-secret-access-key",secret], ["s3-ca",readFileSync(ca,"utf8")]]) {
      run("docker", [...config, "run", "--rm", "-T", "--no-deps", "init", name], value);
    }
  }

  try {
    await test.step("bootstrap one API with a private TLS bucket", async () => { provision(); up(); });
    const key = compose("exec", "-T", "drive", "cat", "/run/sync/admin/token");
    const login = await request.post(admin + "/login", {headers:{Authorization:"Bearer " + key}});
    expect(login.status()).toBe(200);
    const headers = {Authorization:"Bearer " + (await login.json()).session};
    async function nodes() {
      const response = await request.get(admin + "/replicas", {headers, timeout:5000});
      expect(response.status()).toBe(200);
      return (await response.json() as ReplicasSample).nodes;
    }
    async function healthy(count: number) {
      await expect.poll(async () => {
        const rows = await nodes();
        return [rows.length, rows.filter(n => n.sample?.name && n.ageMs !== null && n.ageMs <= 10000).length,
          rows.filter(n => n.leader).length];
      }, {timeout:45000}).toEqual([count, count, 1]);
    }
    await healthy(1);
    env.SYNC_API_REPLICAS = "3";
    up();
    await healthy(3);
    const invite = await request.post(admin + "/invitations", {headers, data:{hours:1, label:"Cluster test"}});
    expect(invite.ok()).toBe(true);
    const link = (await invite.json()).url;
    expect(link.startsWith(site + "/#setup=")).toBe(true);
    const page = await browser.newPage();
    const recovery = await register(page, link, "casey");
    const files: [string,Buffer][] = [
      ["Before handoff.bin", randomBytes(7_300_007)], ["After handoff.bin", randomBytes(1_250_017)],
    ];
    async function upload([name,data]: [string,Buffer]) {
      await add(page, name, data, "application/octet-stream");
      await sync(page);
    }
    await upload(files[0]);
    await page.reload();
    await expect(open(page,files[0][0])).toBeVisible();

    await test.step("stop just this project's leader and write through the two survivors", async () => {
      const name = (await nodes()).find(n => n.leader)?.sample?.name;
      const ids = compose("ps", "--status", "running", "--quiet", "drive").split("\n");
      expect(ids).toHaveLength(3);
      const leader = ids.find(id => run("docker", ["inspect", "-f", "{{.Config.Hostname}}", id]) === name);
      if (!leader) throw new Error("Elected API is missing from this project");
      run("docker", ["stop", "-t", "30", leader]);
      await healthy(2);
      expect((await nodes()).some(n => n.sample?.name === name)).toBe(false);
      await upload(files[1]);
      await page.close();
      run("docker", ["start", leader]);
      await healthy(3);
    });

    const fresh = await browser.newPage();
    await fresh.goto(site);
    await credentials(fresh, "casey", false);
    await button(fresh, "Use recovery key").click();
    await field(fresh, "Recovery key").fill(recovery);
    await button(fresh, "Recover access").click();
    await expect(heading(fresh, "My drive")).toBeVisible();
    for (const [name, data] of files) {
      await expect(open(fresh,name)).toBeVisible();
      const saved = await bytes(fresh, () => action(fresh,name,"Download"));
      expect(saved.data.equals(data)).toBe(true);
    }
    await fresh.close();

    // The helper must catch an existing S3 deployment even without its overrides.
    const backup = join(dir, "backup");
    const result = spawnSync("sh", ["deploy/compose/storage.sh", "backup", backup],
      {cwd:root, env:bare, encoding:"utf8", stdio:"pipe", timeout:30000});
    expect(result.status).toBe(1);
    expect(result.stderr.includes("uses S3")).toBe(true);
    expect(existsSync(backup)).toBe(false);
    await healthy(3);
    expect((await request.delete(admin + "/session", {headers})).status()).toBe(204);
  } finally {
    if (existsSync(store)) {
      try { compose("down", "--volumes", "--remove-orphans"); }
      catch { console.warn("Clean up failed for temporary Compose project", project); }
    }
    rmSync(dir, {recursive:true, force:true});
  }
});
