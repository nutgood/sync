import { randomBytes } from "node:crypto";
import { test, expect, finishSetup } from "./fixtures";
import { add, button, bytes, heading, open, sync } from "./actions";
import { clusterDatabase, Replicas } from "./replicas";

const auth = (token: string) => ({ Authorization: "Bearer " + token });

test("two PostgreSQL and S3 API replicas share sign-in and survive a backend change", async ({ page, request }) => {
  test.skip(!clusterDatabase, "Set DRIVE_TEST_CLUSTER_DATABASE_FILE and FSYNC_TEST_S3_* for a fresh deployment");
  test.setTimeout(240_000);
  const replicas = new Replicas();
  try {
    await replicas.start();
    const site = replicas.origin;
    const admin = site + "/admin/api";
    const summary = (session: string) => request.get(admin + "/summary", { headers: auth(session) });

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
      await page.goto(site);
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
      expect(replicas.provider.exchanges).toBe(2);
      await replicas.resume(0);
      for (const count of replicas.hits) expect(count).toBeGreaterThan(10);
    });
  } finally {
    await replicas.cleanup();
  }
});
