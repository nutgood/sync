import { expect, test } from "@playwright/test";
import { executeSql } from "../../crates/fsync-web/browser/sqlite-worker";
import type { SqlParameter } from "../../crates/fsync-web/browser/sqlite";

// Capture what crosses from the replica worker into the engine.
async function bind(params: unknown[]) {
  const action = {kind: "run", params};
  await executeSql(action, async () => ({value: {query: {rows: []}}}));
  return action.params;
}

test("SQL numbers keep their exact value and only ambiguous integers are refused", async () => {
  const reals = [0.9452706955539223, -1.5, 5e-324, 6.02e23, Number.MAX_VALUE, 2 ** 63];
  const encoded = await bind(reals) as {real: string}[];
  expect(encoded.map(value => Number(value.real))).toEqual(reals);
  const explicit = await bind([{real: 2}, {real: 2 ** 60}, {real: -0}] satisfies SqlParameter[]) as {real: string}[];
  expect(explicit.map(value => Number(value.real))).toEqual([2, 2 ** 60, -0]);
  expect(await bind([1, -7, Number.MAX_SAFE_INTEGER, 1n, "x", null, true]))
    .toEqual([1, -7, Number.MAX_SAFE_INTEGER, {integer: "1"}, "x", null, true]);
  for (const value of [2 ** 53, 2 ** 60, -(2 ** 63)]) await expect(bind([value])).rejects.toThrow("bigint");
  for (const value of [NaN, Infinity, {real: Infinity}, {real: "1"}, {}]) await expect(bind([value])).rejects.toThrow(TypeError);
});
