// An isolated Compose project. Never borrow accounts, credentials, environment
// settings, databases or volumes from an existing installation.
import { spawnSync } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { loopbackPort } from "./ports";

function execute(program: string, args: string[], cwd: string, input?: string, failure = false) {
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([k]) => !/^(DRIVE_|SYNC_|FSYNC_|COMPOSE_)/.test(k)),
  );
  const result = spawnSync(program, args, {
    cwd,
    encoding: "utf8",
    timeout: 180_000,
    stdio: ["pipe", "pipe", "pipe"],
    input,
    env: { ...env, COMPOSE_DISABLE_ENV_FILE: "1" },
  });
  if (result.error) throw result.error;
  if (result.status === null || (result.status !== 0) !== failure) {
    // No unfiltered child output or bearer links in browser reports.
    throw new Error(program + " returned unexpected status " + result.status);
  }
  return (failure ? result.stderr : result.stdout).trim();
}

export async function createStack(native = false, testAdmin = false) {
  const service = resolve(process.env.DRIVE_SERVICE_BIN || "../target/release/fsync-service");
  const image = process.env.DRIVE_DEMO_IMAGE || "sync-host:local";
  if (!/^[a-z0-9._/-]+:[\w.-]+$/.test(image)) throw new Error("Use a locally built repository:tag");
  const port = await loopbackPort();
  const authPort = await loopbackPort();
  const callbackPort = await loopbackPort();
  if (new Set([port, authPort, callbackPort]).size !== 3)
    throw new Error("Could not allocate distinct ports");
  const origin = "http://127.0.0.1:" + port;
  const issuer = "http://127.0.0.1:" + authPort + "/dex";
  const project = "sync-recording-" + randomUUID();
  const dir = mkdtempSync(join(tmpdir(), "sync-recording-"));
  const config = join(dir, "identity.json");
  const secret = join(dir, "client-secret");
  const password = randomBytes(24).toString("hex");
  const email = "alex@example.org";
  const override = join(dir, "compose.demo.yaml");
  const compose = (...args: string[]) =>
    execute(
      "docker",
      ["compose", "--project-name", project, "-f", resolve("../compose.yaml"), "-f", override, ...args],
      dir,
    );

  function setup() {
    const hash = execute("mkpasswd", ["--method=bcrypt", "--rounds=12", "--stdin"], dir, password + "\n");
    const clientSecret = randomBytes(32).toString("hex");
    writeFileSync(
      config,
      JSON.stringify({
        issuer,
        storage: { type: "memory" },
        web: { http: "0.0.0.0:" + authPort },
        oauth2: { skipApprovalScreen: true, responseTypes: ["code"] },
        enablePasswordDB: true,
        staticClients: [
          {
            id: "drive",
            name: "Drive",
            secret: clientSecret,
            redirectURIs: [
              origin + "/drive/oidc/callback",
              ...(testAdmin ? [origin + "/admin/oidc/callback", origin + "/fixture"] : []),
            ],
          },
          ...(native
            ? ["Trails", "Books"].map((name) => ({
                name,
                id: name.toLowerCase() + "-cli",
                public: true,
                redirectURIs: ["http://127.0.0.1:" + callbackPort + "/fsync/oidc/callback"],
              }))
            : []),
        ],
        staticPasswords: [{ email, username: "Alex", userID: randomUUID(), hash }],
      }),
      { mode: 0o600 },
    );
    writeFileSync(secret, clientSecret);
    // Only this private 0700 directory and the non-root container see the file.
    chmodSync(secret, 0o444);
    // The app and provider share a network namespace so the browser and the
    // server reach the same loopback issuer, without a public port or DNS.
    writeFileSync(
      override,
      `services:
  init:
    image: ${image}
  identity:
    image: ghcr.io/dexidp/dex:v2.46.1
    user: "${process.getuid!()}:${process.getgid!()}"
    read_only: true
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    networks: [default, database]
    ports:
      - "127.0.0.1:${port}:8080"
      - "127.0.0.1:${authPort}:${authPort}"
    volumes:
      - ${JSON.stringify(config + ":/dex.json:ro")}
    entrypoint: ["/usr/local/bin/dex"]
    command: ["serve", "/dex.json"]
  drive:
    image: ${image}
    networks: !reset []
    ports: !reset []
    network_mode: "service:identity"
    volumes:
      - ${JSON.stringify(secret + ":/run/oidc/client-secret:ro")}
    environment:
      DRIVE_PUBLIC_URL: ${origin}
      FSYNC_OIDC_ISSUER: ${issuer}
      FSYNC_OIDC_NAME: Dex
      FSYNC_OIDC_CLIENT_ID: drive
      FSYNC_OIDC_CLIENT_SECRET_FILE: /run/oidc/client-secret
      FSYNC_OIDC_REGISTRATION: invite
${native ? "      FSYNC_OIDC_SYNC_CLIENT_IDS: trails-cli,books-cli" : ""}
`,
      { mode: 0o600 },
    );
    compose("up", "--no-build", "--wait", "--wait-timeout", "150", "-d");
  }

  // A disposable subject learned directly from Dex, never from a Drive account.
  function enableAdmin(subject: string) {
    if (!testAdmin || !subject) throw new Error("Expected an administrator test subject");
    const policy = join(dir, "policy.json");
    writeFileSync(policy, JSON.stringify({
      services: {
        drive: {
          environment: {
            FSYNC_ADMIN_DISABLE_KEY: "true",
            FSYNC_ADMIN_OIDC_USE_DRIVE: "true",
            FSYNC_ADMIN_OIDC_SUBJECTS: JSON.stringify([subject]),
          },
        },
      },
    }));
    compose("-f", policy,
      "up", "--no-build", "--wait", "--wait-timeout", "150", "-d");
  }

  const cli = (...args: string[]) => JSON.parse(execute(service, ["--data", "./service-data", ...args], dir));
  const denied = (...args: string[]) =>
    execute(service, ["--data", "./service-data", ...args], dir, undefined, true);
  const cleanup = () => {
    try {
      compose("down", "--volumes", "--remove-orphans");
    } catch {
      console.warn("Remove the disposable Compose project", project);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  };
  return { dir, email, password, origin, issuer, callbackPort, compose, cli, denied, setup, enableAdmin, cleanup };
}
