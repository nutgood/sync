import { enableDexAdmin } from "./dex-admin";
import { test, expect } from "@playwright/test";
import { createStack } from "./host-stack";
import { button, heading, screenshot } from "./actions";

test("Dex signs in an administrator with no operator key or Drive enrollment", async ({ page, request }) => {
  test.skip(!process.env.DRIVE_DEMO_IMAGE, "Set DRIVE_DEMO_IMAGE to a local build and install mkpasswd");
  const stack = await createStack(false, true);
  const { origin, email } = stack;
  const login = async () => {
    await page.locator("input[name=login]").fill(email);
    await page.locator("input[type=password]").fill(stack.password);
    await page.locator("button[type=submit]").first().click();
  };
  try {
    stack.setup();
    await enableDexAdmin(stack, page);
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
