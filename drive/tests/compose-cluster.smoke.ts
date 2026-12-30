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
  const [apiPort, webPort, bucketPort, monitorPort] = await loopbackPorts(4);
  const api = "http://127.0.0.1:" + apiPort;
  const site = "http://127.0.0.1:" + webPort;
  const admin = api + "/admin/api";
  const project = "sync-cluster-" + randomUUID();
  const root = resolve("..");
  const dir = mkdtempSync(join(tmpdir(), "drive-cluster-"));
  const store = join(dir, "object-store.json");
  const collector = randomBytes(32).toString("hex");
  const bare = {
    ...Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(DRIVE_|SYNC_|FSYNC_|COMPOSE_)/.test(k))),
    COMPOSE_DISABLE_ENV_FILE: "1", COMPOSE_PROJECT_NAME: project, DRIVE_PORT: apiPort,
  };
  const env = {
    ...bare, DRIVE_UI_PORT: webPort, DRIVE_PUBLIC_URL: site, FSYNC_PUBLIC_URL: api,
    SYNC_API_IMAGE: "sync-ci/sync:" + tag, DRIVE_WEB_IMAGE: "sync-ci/drive:" + tag, SYNC_API_REPLICAS: "1",
    SYNC_METRICS_TOKEN_FILE: join(dir, "collector"), SYNC_PROMETHEUS_PORT: monitorPort,
    FSYNC_S3_BUCKET: "test-ciphertext", FSYNC_S3_PREFIX: "test/files", FSYNC_S3_REGION: "us-east-1",
    FSYNC_S3_ENDPOINT: "https://objects:9000", FSYNC_S3_CA_FILE: "/run/sync/admin/s3-ca",
  };
  const config = ["compose", "-p", project, "-f", "compose.yaml", "-f", "deploy/compose/split.yaml",
    "-f", "deploy/compose/s3.yaml", "-f", "deploy/compose/cluster.yaml",
    "-f", "deploy/compose/metrics.yaml", "-f", "deploy/compose/prometheus.yaml", "-f", store];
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
    // The temporary directory is private. Allow the unprivileged API uid to read its mount.
    writeFileSync(env.SYNC_METRICS_TOKEN_FILE, collector + "\n");
    chmodSync(env.SYNC_METRICS_TOKEN_FILE, 0o444);
    writeFileSync(store, JSON.stringify({services:{
      drive: {ports:["127.0.0.1::9091"]}, // Each test replica gets its own loopback port.
      objects:{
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
    async function scrape(count: number) {
      const ids = compose("ps", "--status", "running", "--quiet", "drive").split("\n");
      expect(ids).toHaveLength(count);
      const reports = await Promise.all(ids.map(async id => {
        const address = run("docker", ["port", id, "9091/tcp"]);
        expect(address).toMatch(/^127\.0\.0\.1:\d+$/);
        const url = "http://" + address + "/metrics";
        expect((await request.get(url)).status()).toBe(401);
        const res = await request.get(url, {headers:{Authorization:"Bearer " + collector}});
        expect(res.status()).toBe(200);
        const data = await res.text();
        expect(data.includes(collector)).toBe(false);
        expect(data.includes("fsync_admitted 1\n")).toBe(true);
        expect(data.includes("fsync_postgres_pool_capacity ")).toBe(true);
        return data;
      }));
      expect(reports.filter(r => r.includes("fsync_worker_leader 1\n"))).toHaveLength(1);
      if (count === 1) run("sh", ["deploy/monitoring/check.sh", "--metrics"], reports[0]);
      return (name: string) => reports.reduce((n,r) => {
        const line = r.split("\n").find(l => l.startsWith(name + " "));
        if (!line) throw new Error("Missing metric " + name);
        return n + Number(line.slice(name.length + 1));
      }, 0);
    }
    await healthy(1);
    await scrape(1);
    const publicReply = await request.get(api + "/metrics");
    expect((await publicReply.text()).includes("fsync_admitted ")).toBe(false);
    const invite = await request.post(admin + "/invitations", {headers, data:{hours:1, label:"Cluster test"}});
    expect(invite.ok()).toBe(true);
    const link = (await invite.json()).url;
    expect(link.startsWith(site + "/#setup=")).toBe(true);
    const page = await browser.newPage();
    const recovery = await register(page, link, "casey");
    const gateway = () => compose("ps", "--status", "running", "--quiet", "gateway");
    const original = gateway();
    expect(original).not.toBe("");
    await test.step("add two APIs while a Drive tab is subscribed", async () => {
      await expect.poll(async () => (await scrape(1))("fsync_realtime_subscriptions"),
        {timeout:30000}).toBeGreaterThan(0);
      env.SYNC_API_REPLICAS = "3";
      up();
      expect(gateway()).toBe(original);
      await healthy(3);
      expect((await scrape(3))("fsync_realtime_subscriptions")).toBeGreaterThan(0);
    });
    async function collected(count: number) {
      // DNS discovery and scrape intervals are independent. A stopped target
      // may take two further scrapes to disappear from the query.
      const query = 'sum(up{job="sync"}) and on() (sum(fsync_worker_leader{job="sync"}) == 1)';
      await expect.poll(async () => {
        const res = await request.get("http://127.0.0.1:" + monitorPort + "/api/v1/query", {params:{query}, timeout:5000});
        expect(res.status()).toBe(200);
        return (await res.json()).data.result[0]?.value[1];
      }, {timeout:90000, intervals:[500,1000,2500]}).toBe(String(count));
    }
    await test.step("Prometheus sees all three API processes and one worker leader", () => collected(3));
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
      const sum = await scrape(2);
      expect(sum('fsync_http_received_bytes_total{operation="upload"}')).toBeGreaterThan(files[1][1].length);
      await collected(2);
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
    const sum = await scrape(3);
    expect(sum('fsync_http_sent_bytes_total{operation="download"}')).toBeGreaterThan(files[0][1].length + files[1][1].length);
    expect(sum('fsync_http_request_duration_seconds_count{operation="download"}')).toBeGreaterThan(0);
    await collected(3);

    // The helper must catch an existing S3 deployment even without its overrides.
    const backup = join(dir, "backup");
    const result = spawnSync("sh", ["deploy/compose/storage.sh", "backup", backup],
      {cwd:root, env:bare, encoding:"utf8", stdio:"pipe", timeout:30000});
    expect(result.status).toBe(1);
    expect(result.stderr.includes("uses S3")).toBe(true);
    expect(existsSync(backup)).toBe(false);
    await healthy(3);
    await test.step("reduce the pool to one API without replacing the gateway", async () => {
      env.SYNC_API_REPLICAS = "1";
      up();
      expect(gateway()).toBe(original);
      await healthy(1);
      await scrape(1);
    });
    expect((await request.delete(admin + "/session", {headers})).status()).toBe(204);
  } finally {
    if (existsSync(store)) {
      try { compose("down", "--volumes", "--remove-orphans"); }
      catch { console.warn("Clean up failed for temporary Compose project", project); }
    }
    rmSync(dir, {recursive:true, force:true});
  }
});
