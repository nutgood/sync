// Optional live issuer test. Use the exact client and issuer for which the
// signed subject was issued, including providers with pairwise identifiers.
import { randomBytes, createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect } from "@playwright/test";
import { createStack } from "./host-stack";
import { button, heading, screenshot } from "./actions";

test("Dex signs in an administrator with no operator key or Drive enrollment", async ({ page, request }) => {
  test.skip(!process.env.DRIVE_DEMO_IMAGE, "Set DRIVE_DEMO_IMAGE to a local build and install mkpasswd");
  const stack = await createStack(false, true);
  const { origin, issuer, email } = stack;
  const login = async () => {
    await page.locator("input[name=login]").fill(email);
    await page.locator("input[type=password]").fill(stack.password);
    await page.locator("button[type=submit]").first().click();
  };
  try {
    stack.setup();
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
    await login();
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
    const api = origin + "/admin/api";
    expect(await (await request.get(api + "/config")).json()).toEqual({ key: false, oidc: { name: "Dex" } });
    await page.goto(origin + "/admin/#users");
    await button(page, "Continue with Dex").click();
    await login();
    await expect(heading(page, "Users")).toBeVisible();
    await expect(page.getByText(email, { exact: true })).toBeVisible();
    await page.getByRole("link", { name: "Instance", exact: true }).click();
    await expect(page.getByText("1 subject · 0 groups")).toBeVisible();
    await screenshot(page, "admin-dex");
    await button(page, "Sign out").click();
    await expect(button(page, "Continue with Dex")).toBeEnabled();
  } finally {
    stack.cleanup();
  }
});
