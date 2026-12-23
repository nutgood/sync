// Two real Rust CLI replicas use one user and separate public OIDC clients.
import { randomBytes, randomUUID } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { add, button, dialog, field, heading, open, sync } from "../tests/actions";
import { expect, finishSetup, test } from "../tests/fixtures";
import { nativeApp, type NativeApp } from "../tests/native-app";
import { chapter, close, concealed, hit, point, profile, shot, tap, wait } from "./film";
import { createStack } from "../tests/host-stack";
import { ConsoleView } from "./slate";

const apps = chapter(1, "One account across apps");

test("Drive, two native OIDC clients and a per-user namespace directory", async ({ browser }) => {
  test.setTimeout(300_000);
  const stack = await createStack(true);
  const { origin, issuer, email, password, compose, dir, callbackPort } = stack;
  const actors: Page[] = [];
  async function actor(size: "wide" | "board" = "wide") {
    const p = await profile(browser, size);
    actors.push(p);
    return p;
  }
  const login = async (p: Page) => {
    await p.locator("input[name=login]").fill(email);
    const secret = p.locator("input[type=password]").first();
    await concealed(secret);
    await secret.fill(password);
  };
  const submit = async (p: Page) => p.locator("button[type=submit]").first().click();
  const profileFor = (label: string): NativeApp => ({
    origin,
    issuer,
    dir,
    port: callbackPort,
    label,
    client: label.toLowerCase() + "-cli",
    namespace: "org.example." + label.toLowerCase(),
  });
  try {
    stack.setup();
    const owner = await actor();
    const admin = await actor();
    const host = await actor("board");
    const terminal = new ConsoleView(host);
    const board = [shot(host, "", "board")];
    const invite = compose("exec", "-T", "drive", "drive", "invite");
    await owner.goto(invite);
    await tap(owner, "Continue with Dex");
    await login(owner);
    await submit(owner);
    const local = randomUUID();
    for (const label of ["Browser password", "Confirm browser password"])
      await field(owner, label).fill(local);
    await tap(owner, "Continue");
    await finishSetup(owner);
    await add(owner, "Travel budget.txt", "A file in the Drive namespace.");
    await sync(owner);
    await apps(
      1,
      "Start in Drive",
      "Alex is signed into Drive. Two other apps will connect to the same account. Each app has a separate local store, key and namespace.",
      owner,
      async () => {
        await point(open(owner, "Travel budget.txt"));
        await wait(800);
        await tap(owner, "Devices");
        await expect(dialog(owner)).toContainText("Pairing requests");
        await wait(700);
      },
    );

    async function connect(app: NativeApp, first: boolean) {
      const loginPage = await actor();
      const cli = nativeApp(app, "enroll", ...(first ? [] : ["--own-key"]));
      try {
        const url = await cli.login();
        expect(url.startsWith(issuer + "/")).toBe(true);
        if (first) {
          await terminal.open("Sync CLI", "Trails   /   Native Rust client");
          await apps(
            2,
            "Request a device",
            "The Rust client opens a temporary sign-in listener on this computer. The app has its own client ID. It does not need the Drive web client’s secret.",
            board,
            async () => {
              await terminal.display(
                "fsync --instance " + origin + " --allow-http",
                [
                  "  --oidc-issuer " + issuer,
                  "  --oidc-port " + callbackPort,
                  "  --client-id " + app.client,
                  "  --namespace " + app.namespace,
                  "  --label " + app.label + " --data-dir ./" + app.client,
                  "  --no-realtime enroll",
                  "",
                  "Open the sign-in link in a browser on this device.",
                  "Link hidden for this recording.",
                ],
                { animate: true, pace: 220 },
              );
              await terminal.focus(2, 3, 1200);
            },
          );
        }
        await loginPage.goto(url);
        await expect(loginPage.locator("input[name=login]")).toBeVisible();
        if (first)
          await apps(
            3,
            "Sign in through Dex",
            "Open the link in the system browser. Dex handles the password. The command line checks the response before asking Drive for a device key.",
            loginPage,
            async () => {
              await wait(510);
              await login(loginPage);
              await point(loginPage.locator("button[type=submit]").first());
              await wait(1000);
            },
          );
        else await login(loginPage);
        await submit(loginPage);
        await expect(loginPage.locator("body")).toContainText("Sync received the response");
        const expected = await cli.pairing();
        const pending = owner.getByRole("region", { name: "Pairing request" });
        if (!first) await tap(owner, "Devices");
        await expect(pending).toContainText(app.namespace);
        await expect(pending).toContainText(app.client);
        const fields = pending.locator(".pair-values strong");
        await expect(fields).toHaveCount(2);
        for (const [index, value] of expected.entries()) {
          await concealed(fields.nth(index));
          expect(value.length > 0 && (await fields.nth(index).innerText()) === value).toBe(true);
        }
        const grant = owner.getByRole("combobox", { name: "App access" });
        if (first)
          await apps(
            4,
            "Choose which key to grant",
            "Trails requested full access. The default here is its own data. Choosing the primary key would also let Trails read Drive and manage devices.",
            owner,
            async () => {
              await expect(grant).toHaveValue("own");
              await point(grant);
              await grant.selectOption("primary");
              await expect(field(owner, "Give this app my primary key")).toBeVisible();
              await wait(1620);
              await grant.selectOption("own");
              await wait(900);
            },
          );
        else await expect(grant).toHaveCount(0);
        await apps(
          first ? 5 : 7,
          first ? "Compare the pairing values" : "Connect a second app",
          first
            ? "Compare the code and fingerprint with the terminal. Both match here. Only then can Alex approve a separate key for Trails."
            : "Books requests only its own key, so there is no full access option. Compare the new values and approve this device independently.",
          owner,
          async () => {
            await expect(button(owner, "Approve device")).toBeDisabled();
            await wait(800);
            await hit(field(owner, "Both values match my other device"));
            await tap(owner, "Approve device");
            await expect(pending).toHaveCount(0);
            expect((await cli.finish()).includes("approved (own data")).toBe(true);
            await expect(dialog(owner)).toContainText(app.client);
            await wait(1000);
          },
        );
        await close(owner);
      } finally {
        await cli.stop();
      }
    }

    async function roundTrip(app: NativeApp, size: number) {
      const data = randomBytes(size);
      writeFileSync(join(dir, "sample.bin"), data);
      const put = await nativeApp(app, "put", "sample.bin", "/sample.bin").finish();
      const ls = await nativeApp(app, "ls").finish();
      const name = app.label + ".bin";
      const get = await nativeApp(app, "get", "/sample.bin", name).finish();
      expect(put).toContain("stored /sample.bin");
      expect(ls).toContain("sample.bin");
      expect(readFileSync(join(dir, name)).equals(data)).toBe(true);
      return { put: put.trim(), ls: ls.trim(), get: get.trim() };
    }
    const trails = profileFor("Trails");
    await connect(trails, true);
    const saved = await roundTrip(trails, 64000);
    await terminal.open("Sync CLI", "Trails   /   Same replica, separate processes");
    await apps(
      6,
      "Reopen the replica",
      "Upload a file. Reopen the client, list the folder and download it. The signed device proof works without a second browser login. The bytes match.",
      board,
      async () => {
        await terminal.display(
          "fsync … put sample.bin /sample.bin",
          [
            saved.put,
            "",
            "$ fsync … ls",
            saved.ls,
            "",
            "$ fsync … get /sample.bin Trails.bin",
            saved.get,
            "",
            "PASS   All 64,000 bytes match the original input.",
          ],
          { animate: true, pace: 300 },
        );
        await terminal.focus(6, 8, 1350);
      },
    );
    const books = profileFor("Books");
    await connect(books, false);
    await roundTrip(books, 38000);
    await expect(open(owner, "sample.bin")).toHaveCount(0);
    await expect(open(owner, "Travel budget.txt")).toBeVisible();
    const operator = compose("exec", "-T", "drive", "cat", "/run/sync/admin/token");
    await admin.goto(origin + "/admin/");
    const key = field(admin, "Administrator key");
    await expect(key).toBeVisible();
    await concealed(key);
    await key.fill(operator);
    await tap(admin, "Sign in to admin");
    await expect(heading(admin, "Overview")).toBeVisible();
    const nav = admin.getByRole("navigation", { name: "Administration" });
    await hit(nav.getByRole("link", { name: "Users" }));
    await hit(admin.getByRole("link", { name: "Details for " + email }));
    const ns = admin.getByRole("table", { name: "Account namespaces" });
    await expect(ns.locator("tbody tr")).toHaveCount(3);
    const booksRow = ns.getByRole("link", { name: books.namespace });
    await apps(
      8,
      "See all three namespaces",
      "Sync admin lists all three apps under Alex. Each has one space. The operator can see how much storage each app uses without opening any files.",
      admin,
      async () => {
        await ns.scrollIntoViewIfNeeded();
        for (const app of [books.namespace, trails.namespace, "org.fsync.drive"]) {
          await point(ns.getByRole("link", { name: app, exact: true }));
          await wait(640);
        }
      },
    );
    await apps(
      9,
      "Find an app’s users",
      "Follow the Books namespace to the accounts using it. The operator can go from an app to a user, or from a user back to their apps.",
      admin,
      async () => {
        await hit(booksRow);
        await expect(admin.getByRole("table", { name: "Users" })).toContainText(email);
        await wait(970);
        await hit(admin.getByRole("link", { name: "Details for " + email }));
        await ns.scrollIntoViewIfNeeded();
        await wait(680);
      },
    );
  } finally {
    await Promise.all(actors.map((p) => p.close().catch(() => {})));
    stack.cleanup();
  }
});
