import { randomBytes } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { add, button, dialog, field, heading, newFolder, open, sync } from "../tests/actions";
import { credentials, expect, finishSetup, register, test } from "../tests/fixtures";
import {
  chapter,
  concealed,
  close,
  enter,
  hit,
  home,
  out,
  pick,
  point,
  profile,
  shot,
  tap,
  type,
  wait,
} from "./film";
import { enableDexAdmin } from "../tests/dex-admin";
import { createStack } from "../tests/host-stack";
import { ConsoleView } from "./slate";

const launch = chapter(1, "A self-hosted instance");
const login = chapter(2, "Sign in with OpenID Connect");
const services = chapter(3, "An independent service client");
const admin = chapter(4, "People and permissions");
const recovery = chapter(5, "Backups and failover");

async function directory(page: Page) {
  await hit(page.getByRole("button", { name: /Account menu for/ }));
  await pick(page, "Service accounts");
}

async function choose(page: Page, name: string, label: string) {
  const select = page.getByRole("combobox", { name, exact: true });
  await point(select);
  await select.selectOption({ label });
  await wait(480);
}

async function scope(page: Page, folder: string) {
  await tap(page, "Add folder");
  for (const name of ["My drive", folder]) await hit(dialog(page).getByRole("button", { name, exact: true }));
  await tap(page, "Choose this folder");
}

test("Compose, Dex, PostgreSQL 19 and an independent service", async ({ browser }) => {
  test.setTimeout(600_000);
  const stack = await createStack(false, true);
  const { origin, compose, cli, denied, dir, email } = stack;
  const actors: Page[] = [];
  const actor = async (size: "wide" | "board" | "phone" = "wide") => {
    const p = await profile(browser, size);
    actors.push(p);
    return p;
  };
  try {
    stack.setup();
    const host = await actor("board");
    const board = [shot(host, "", "board")];
    const screen = new ConsoleView(host);
    const desk = await actor();
    const owner = await actor();
    const access = await actor();
    const op = (name: string) =>
      hit(desk.getByRole("navigation", { name: "Administration" }).getByRole("link", { name, exact: true }));
    const sql = (query: string) =>
      compose("exec", "-T", "--user", "postgres", "postgres", "psql", "-XAtq", "-d", "sync", "-c", query);
    const status = compose("ps", "--format", "{{.Service}}   {{.State}}   {{.Health}}").split("\n").sort();
    expect(status.some((s) => s.includes("postgres") && s.includes("healthy"))).toBe(true);
    expect(status.some((s) => s.includes("drive") && s.includes("healthy"))).toBe(true);
    const version = sql("SHOW server_version").split(" ")[0];
    expect(version).toMatch(/^19\./);
    const role = sql("SELECT rolname, rolsuper, rolcreatedb FROM pg_roles WHERE rolname='sync'");
    expect(role).toBe("sync|f|f");
    const user = compose("exec", "-T", "drive", "id", "-u");
    expect(user).toBe("10001");
    await screen.open("Docker Compose", "Local test host   /   Dex enabled");
    await launch(
      1,
      "Start the stack",
      "This instance runs Drive, PostgreSQL nineteen and Dex in a disposable Compose project. Only the browser and identity endpoints are published on loopback.",
      board,
      async () => {
        await screen.display(
          "docker compose ps --format '{{.Service}}   {{.State}}   {{.Health}}'",
          [
            ...status,
            "",
            "$ docker compose exec -T drive id -u",
            user,
            "",
            "$ docker compose exec -T --user postgres postgres psql -XAtq -d sync -c 'SHOW server_version'",
            version,
            "",
            "Database role check",
            "Role   Superuser   Create database",
            role.replace("|f|f", "   no          no"),
          ],
          { animate: true, pace: 210 },
        );
      },
    );
    const key = compose("exec", "-T", "drive", "cat", "/run/sync/admin/token");
    await desk.goto(origin + "/admin/");
    const operatorKey = field(desk, "Administrator key");
    await expect(operatorKey).toBeVisible();
    await concealed(operatorKey);
    await launch(
      2,
      "Open Sync admin",
      "The operator key has a separate sign-in. Compose creates this key on the first start. Read it privately and keep it outside the recording.",
      desk,
      async () => {
        await operatorKey.fill(key);
        await tap(desk, "Sign in to admin");
        await expect(heading(desk, "Overview")).toBeVisible();
        await wait(850);
      },
    );
    await launch(
      3,
      "Check the instance",
      "The live check shows PostgreSQL nineteen is writable and how much room is left for files. The access panel shows the provider and invitation policy.",
      desk,
      async () => {
        await op("Instance");
        await expect(desk.getByText("Ready", { exact: true })).toBeVisible();
        await expect(desk.getByText("Dex", { exact: true })).toBeVisible();
        await expect(desk.getByText(/^PostgreSQL 19\./)).toBeVisible();
        await expect(desk.getByText("Writable", { exact: true })).toBeVisible();
        await expect(desk.getByRole("progressbar", { name: "Space available to Drive" })).toBeVisible();
        await wait(1050);
      },
    );
    let url = "";
    await launch(
      4,
      "Issue a one-time invitation",
      "Create an invitation for a colleague. This label helps the operator find unused links. The registration link is private and expires automatically.",
      desk,
      async () => {
        await op("Invitations");
        await tap(desk, "Invite user");
        await type(desk, "Invitation label", "Finance team");
        await tap(desk, "Create invitation");
        const link = field(desk, "Registration link");
        await expect(link).toBeVisible();
        await concealed(link);
        url = await link.inputValue();
        await wait(1100);
        await tap(desk, "Done");
      },
    );
    expect(url.startsWith(origin + "/#setup=")).toBe(true);
    await owner.goto(url);
    await expect(button(owner, "Continue with Dex")).toBeVisible();
    await login(
      1,
      "Choose an identity",
      "Alex signs in through the host’s OpenID provider. A separate browser password is optional. We’ll leave it off on this computer.",
      owner,
      async () => {
        await expect(owner.getByRole("checkbox", { name: /Require a browser password/ })).not.toBeChecked();
        await point(button(owner, "Continue with Dex"));
        await wait(760);
        await tap(owner, "Continue with Dex");
        await expect(owner.locator("input[name=login]")).toBeVisible();
      },
    );
    const pass = owner.locator("input[type=password]").first();
    await concealed(pass);
    await login(
      2,
      "Authenticate with Dex",
      "This is a real Dex server with a test identity. It authenticates Alex and returns a single-use authorization code to Drive.",
      owner,
      async () => {
        await owner.locator("input[name=login]").pressSequentially(email, { delay: 45 });
        await pass.fill(stack.password);
        await wait(800);
        await hit(owner.locator("button[type=submit]").first());
        await expect(field(owner, "Browser password")).toHaveCount(0);
        await expect(heading(owner, "Save your recovery key")).toBeVisible();
      },
    );
    await login(
      3,
      "Save and check the key",
      "The download uses the same numbered groups as the screen. Save it somewhere safe. Two private groups confirm that you have it.",
      owner,
      async () => {
        expect(await owner.locator(".key-grid code").count()).toBe(16);
        await concealed(owner.locator(".key-grid code").last());
        await wait(1500);
        await finishSetup(owner);
        await wait(800);
      },
    );
    await sync(owner);
    await login(
      4,
      "Refresh the browser",
      "The account menu shows the address from Dex. Refresh the page. Drive reopens the same local copy with the session intact.",
      owner,
      async () => {
        const account = owner.getByRole("button", { name: "Account menu for " + email });
        await hit(account);
        await expect(owner.getByText(email, { exact: true })).toBeVisible();
        await wait(1300);
        await owner.reload();
        await expect(account).toBeVisible();
        await wait(840);
      },
    );
    await login(
      5,
      "Sign out and back in",
      "Sign out and authenticate with Dex again. This browser remembers its device key. A new browser will need pairing or the recovery key.",
      owner,
      async () => {
        await hit(owner.getByRole("button", { name: /Account menu for/ }));
        await pick(owner, "Sign out");
        await tap(owner, "Continue with Dex");
        await owner.locator("input[name=login]").fill(email);
        await concealed(pass);
        await pass.fill(stack.password);
        await wait(700);
        await hit(owner.locator("button[type=submit]").first());
        await expect(heading(owner, "My drive")).toBeVisible();
        await expect(field(owner, "Browser password")).toHaveCount(0);
        await wait(920);
      },
    );
    // Keep credentials and registration URLs outside every recorded frame.
    const guest = await actor();
    await register(guest, compose("exec", "-T", "drive", "drive", "invite"), "robin");
    await add(guest, "Travel budget.csv", randomBytes(285000), "application/octet-stream");
    await sync(guest);
    await desk.getByRole("button", { name: "Refresh data" }).click();
    await expect(desk.getByText("Finance team", { exact: true })).toHaveCount(0);
    await newFolder(owner, "Invoices");
    await newFolder(owner, "Reports");
    await open(owner, "Invoices").click();
    await add(owner, "April.txt", "Invoice 040");
    await home(owner);
    await add(owner, "Private.txt", "Visible only to Alex.");
    await sync(owner);
    await login(
      6,
      "Separate the working folders",
      "Alex has two folders. An exporter will read invoices and write reports. A private file in the root will stay outside both grants.",
      owner,
      async () => {
        await point(open(owner, "Invoices"));
        await wait(560);
        await point(open(owner, "Reports"));
        await wait(710);
        await point(open(owner, "Private.txt"));
      },
    );
    await services(
      1,
      "Start with a public request",
      "Connect an independent service from the account menu. This command identifies the server and the owner. The service host keeps its own keys.",
      owner,
      async () => {
        await directory(owner);
        await tap(owner, "Connect service");
        await expect(field(owner, "Public service request")).toBeAttached();
        await wait(930);
      },
    );
    const id = await dialog(owner).locator("[data-owner]").getAttribute("data-owner");
    expect(id).toHaveLength(64);
    const request = cli("init", "--owner", id!, "--url", origin, "--name", "Invoice exporter");
    const file = join(dir, "service-request.json");
    const signed = JSON.parse(readFileSync(file, "utf8"));
    expect(Object.keys(signed).sort()).toEqual(["entry", "format", "namespace", "origin"]);
    await screen.open("Service host", "fsync-service   /   New identity");
    const fingerprint = request.account.match(/.{1,8}/g).join(" ");
    await services(
      2,
      "Generate the service identity",
      "Run the native client on the service host. Transfer only the signed request. Keep this account fingerprint handy for the approval step.",
      board,
      async () => {
        await screen.display(
          'fsync-service --data ./service-data init --url "$URL" --owner "$OWNER" --name "Invoice exporter"',
          [
            "Public request   service-request.json",
            "Namespace        " + signed.namespace,
            "Origin           " + signed.origin,
            "",
            "Account fingerprint",
            fingerprint,
          ],
          { animate: true, pace: 250 },
        );
        await screen.focus(5, 5, 950);
      },
    );
    await services(
      3,
      "Match the account ID",
      "Import the request and match its fingerprint with the service host. Approving the identity gives it no folders yet.",
      owner,
      async () => {
        await field(owner, "Public service request").setInputFiles(file);
        await expect(dialog(owner).locator(".fingerprint")).toHaveText(fingerprint);
        await expect(button(owner, "Approve service")).toBeDisabled();
        await hit(field(owner, "I verified the account ID on the service host"), 840);
        await tap(owner, "Approve service");
        await expect(button(owner, "Add folder")).toBeEnabled();
        expect(cli("status").spaces).toEqual([]);
      },
    );
    await services(
      4,
      "Read one folder",
      "Choose Invoices and give the service thirty days of read access. Each grant has its own expiry date and permissions.",
      owner,
      async () => {
        await scope(owner, "Invoices");
        await choose(owner, "Expires in", "30 days");
        await tap(owner, "Grant access");
        await expect(button(owner, "Remove access")).toBeEnabled();
      },
    );
    const readOnly = cli("status").spaces;
    expect(readOnly).toHaveLength(1);
    const reader = readOnly[0].space;
    const invoices = (...args: string[]) => cli("--space", reader, ...args);
    const files = invoices("list").entries;
    expect(files.map((f: { name: string }) => f.name)).toEqual(["April.txt"]);
    invoices("get", "/April.txt", "April.local");
    const invoice = readFileSync(join(dir, "April.local"), "utf8");
    expect(invoice).toBe("Invoice 040");
    expect(denied("--space", reader, "put", "April.local", "/Another.txt")).toContain("read-only");
    denied("--space", reader, "get", "/Private.txt", "outside.local");
    await screen.open("Service host", "Two separate command invocations");
    const command = 'fsync-service --data ./service-data --space "$INVOICES"';
    await services(
      5,
      "Check the boundary",
      "With its own stored identity, the exporter can fetch the invoice. The same client cannot write to this folder or retrieve Alex’s private file.",
      board,
      async () => {
        await screen.display(
          command + " list",
          [
            files[0].name,
            "",
            "$ " + command + " get /April.txt April.local",
            invoice,
            "",
            "Permission checks",
            "  New file in Invoices       denied",
            "  Read Private.txt           unavailable",
          ],
          { animate: true, pace: 220 },
        );
        await screen.focus(6, 7, 1020);
      },
    );
    await services(
      6,
      "Add a limited writer",
      "Use the same account for a second grant. It can write one megabyte in Reports. Signing a checkpoint requires an extra permission.",
      owner,
      async () => {
        await scope(owner, "Reports");
        await choose(owner, "Access", "Can write");
        await choose(owner, "Writer limit", "1 MB");
        await hit(field(owner, "Allow this service to sign checkpoints"), 700);
        await tap(owner, "Grant access");
        await expect(button(owner, "Remove access")).toHaveCount(2);
      },
    );
    const writer = cli("status").spaces.find((space: { role: string }) => space.role === "writer");
    expect(writer.limit).toBe(1048576);
    expect(writer.checkpoint).toBe(true);
    const reports = (...args: string[]) => cli("--space", writer.space, ...args);
    const report = "April report\n\n" + invoice + "\n1 invoice processed.";
    writeFileSync(join(dir, "report.txt"), report);
    reports("mkdir", "/2026");
    reports("put", "report.txt", "/2026/summary.txt", "--media-type", "text/plain");
    reports("checkpoint");
    const entries = reports("list").entries;
    expect(entries[0].name).toBe("2026");
    await screen.open("Service host", "Reports   /   Write access");
    const writeCommand = 'fsync-service --data ./service-data --space "$REPORTS"';
    await services(
      7,
      "Publish a report",
      "The exporter creates a directory, uploads a text report and signs a checkpoint. Each command opens the same service replica.",
      board,
      async () => {
        await screen.display(
          writeCommand + " mkdir /2026",
          [
            "$ " + writeCommand + " put report.txt /2026/summary.txt --media-type text/plain",
            "$ " + writeCommand + " checkpoint",
            "",
            "Report sent",
            ...report.split("\n"),
            "",
            "Pending writes   " + cli("pending").writes.length,
          ],
          { animate: true, pace: 260 },
        );
      },
    );
    writeFileSync(join(dir, "large.bin"), randomBytes(2 * 1024 * 1024));
    denied("--space", writer.space, "put", "large.bin", "/too-large.bin");
    const pending = cli("pending").writes;
    for (const write of pending) {
      expect(write.state).toBe("blocked");
      reports("cancel", String(write.intent));
    }
    expect(cli("pending").writes).toEqual([]);
    expect(reports("list").entries.some((f: { name: string }) => f.name === "too-large.bin")).toBe(false);
    await services(
      8,
      "Enforce the limit",
      "A two megabyte test file exceeds the grant. The client checks its pending writes, clears any blocked attempt and verifies the report folder again.",
      board,
      async () => {
        await screen.display(
          writeCommand + " put large.bin /too-large.bin",
          [
            "Test file       2,097,152 bytes",
            "Writer limit    " + writer.limit.toLocaleString("en-US") + " bytes",
            "Result          rejected",
            "",
            "$ fsync-service --data ./service-data pending",
            "Queue after cleanup   0",
            "Root contents         " + entries[0].name + "/",
          ],
          { animate: true, pace: 220 },
        );
      },
    );
    await close(owner);
    await sync(owner);
    await services(
      9,
      "Open the service output",
      "Back in Alex’s browser, open the synced report. The exporter used its own identity for the upload and never needed Alex’s password or recovery key.",
      owner,
      async () => {
        await enter(owner, "Reports");
        await enter(owner, "2026");
        await enter(owner, "summary.txt");
        await expect(dialog(owner).locator("pre")).toHaveText(report);
        await wait(1050);
      },
    );
    await close(owner);
    await home(owner);
    await services(
      10,
      "Inspect current transfers",
      "Sync details shows the current state, the last server response and pending changes. Transfer rates cover recent encrypted payloads across this session.",
      owner,
      async () => {
        await add(owner, "Receipts.bin", randomBytes(1_600_000), "application/octet-stream");
        await sync(owner);
        await tap(owner, "Sync details");
        const activity = dialog(owner).getByRole("region", { name: "Sync activity" });
        await expect(activity).toContainText(/KB\/s|MB\/s/);
        await expect(activity.getByRole("status")).toHaveText("Synced");
        await wait(1500);
        await close(owner);
      },
    );
    const account = (name: string) =>
      hit(desk.getByRole("link", { name: "Details for " + name, exact: true }));
    await admin(
      1,
      "Review the operator dashboard",
      "The dashboard now counts two people and a service. It reports encrypted storage use and server activity. File names and document contents stay with the clients.",
      desk,
      async () => {
        await tap(desk, "Refresh data");
        await op("Overview");
        await expect(desk.getByText("robin", { exact: true })).toBeVisible();
        await wait(1250);
      },
    );
    await admin(
      2,
      "Find a user and their namespaces",
      "Find Alex by verified email. The detail page separates owned spaces from spaces shared with the account, grouped by application namespace.",
      desk,
      async () => {
        await op("Users");
        await type(desk, "Search accounts", "alex");
        await account(email);
        await expect(heading(desk, email)).toBeVisible();
        const table = desk.getByRole("table", { name: "Account namespaces" });
        await expect(table).toContainText("org.fsync.drive");
        await table.scrollIntoViewIfNeeded();
        await wait(1250);
      },
    );
    await admin(
      3,
      "Set an account quota",
      "Override the plan quota for one account. This limit applies to the owner’s storage. The service also has a smaller writing limit on Reports.",
      desk,
      async () => {
        await tap(desk, "Edit quota");
        await hit(field(desk, "Use the plan quota"));
        await field(desk, "Storage limit").fill("20");
        await choose(desk, "Unit", "MiB");
        await tap(desk, "Save quota");
        await expect(desk.getByText(/Custom quota/)).toBeVisible();
        await wait(760);
      },
    );
    await admin(
      4,
      "Follow access from an application",
      "Follow the Drive namespace to its service accounts. The operator can see the two grants, their roles, expiry and checkpoint permission.",
      desk,
      async () => {
        await op("Namespaces");
        await expect(desk.getByRole("link", { name: "2 users" })).toBeVisible();
        await wait(620);
        await hit(desk.getByRole("link", { name: "1 service" }));
        await account("Invoice exporter");
        const grants = desk.getByRole("table", { name: "Service grants" });
        await expect(grants).toContainText("reader");
        await expect(grants).toContainText("writer");
        await grants.scrollIntoViewIfNeeded();
        await wait(1220);
      },
    );
    await admin(
      5,
      "Remove a single grant",
      "Alex removes the invoice grant. The standalone client can no longer fetch that invoice. The Reports folder remains available.",
      owner,
      async () => {
        await directory(owner);
        await hit(dialog(owner).getByRole("button", { name: /Invoice exporter/ }));
        await hit(
          dialog(owner)
            .locator(".grant")
            .filter({ hasText: "Can view" })
            .getByRole("button", { name: "Remove access" }),
        );
        await tap(owner, "Confirm removal");
        await expect(button(owner, "Remove access")).toHaveCount(1);
        denied("--space", reader, "get", "/April.txt", "after-removal");
        expect(reports("list").entries[0].name).toBe("2026");
      },
    );
    await admin(
      6,
      "Choose a broader rule",
      "For a backup job, Alex can explicitly share all current Drive roots and future ones discovered by this browser. This broadens what the service can read.",
      owner,
      async () => {
        await tap(owner, "Drive-wide access");
        await expect(button(owner, "Grant Drive access")).toBeDisabled();
        await hit(field(owner, "I want to share all current and future Drive roots"), 1050);
        await tap(owner, "Grant Drive access");
        await expect(button(owner, "Stop rule")).toBeEnabled();
      },
    );
    const granted = cli("status").spaces;
    expect(granted.length).toBeGreaterThan(1);
    await admin(
      7,
      "Stop future grants",
      "Stop granting new roots automatically. Existing folder permissions stay in place until Alex removes them, the service is revoked, or they expire.",
      owner,
      async () => {
        await tap(owner, "Stop rule");
        await wait(610);
        await tap(owner, "Stop future grants");
        await expect(button(owner, "Drive-wide access")).toBeEnabled();
        expect(cli("status").spaces).toHaveLength(granted.length);
      },
    );
    await admin(
      8,
      "Retire the exporter",
      "Revoke the entire service identity. Its next request fails, including the one for Reports. Files it already downloaded may still exist.",
      owner,
      async () => {
        await tap(owner, "Revoke account");
        await concealed(dialog(owner).locator(".verify-code"));
        await wait(730);
        await tap(owner, "Revoke everywhere");
        await expect(dialog(owner)).toContainText("No registered services");
        denied("--space", writer.space, "list");
        await close(owner);
      },
    );
    await op("Users");
    await field(desk, "Search accounts").fill("");
    await account("robin");
    await admin(
      9,
      "Hold one device",
      "Block a device that needs investigation. Its sessions end. Allowing the device again lifts the block and leaves the user’s signed device list intact.",
      desk,
      async () => {
        await tap(desk, "Block device");
        await tap(desk, "Confirm block");
        await expect(button(desk, "Allow")).toBeVisible();
        await expect(heading(desk, "Active sessions").locator("..")).toContainText("0");
        await wait(740);
        await tap(desk, "Allow");
        await tap(desk, "Allow device");
        await expect(button(desk, "Block device")).toBeVisible();
      },
    );
    await admin(
      10,
      "Suspend an account",
      "A suspension covers the account. Try to sign in from a new browser. Access is refused until the administrator restores it.",
      desk,
      async () => {
        await tap(desk, "Suspend");
        await wait(700);
        await tap(desk, "Confirm suspension");
        await expect(button(desk, "Restore access")).toBeVisible();
        await wait(680);
      },
    );
    await access.goto(origin);
    await credentials(access, "robin", false);
    await expect(access.getByRole("alert")).toContainText(/suspended/i);
    await admin(
      11,
      "Restore access",
      "Robin sees the suspension. The operator can restore access without learning Robin’s password or receiving the recovery key.",
      [shot(access, "Robin", "pair"), shot(desk, "Operator", "pair")],
      async () => {
        await wait(1000);
        await tap(desk, "Restore access");
        await tap(desk, "Restore account");
        await expect(button(desk, "Suspend")).toBeVisible();
        await wait(810);
      },
    );
    await admin(
      12,
      "Read the audit log",
      "Review the actions in order, from the change in storage quota to the device hold and the account restoration. The audit log excludes registration links.",
      desk,
      async () => {
        await op("Audit log");
        await expect(desk.getByRole("table", { name: "Audit events" })).toContainText("Restored account");
        await wait(1700);
      },
    );
    await admin(
      13,
      "Withdraw an unused invitation",
      "If an invitation was sent to the wrong place, revoke it. The old link immediately stops working for new sign-ups.",
      desk,
      async () => {
        await op("Invitations");
        await tap(desk, "Invite user");
        await type(desk, "Invitation label", "Temporary access");
        await tap(desk, "Create invitation");
        const link = field(desk, "Registration link");
        await expect(link).toBeVisible();
        await concealed(link);
        await tap(desk, "Done");
        await tap(desk, "Revoke");
        await tap(desk, "Revoke link");
        await expect(desk.getByText("Temporary access", { exact: true })).toHaveCount(0);
      },
    );
    await op("Users");
    await account(email);
    await admin(
      14,
      "End sessions and restore plan limits",
      "Require a fresh sign-in for Alex’s devices and return the account to its plan quota. The encrypted files remain in storage.",
      desk,
      async () => {
        await tap(desk, "End sessions");
        await hit(dialog(desk).getByRole("button", { name: "End sessions", exact: true }));
        await expect(heading(desk, "Active sessions").locator("..")).toContainText("0");
        await tap(desk, "Edit quota");
        await hit(field(desk, "Use the plan quota"));
        await tap(desk, "Save quota");
        await expect(desk.getByText(/Plan quota/)).toBeVisible();
      },
    );
    const rows = sql("SELECT count(*) FROM fsync_kv");
    expect(Number(rows)).toBeGreaterThan(0);
    compose("run", "--rm", "--no-deps", "-T", "init", "rotate-admin");
    compose("restart", "drive");
    compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "120");
    const newKey = compose("exec", "-T", "drive", "cat", "/run/sync/admin/token");
    expect(newKey.length > 0 && newKey !== key).toBe(true);
    const old = await desk.request.post(origin + "/admin/api/login", {
      headers: { Authorization: "Bearer " + key },
    });
    expect(old.status()).toBe(401);
    await screen.open("Operator access", "Compose   /   Same volumes");
    await recovery(
      1,
      "Rotate the operator key",
      "Rotate the separate operator key and restart Drive. A request using the old key now fails. Restarting also ends the operator’s previous session.",
      board,
      async () => {
        await screen.display(
          "docker compose run --rm --no-deps -T init rotate-admin",
          [
            "$ docker compose restart drive",
            "$ docker compose up -d --wait",
            "",
            "New key generated       yes",
            "Old key accepted        no   ·   HTTP " + old.status(),
            "Application readiness   healthy",
          ],
          { animate: true, pace: 280 },
        );
      },
    );
    await desk.goto(origin + "/admin/");
    await desk.reload();
    await expect(operatorKey).toBeVisible();
    await concealed(operatorKey);
    await recovery(
      2,
      "Check the restarted instance",
      "Sign back in with the replacement key. The same database and encrypted file volume are mounted. Both user accounts and the audit history remain.",
      desk,
      async () => {
        await operatorKey.fill(newKey);
        await tap(desk, "Sign in to admin");
        await expect(heading(desk, "Overview")).toBeVisible();
        await expect(desk.getByText("robin", { exact: true })).toBeVisible();
        await wait(1350);
      },
    );
    // Switch just this disposable stack to subject-restricted administrator login.
    // Discover the provider subject off camera. The Drive account grants no admin rights.
    const enrollment = await actor();
    await enableDexAdmin(stack, enrollment);
    await desk.goto(origin + "/admin/#users");
    await desk.reload();
    await expect(button(desk, "Continue with Dex")).toBeVisible();
    await expect(operatorKey).toHaveCount(0);
    await recovery(
      3,
      "Administrator sign-in with Dex",
      "This host now accepts an administrator approved by provider and subject. Signing in to Drive alone gives no access to this console.",
      desk,
      async () => {
        await tap(desk, "Continue with Dex");
        await desk.locator("input[name=login]").fill(email);
        const secret = desk.locator("input[type=password]").first();
        await concealed(secret);
        await secret.fill(stack.password);
        await wait(600);
        await hit(desk.locator("button[type=submit]").first());
        await expect(heading(desk, "Users")).toBeVisible();
        await wait(1120);
      },
    );
    await recovery(
      4,
      "Check the access policy",
      "Refresh the admin console, then inspect the sign-in policy. Only one provider identity is allowed here. Operator key access is off.",
      desk,
      async () => {
        await desk.reload();
        await expect(heading(desk, "Users")).toBeVisible();
        await op("Instance");
        const policy = desk.getByText("1 subject · 0 groups");
        await expect(policy).toBeVisible();
        await point(policy);
        await wait(1100);
      },
    );
    const verifiedTest = (file: string, name: string) => {
      const log = readFileSync(join(out, file + "-test.log"), "utf8").replace(/\x1B\[[0-9;]*m/g, "");
      const status = log.match(/^\s*1 passed \([^)]+\)/m)?.[0]?.trim();
      if (!status || !log.includes("✓") || !log.includes(name) || log.includes("✘"))
        throw new Error("Save the successful " + file + " test output first");
      return status;
    };
    const restored = verifiedTest(
      "compose",
      "PostgreSQL 19, private admin rotation and a paired volume restore",
    );
    await screen.open("Recovery drill", "Compose   /   Verified browser test");
    await recovery(
      5,
      "Back up and restore both stores",
      "The Compose test pauses writes, copies both stores and restores into a fresh project. A new browser downloads the file and compares every byte.",
      board,
      async () => {
        await screen.display(
          "./drive.sh test-compose tests/compose-postgres.smoke.ts",
          [
            "PostgreSQL 19, private admin rotation and a paired volume restore",
            restored,
            "",
            "Backup contents",
            "  metadata.dump    Database backup",
            "  objects.tar      Encrypted files and volume marker",
            "  SHA256SUMS       Integrity checks",
            "",
            "$ ./deploy/compose/storage.sh backup ./snapshot",
            "Restore only into an empty project with the same public origin.",
          ],
          { animate: true, pace: 215 },
        );
      },
    );
    const failover = verifiedTest(
      "helm",
      "PostgreSQL 19 cold start, primary replacement, restore and Drive recovery",
    );
    await screen.open("Kubernetes", "CloudNativePG   /   Verified browser test");
    await recovery(
      6,
      "Replace a database primary",
      "The Helm test replaces the PostgreSQL primary, writes again and checks a fresh restore. The database has three instances. One Drive pod owns the encrypted object volume.",
      board,
      async () => {
        await screen.display(
          "DRIVE_TEST_KIND_CONTEXT=kind-my-cluster ./drive.sh test-helm",
          [
            "PostgreSQL 19 cold start, primary replacement, restore and Drive recovery",
            failover,
            "",
            "Application        One Drive replica   ·   Recreate",
            "Database           Three PostgreSQL 19 instances",
            "Recovery check     1,250,000 bytes compared after failover and restore",
            "",
            "Chart              charts/sync",
            "Operator guide     charts/sync/README.md",
          ],
          { animate: true, pace: 220 },
        );
        await wait(1170);
      },
    );
  } finally {
    await Promise.all(actors.map((p) => p.close().catch(() => {})));
    stack.cleanup();
  }
});
