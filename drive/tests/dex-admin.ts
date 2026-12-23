// Optional live issuer test. Use the exact client and issuer for which the
// signed subject was issued, including providers with pairwise identifiers.
import { randomBytes, createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, type Page } from "@playwright/test";
import type { createStack } from "./host-stack";

export async function enableDexAdmin(stack: Awaited<ReturnType<typeof createStack>>, page: Page) {
  const { origin, issuer, email } = stack;
  const request = page.request;
  // Test setup only. Learn the opaque ID of the disposable user over the
  // private loopback connection, without hardcoding Dex internals.
  const state = randomBytes(24).toString("hex");
  const verifier = randomBytes(32).toString("base64url");
  const redirect_uri = origin + "/fixture";
  const params = new URLSearchParams({
    client_id: "drive", response_type: "code", scope: "openid email", redirect_uri, state,
    code_challenge_method: "S256", code_challenge: createHash("sha256").update(verifier).digest("base64url"),
  });
  await page.goto(issuer + "/auth?" + params);
  await page.locator("input[name=login]").fill(email);
  await page.locator("input[type=password]").fill(stack.password);
  await page.locator("button[type=submit]").first().click();
  await page.waitForURL(redirect_uri + "?**");
  const result = new URL(page.url()).searchParams;
  expect(result.get("state") === state && !!result.get("code")).toBe(true);
  const credentials = Buffer.from("drive:" + readFileSync(join(stack.dir, "client-secret"), "utf8")).toString("base64");
  const token = await request.post(issuer + "/token", {
    headers: { Authorization: "Basic " + credentials },
    form: { grant_type: "authorization_code", code: result.get("code")!, redirect_uri, code_verifier: verifier },
  });
  expect(token.status()).toBe(200);
  const info = await request.get(issuer + "/userinfo", {
    headers: { Authorization: "Bearer " + (await token.json()).access_token },
  });
  expect(info.status()).toBe(200);
  const identity = await info.json();
  expect(identity.email).toBe(email);
  stack.enableAdmin(identity.sub);
  await page.context().clearCookies();
}
