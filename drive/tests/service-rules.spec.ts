import { readdirSync, readFileSync } from "node:fs";
import type { Page } from "@playwright/test";
import { expect, test } from "./modules";

type State = "current" | "kept" | "ended" | "pending" | "unavailable";
type Root = { name: string; state: State; expires?: number };
const hour = 3_600_000;

// The icon index loads more than a thousand modules here. An empty component replaces each.
const icons = new Set(readdirSync("src", { recursive: true, encoding: "utf8" }).filter(name => name.endsWith(".svelte"))
  .flatMap(name => [...readFileSync("src/" + name, "utf8").matchAll(/import \{([^}]*)\} from "@lucide\/svelte"/g)])
  .flatMap(found => found[1].split(",").map(name => name.trim().split(" ")[0]).filter(name => /^[A-Z]/.test(name))));

// Compiling the first component on a busy machine can outlast a request in the page.
test.beforeAll(async ({ vite }) => {
  for (const name of ["MachineDialog", "ServiceDirectory", "ServiceGrantForm", "ServiceConnect", "ui/Modal", "ui/Button", "ui/IconButton", "ui/Spinner"])
    await (await fetch(vite + "src/" + name + ".svelte")).text();
});

// Mount the real dialog over a bridge that applies a rule as the test describes.
async function dialog(page: Page, { rule, roots, error, grants = [], history = true, role = "writer" }: {
  history?: boolean; role?: "reader" | "writer";
  rule: number | null; roots: Root[]; error?: string; grants?: Record<string, unknown>[];
}) {
  await page.route(/@lucide\/svelte\/dist\/lucide-svelte\.js/, route => route.fulfill({ contentType: "text/javascript",
    body: "const icon = () => {};" + [...icons].map(name => `export { icon as ${name} };`).join("") }));
  await page.evaluate(async ({ rule, roots, error, grants, role, history }) => {
    const load = (path: string) => import(path);
    const [{ default: Dialog }, { mount }] = await Promise.all([load("/src/MachineDialog.svelte"), load("/@id/svelte")]);
    const calls: { op: string; args: Record<string, unknown> }[] = [], notices: string[] = [];
    const policy = (expires: number, list: typeof roots, include = history) => ({
      role, limit: role === "writer" ? 5 * 1024 * 1024 : null, checkpoint: role === "writer", history: include, expires,
      roots: list.map((root, i) => ({ space: "root" + i, expires: null, ...root })),
    });
    let current = rule && policy(rule, [{ name: "Photos", state: "current" }]);
    const bridge = { call: async (op: string, args: Record<string, unknown>) => {
      calls.push({ op, args });
      if (op === "serviceAccounts") return { owner: "f".repeat(64), unavailable: 0, accounts: [
        { id: "a".repeat(64), label: "Index builder", local: false, grants, policy: current },
      ] };
      if (op === "grantDriveService") {
        current = policy(Date.now() + Number(args.minutes) * 60_000, roots, Boolean(args.history));
        return { error: error ?? null };
      }
      throw new Error("Unexpected " + op);
    } };
    Object.assign(window, { calls, notices });
    mount(Dialog, { target: document.body, props: {
      bridge, close() {}, changed() {}, success: (s: string) => notices.push(s),
    } });
  }, { rule, roots, error, grants, role, history });
  await page.getByRole("button", { name: /Index builder/ }).click();
}
const seen = (page: Page) => page.evaluate(() => {
  const { calls, notices } = window as unknown as { calls: { op: string; args: Record<string, unknown> }[]; notices: string[] };
  return { notices, sent: calls.filter(c => c.op === "grantDriveService").map(c => c.args) };
});
const renew = async (page: Page) => {
  await page.getByRole("button", { name: "Renew", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Renew Drive-wide access" })).toBeVisible();
};
const submit = async (page: Page) => {
  await page.getByLabel("I want to share all current and future Drive roots").check();
  await page.getByRole("button", { name: "Renew Drive access" }).click();
  await expect(page.getByRole("button", { name: "Stop rule" })).toBeEnabled();
};

test("a Drive rule can be renewed early without stopping it", async ({ sources: page }) => {
  await dialog(page, { rule: Date.now() + 48 * hour, roots: [{ name: "Photos", state: "current" }] });
  await expect(page.getByLabel("Drives with different access")).toHaveCount(0);
  await renew(page);
  // The form keeps the rule's rights and only offers a later end.
  const access = page.getByRole("combobox", { name: "Access" });
  await expect(access).toHaveValue("writer");
  await expect(page.getByRole("combobox", { name: "Writer limit" }).locator("option:checked")).toHaveText("5 MB");
  await expect(page.getByLabel("Allow this service to sign checkpoints")).toBeChecked();
  await expect(page.getByLabel("Include retained version history")).toBeChecked();
  await expect(page.getByRole("combobox", { name: "Expires in" }).locator("option")).toHaveText(["7 days", "30 days", "90 days", "365 days"]);
  await expect(page.getByRole("button", { name: "Renew Drive access" })).toBeDisabled();
  await page.getByRole("combobox", { name: "Expires in" }).selectOption({ label: "30 days" });
  await submit(page);
  await expect(page.getByRole("alert")).toHaveCount(0);
  await expect(page.getByLabel("Drives with different access")).toHaveCount(0);
  expect(await seen(page)).toEqual({ notices: ["Drive access renewed"], sent: [
    { account: "a".repeat(64), role: "writer", minutes: 43200, checkpoint: true, history: true, limit: 5 * 1024 * 1024 },
  ] });
});

for (const role of ["reader", "writer"] as const) test("renewing a " + role + " rule shows where earlier history stays private", async ({ sources: page }) => {
  await dialog(page, { rule: Date.now() + hour / 2, role, history: false,
    roots: [{ name: "Photos", state: "current" }, { name: "Trips", state: "current" }],
    grants: ["Photos", "Trips"].map((name, i) => ({
      name, space: "root" + i, role, checkpoint: role === "writer", history: i === 1,
      limit: role === "writer" ? 5 * 1024 * 1024 : null, inherited: false, above: null, expires: Date.now() + 2 * hour,
    })),
  });
  await expect(page.getByLabel("Drives with different access")).toHaveCount(0);
  await renew(page);
  await page.getByLabel("Include retained version history").check();
  await submit(page);
  const rows = page.getByLabel("Drives with different access").getByRole("listitem");
  await expect(rows).toHaveText([/^Photos keeps its narrower access\. Earlier versions were not added\./]);
  expect((await seen(page)).notices).toEqual(["Drive rule saved. Some drives have different access"]);
});

test("a partial renewal shows what was not renewed", async ({ sources: page }) => {
  await dialog(page, { rule: Date.now() + hour / 2, error: "Could not reach the drive. Check your connection.", roots: [
    { name: "Photos", state: "current" },
    { name: "Books", state: "kept", expires: Date.now() + 2 * hour },
    { name: "Taxes", state: "ended" },
    { name: "Work", state: "pending" },
    { name: "Notes", state: "current" },
  ], grants: [
    { space: "root4", name: "Notes", role: "reader", checkpoint: false, limit: null, history: false, inherited: false, above: null, expires: Date.now() + 2 * hour },
  ] });
  await renew(page);
  await submit(page);
  await expect(page.getByRole("alert")).toHaveText("Could not reach the drive. Check your connection.");
  const rows = page.getByLabel("Drives with different access").getByRole("listitem");
  await expect(rows).toHaveText([/^Books keeps its own access until /, /^Taxes isn’t shared\./, /^Work isn’t up to date yet\./, /^Notes keeps its narrower access\./]);
  expect((await seen(page)).notices).toEqual(["Drive rule saved. Some drives have different access"]);
});

test("a renewal that has not finished syncing reports the error", async ({ sources: page }) => {
  await dialog(page, { rule: Date.now() + hour / 2, error: "Could not reach the drive.", roots: [{ name: "Photos", state: "current" }] });
  await renew(page);
  await submit(page);
  await expect(page.getByRole("alert")).toHaveText("Could not reach the drive.");
  await expect(page.getByLabel("Drives with different access")).toHaveCount(0);
  expect((await seen(page)).notices).toEqual(["Drive rule saved"]);
});

test("a folder shows the access it inherits after its own grant", async ({ sources: page }) => {
  const now = Date.now();
  const grant = { role: "reader", checkpoint: false, limit: null, history: false, inherited: false, above: { role: "writer", expires: now + 48 * hour } };
  await dialog(page, { rule: null, roots: [], grants: [
    { ...grant, space: "one", name: "Reports", expires: now + hour },
    { ...grant, space: "two", name: "Invoices", expires: now - hour },
    { ...grant, space: "three", name: "Notes", expires: now + hour, above: null },
  ] });
  const row = (name: string) => page.locator(".grant").filter({ hasText: name });
  await expect(row("Reports")).toContainText("Then the parent folder gives it write access until ");
  await expect(row("Invoices")).toContainText("Not updated yet. The parent folder gives it write access until ");
  await expect(row("Notes")).not.toContainText("parent folder");
  await row("Reports").getByRole("button", { name: "Remove access" }).click();
  await expect(page.getByText("It won’t open this folder through the parent folder’s access either.")).toBeVisible();
});
