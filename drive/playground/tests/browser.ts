import { test as base, expect, type Page } from "@playwright/test";
import { readFileSync } from "node:fs";
import ts from "typescript";
import type { Snapshot, Update } from "../src/model";

export { expect };
export const dist = new URL("../../../dist/", import.meta.url);
export const offline = new URL("sync-playground.html", dist).href;
export function button(page: Page, name: string | RegExp) {
  return page.getByRole("button", { name, exact: typeof name === "string" });
}

export async function sendAndSync(page: Page) {
  const name = await page.getByRole("textbox", { name: "File name", exact: true }).inputValue();
  await button(page, "Send & sync").click();
  // Pairing already has an Inspect transaction button. Wait for this write
  // to finish before reading its trace or switching to another workspace.
  await expect(page.getByRole("status").getByText("Sync " + name.trim(), { exact: true })).toBeVisible();
}

// Run the same replay code as the UI against each independent snapshot the
// server sends. Keep the actual rows in the page, out of test logs and reports.
type Model = typeof import("../src/model");
type Audit = {
  problems: string[];
  snapshots: number;
  rollbacks: number;
  requests: number;
  tables: string[];
  // The saved limit of each account, and the workers that still run.
  quotas: unknown[];
  workers: number;
};
declare global {
  interface Window {
    audit: Audit;
  }
}
function listen(model: Model) {
  const audit: Audit = window.audit = {
    problems: [], snapshots: 0, rollbacks: 0, requests: 0, tables: [], quotas: [], workers: 0,
  };
  const sorted = (_: string, value: unknown) => {
    if (value && typeof value === "object" && !Array.isArray(value)) {
      return Object.fromEntries(Object.entries(value).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0));
    }
    return value;
  };
  window.Worker = class extends Worker {
    constructor(url: string | URL, options?: WorkerOptions) {
      super(url, options);
      audit.workers++;
      let last: Snapshot | undefined;
      this.addEventListener("message", ({ data }: MessageEvent<Update>) => {
        if (data.fatal) audit.problems.push("Worker stopped");
        if (!data.state) return;
        const start = last ?? model.empty(data.state);
        last = data.state;
        audit.snapshots++;
        if (data.dropped) audit.problems.push("Lost trace events");
        // The page counts calls and shows replies within one action. Each
        // request must arrive together with its reply.
        const ids = (kind: string, id: "id" | "request") =>
          data.events.filter(e => e.kind === kind).map(e => e[id]).sort((a, b) => a! - b!).join();
        if (ids("request", "id") !== ids("response", "request")) {
          audit.problems.push("Snapshot " + audit.snapshots + " separates a request from its reply");
        }
        audit.requests += data.events.filter(e => e.kind === "request").length;
        audit.rollbacks += data.events.filter(e => e.kind === "tx" && !e.ok).length;
        const result = model.replay(start.tables, data.events, Infinity);
        audit.tables = Object.keys(data.state.tables);
        audit.quotas = data.state.tables.account.rows.map(row => row.fields?.quota_override ?? null);
        for (const name of audit.tables) {
          if (JSON.stringify(result[name], sorted) !== JSON.stringify(data.state.tables[name], sorted)) {
            audit.problems.push("Snapshot " + audit.snapshots + " disagrees with replay for " + name);
          }
        }
      });
    }
    terminate() {
      audit.workers--;
      super.terminate();
    }
  };
}
const source = readFileSync(new URL("../src/model.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
});
const instrumentation = "(() => { const exports = {}; " + outputText + "\n(" + listen.toString() + ")(exports); })();";

export const test = base.extend({
  page: async ({ page }, use) => {
    const errors: string[] = [];
    page.on("pageerror", e => errors.push(e.message));
    page.on("request", r => {
      if (/^https?:/.test(r.url()) && !r.url().startsWith("https://demo.invalid/")) {
        errors.push("External request to " + new URL(r.url()).origin);
      }
    });
    await page.addInitScript({ content: instrumentation });
    await use(page);
    expect(errors).toEqual([]);
    const audit = await page.evaluate(() => window.audit);
    expect(audit.problems).toEqual([]);
    expect(audit.snapshots).toBeGreaterThan(0);
  },
});
