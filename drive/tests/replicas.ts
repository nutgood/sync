// A loopback-only load balancer for the shared metadata and S3 integration test.
// Both processes see exactly the same public origin. Do not record the
// requests, authentication headers or websocket frames.
import { randomBytes } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { createServer, request, type IncomingMessage } from "node:http";
import { join } from "node:path";
import type { Duplex } from "node:stream";
import { Instance } from "./fixtures";
import { Provider } from "./oidc-provider";
import { forwardUpgrade, loopbackPorts } from "./ports";

const postgres = process.env.DRIVE_TEST_CLUSTER_DATABASE_FILE;
const foundation = process.env.DRIVE_TEST_CLUSTER_FDB_FILE;
export const clusterBackend = foundation ? "FoundationDB" : postgres ? "PostgreSQL" : undefined;

export class Replicas {
  origin = "";
  readonly provider = new Provider();
  readonly key = randomBytes(32).toString("hex");
  readonly nodes: Instance[] = [];
  readonly ports: number[] = [];
  readonly hits = [0, 0];
  readonly sockets = [0, 0];
  private peers = new Set<Duplex>();
  private turn = 0;
  private available = new Set<number>();
  // Direct traffic for a test step, or alternate every HTTP request.
  target?: number;
  realtime?: number;
  splitLogin = true;

  private route(req: IncomingMessage, ws = false) {
    const forced = (ws ? this.realtime : undefined) ?? this.target;
    let i = forced ?? this.turn++ % 2;
    if (forced === undefined && this.splitLogin) {
      if (req.url?.endsWith("/oidc/start")) i = 0;
      if (req.url?.endsWith("/oidc/finish")) i = 1;
    }
    if (!this.available.has(i)) i = 1 - i;
    this.hits[i]++;
    return i;
  }
  private proxy = createServer((req, res) => {
    const i = this.route(req);
    const upstream = request({
      hostname: "127.0.0.1", port: this.ports[i],
      method: req.method, path: req.url, headers: req.headers,
    }, (response) => {
      res.writeHead(response.statusCode!, response.headers);
      response.on("error", () => res.destroy());
      response.pipe(res);
    });
    upstream.on("error", () => {
      if (!res.headersSent) res.writeHead(502).end();
      else res.destroy();
    });
    res.on("close", () => upstream.destroy());
    req.pipe(upstream);
  });

  async start(storageFile?: string) {
    if (!clusterBackend || (postgres && foundation)) throw new Error("Provide exactly one disposable cluster database");
    const config: NodeJS.ProcessEnv = {
      FSYNC_CLUSTER: "true",
      FSYNC_OIDC_REGISTRATION: "open",
      FSYNC_ADMIN_OIDC_USE_DRIVE: "true",
      FSYNC_ADMIN_OIDC_GROUPS: '["operators"]',
    };
    if (storageFile) config.FSYNC_STORAGE_FILE = storageFile;
    if (foundation) config.FSYNC_FDB_PREFIX = randomBytes(8).toString("hex");
    else config.FSYNC_DATABASE_URL_FILE = postgres;
    for (const [key, value] of Object.entries(process.env)) {
      if (key.startsWith("FSYNC_TEST_S3_")) config[key.replace("FSYNC_TEST_", "FSYNC_")] = value;
    }
    if (!config.FSYNC_S3_BUCKET || !config.FSYNC_S3_PREFIX) throw new Error("Supply dedicated test S3 settings");
    await this.provider.start();
    this.provider.allowAdmin = true;
    this.provider.override = {groups: ["operators"]};
    this.proxy.on("upgrade", (req, socket, head) => {
      const i = this.route(req, true);
      forwardUpgrade(this.ports[i], this.peers, req, socket, head)
        .once("connect", () => this.sockets[i]++);
    });
    await new Promise<void>((done, fail) => {
      this.proxy.once("error", fail);
      this.proxy.listen(0, "127.0.0.1", done);
    });
    const address = this.proxy.address();
    if (!address || typeof address === "string") throw new Error("Missing load balancer address");
    this.origin = "http://127.0.0.1:" + address.port;
    const ports = await loopbackPorts(foundation ? 4 : 2);
    for (let i = 0; i < 2; i++) {
      const node = new Instance(["--no-setup"], { ...config, DRIVE_PUBLIC_URL: this.origin, FSYNC_REPLICA_NAME: "api-0" + (i+1) });
      this.nodes.push(node);
      this.provider.configure(node);
      const secret = join(node.data, "operator");
      writeFileSync(secret, this.key, { mode: 0o600 });
      node.environment.FSYNC_ADMIN_TOKEN_FILE = secret;
      if (foundation) {
        // Both clients learn the same coordinators but rewrite their own copies.
        const file = join(node.data, "fdb.cluster");
        writeFileSync(file, readFileSync(foundation), { mode: 0o600 });
        node.environment.FSYNC_FDB_CLUSTER_FILE = file;
        node.environment.FSYNC_FDB_LIVE_ADDR = "127.0.0.1:" + ports[i + 2];
      }
      this.ports[i] = Number(ports[i]);
      await this.resume(i);
    }
  }

  async resume(i: number) {
    const node = this.nodes[i];
    node.origin = "http://127.0.0.1:" + this.ports[i];
    await node.start(false);
    this.available.add(i);
  }

  async stop(i: number, signal: "SIGTERM" | "SIGKILL" = "SIGTERM") {
    this.available.delete(i);
    await this.nodes[i].stop(signal);
  }

  async cleanup() {
    this.proxy.close();
    this.proxy.closeAllConnections();
    for (const peer of this.peers) peer.destroy();
    await Promise.all(this.nodes.map((node) => node.cleanup()));
    await this.provider.close();
  }
}
