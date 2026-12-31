import { randomBytes } from "node:crypto";
import { openSetup, test, expect, finishSetup } from "./fixtures";
import { add, approvePair, button, bytes, heading, newFolder, open, screenshot, sync } from "./actions";
import { clusterBackend, Replicas } from "./replicas";

const auth = (token: string) => ({ Authorization: "Bearer " + token });

test("Drive keeps sign-in, file access and live updates across an API handoff", async ({ browser, page, request }) => {
  test.skip(!clusterBackend, "Set DRIVE_TEST_CLUSTER_DATABASE_FILE or DRIVE_TEST_CLUSTER_FDB_FILE and FSYNC_TEST_S3_*");
  test.setTimeout(240_000);
  const replicas = new Replicas();
  try {
    await replicas.start();
    const site = replicas.origin;
    const admin = site + "/admin/api";
    const summary = (session: string) => request.get(admin + "/summary", { headers: auth(session) });

    let operator = "";

    await test.step("one admin callback wins across replicas, only for its original browser", async () => {
      replicas.target = 0;
      const pending = await request.post(admin + "/oidc/start", { data: {} });
      expect(pending.status()).toBe(200);
      const { url, state, browser } = await pending.json();
      const redirect = await request.get(url, { maxRedirects: 0 });
      expect(redirect.status()).toBe(302);
      const params = new URL(redirect.headers().location).searchParams;
      const data = { state, browser, code: params.get("code"), iss: params.get("iss") };
      const finish = (input: object) => request.post(admin + "/oidc/finish", { data: input });
      replicas.target = 1;
      expect((await request.post(site + "/drive/oidc/finish", { data })).status()).toBe(401);
      expect((await finish({ ...data, browser: randomBytes(32).toString("hex") })).status()).toBe(401);
      await replicas.stop(0);
      const response = await finish(data);
      expect(response.status()).toBe(200);
      const { session } = await response.json();
      await replicas.resume(0);
      replicas.target = 0;
      expect((await finish(data)).status()).toBe(401);
      expect(replicas.provider.exchanges).toBe(1);
      expect((await summary(session)).status()).toBe(200);
      // A replica with a different group policy must not accept the old ticket.
      await replicas.stop(1);
      const env = replicas.nodes[1].environment;
      const previous = env.FSYNC_ADMIN_OIDC_GROUPS;
      env.FSYNC_ADMIN_OIDC_GROUPS = '["other"]';
      await replicas.resume(1);
      replicas.target = 1;
      expect((await summary(session)).status()).toBe(401);
      await replicas.stop(1);
      env.FSYNC_ADMIN_OIDC_GROUPS = previous;
      await replicas.resume(1);
      expect((await summary(session)).status()).toBe(200);
      expect((await request.delete(admin + "/session", { headers: auth(session) })).status()).toBe(204);
      replicas.target = 0;
      expect((await summary(session)).status()).toBe(401);
    });

    await test.step("concurrent callbacks on different servers redeem the grant once", async () => {
      replicas.target = undefined;
      replicas.splitLogin = false;
      const attempt = await request.post(admin + "/oidc/start", { data: {} });
      const { url, state, browser } = await attempt.json();
      const redirect = await request.get(url, { maxRedirects: 0 });
      const params = new URL(redirect.headers().location).searchParams;
      const data = { state, browser, code: params.get("code"), iss: params.get("iss") };
      const before = [...replicas.hits];
      const finish = () => request.post(admin + "/oidc/finish", { data });
      const results = await Promise.all([finish(),finish()]);
      expect(results.map(r => r.status()).sort()).toEqual([200,401]);
      expect(replicas.hits.map((n,i) => n-before[i])).toEqual([1,1]);
      operator = (await results.find(r => r.ok())!.json()).session;
      expect(replicas.provider.exchanges).toBe(2);
      replicas.splitLogin = true;
    });

    await test.step("one server runs maintenance and the other takes over on shutdown", async () => {
      replicas.target = 1;
      const response = await request.post(admin + "/login", { headers: auth(replicas.key) });
      expect(response.status()).toBe(200);
      const { session } = await response.json();
      const isLeader = async (i: number) => {
        replicas.target = i;
        const result = await summary(session);
        expect(result.status()).toBe(200);
        const { host } = await result.json();
        expect(host.backend).toBe(clusterBackend);
        expect(host.cluster).toBe(true);
        return host.workerLeader as boolean;
      };
      const roles = async () => [await isLeader(0), await isLeader(1)];
      await expect.poll(roles).toContain(true);
      const initial = await roles();
      expect(initial.filter(Boolean)).toHaveLength(1);
      const leader = initial.indexOf(true);
      const other = 1 - leader;
      await replicas.stop(leader);
      await expect.poll(() => isLeader(other), { timeout: 8000 }).toBe(true);
      await replicas.resume(leader);
      expect(await isLeader(leader)).toBe(false);
      expect(await isLeader(other)).toBe(true);
      replicas.target = 0;
      expect((await summary(session)).status()).toBe(200);
      expect((await request.delete(admin + "/session", { headers: auth(session) })).status()).toBe(204);
      replicas.target = 1;
      expect((await summary(session)).status()).toBe(401);
    });

    await test.step("restarts and a load balancer cannot multiply the operator sign-in budget", async () => {
      // One successful key login used one of ten tokens. Race both nodes
      // before a token can refill and verify the shared limit on each.
      replicas.target = undefined;
      const attempt = () => request.post(admin + "/login", { headers: auth(randomBytes(32).toString("hex")) });
      const results = await Promise.all(Array.from({ length: 16 }, attempt));
      expect(results.map(r => r.status()).sort()).toEqual([
        ...Array(9).fill(401), ...Array(7).fill(429),
      ]);
      await replicas.stop(1);
      await replicas.resume(1);
      for (const i of [0, 1]) {
        replicas.target = i;
        expect((await attempt()).status()).toBe(429);
      }
    });

    await test.step("Drive alternates every request, including a real provider exchange and file writes", async () => {
      replicas.target = undefined;
      replicas.realtime = 1;
      await openSetup(page, site);
      await button(page, "Continue with Northwind").click();
      await finishSetup(page);
      const file = "Station readings.bin";
      const data = randomBytes(5 * 1024 * 1024 + 177);
      await add(page, file, data, "application/octet-stream");
      await sync(page);
      await replicas.stop(0);
      await page.reload();
      await expect(heading(page, "My drive")).toBeVisible();
      await expect(open(page, file)).toBeVisible();
      await button(page, "More actions for " + file).click();
      const copy = await bytes(page, () => page.getByRole("menuitem", {name:"Download",exact:true}).click());
      expect(copy.data.equals(data)).toBe(true);
      expect(replicas.provider.exchanges).toBe(3);
      await replicas.resume(0);
      for (const count of replicas.hits) expect(count).toBeGreaterThan(10);
    });
    await test.step("pair two independent browsers, sync across nodes, revoke both from one admin session", async () => {
      const peer = await browser.newPage();
      const connections = async (index: number) => {
        replicas.target = index;
        const result = await summary(operator);
        expect(result.status()).toBe(200);
        return (await result.json()).host.connections;
      };
      try {
        await expect.poll(() => connections(1)).toBe(1);
        replicas.realtime = 0;
        replicas.target = 0;
        await openSetup(peer, site);
        await button(peer, "Continue with Northwind").click();
        await approvePair(page, peer);
        await expect(open(peer, "Station readings.bin")).toBeVisible();
        await expect.poll(() => connections(0)).toBe(1);
        await newFolder(peer, "Archive");
        await expect(open(page, "Archive")).toBeVisible();
        replicas.target = 1;
        await newFolder(page, "Incoming");
        await expect(open(peer, "Incoming")).toBeVisible();
        const headers = auth(operator);
        await test.step("an operator sees both processes and the current worker assignments", async () => {
          await expect.poll(async () => {
            const sample = await request.get(admin + "/replicas", { headers });
            expect(sample.status()).toBe(200);
            const {nodes} = await sample.json();
            return nodes.map((n: {sample?: {connections: number}}) => n.sample?.connections);
          }, {timeout: 10_000}).toEqual([1, 1]);
          const panel = await browser.newPage({viewport:{width:1440,height:938}});
          try {
            await panel.goto(site + "/admin/#instance");
            await button(panel,"Continue with Northwind").click();
            const region = panel.getByRole("region", { name:"API replicas" });
            await expect(region).toContainText("2 connected");
            await expect(region).toContainText("2 live connections");
            await expect(region).toContainText("Maintenance assigned");
            for (const name of ["api-01","api-02"]) await expect(region).toContainText(name);
            await expect(region.getByText("API + workers", {exact:true})).toHaveCount(1);
            await region.locator("summary").first().click();
            await expect(region.getByText("Mean attempt").first()).toBeVisible();
            if (clusterBackend === "FoundationDB") {
              await expect(panel.getByText("Read version", {exact:true})).toBeVisible();
              await expect(region.getByText("Interrupted", {exact:true}).first()).toBeVisible();
              await expect(region.getByText("Connection pool")).toHaveCount(0);
            } else {
              await expect(region.getByText("Mean checkout").first()).toBeVisible();
            }
            await expect(region.getByText("Upload capacity").first()).toBeVisible();
            await expect(region.getByText("0 B / 2 GiB").first()).toBeVisible();
            await screenshot(panel,"admin-replicas");
            await panel.setViewportSize({width:390,height:844});
            expect(await panel.evaluate(()=>document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
            await region.locator("summary").first().click();
            await button(panel,"Check now").click();
            await expect(button(panel,"Check now")).toBeEnabled();
            await expect(region).toContainText("2 live connections");
            await panel.evaluate(() => window.scrollTo(0,0));
            await screenshot(panel,"admin-replicas-mobile");
            expect(await panel.evaluate(()=>document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
            await panel.route("**/admin/api/replicas", route=>route.fulfill({status:503}), {times:1});
            await button(panel,"Check now").click();
            await expect(region).toContainText("Process details unavailable");
            await expect(region.locator("summary")).toHaveCount(0);
            await button(panel,"Check now").click();
            await expect(region).toContainText("2 live connections");
          } finally {
            await panel.close();
          }
        });
        const users = await request.get(admin + "/users?kind=person&refresh=true", { headers });
        const record = (await users.json()).users[0];
        const revoke = await request.patch(admin + "/users/" + record.id, { headers, data: {action:"endSessions"} });
        expect(revoke.status()).toBe(200);
        for (const node of [0, 1]) await expect.poll(() => connections(node)).toBe(0);
        expect((await request.delete(admin + "/session", { headers })).status()).toBe(204);
      } finally {
        await peer.close();
      }
    });
  } finally {
    await replicas.cleanup();
  }
});
