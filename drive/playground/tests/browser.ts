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

// Run the same replay code as the UI against each independent snapshot the
// server sends. Keep the actual rows in the page, out of test logs and reports.
type Model = typeof import("../src/model");
type Audit = {
  problems: string[];
  snapshots: number;
  rollbacks: number;
  requests: number;
  tables: string[];
};
declare global {
  interface Window {
    audit: Audit;
  }
}
function listen(model: Model) {
  const audit: Audit = window.audit = {
    problems: [], snapshots: 0, rollbacks: 0, requests: 0, tables: [],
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
      let last: Snapshot | undefined;
      this.addEventListener("message", ({ data }: MessageEvent<Update>) => {
        if (data.fatal) audit.problems.push("Worker stopped");
        if (!data.state) return;
        const start = last ?? model.empty(data.state);
        last = data.state;
        audit.snapshots++;
        if (data.dropped) audit.problems.push("Lost trace events");
        audit.requests += data.events.filter(e => e.kind === "request").length;
        audit.rollbacks += data.events.filter(e => e.kind === "tx" && !e.ok).length;
        const result = model.replay(start.tables, data.events, Infinity);
        audit.tables = Object.keys(data.state.tables);
        for (const name of audit.tables) {
          if (JSON.stringify(result[name], sorted) !== JSON.stringify(data.state.tables[name], sorted)) {
            audit.problems.push("Snapshot " + audit.snapshots + " disagrees with replay for " + name);
          }
        }
      });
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
