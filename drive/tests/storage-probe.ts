import { expect, type APIRequestContext } from "@playwright/test";
import type { StorageSample } from "../src/admin/api";

// Confirm the operator sees what this deployment is actually using. Send the
// password to the private login endpoint only. Avoid including it in failures.
export async function checkStorage(
  request: APIRequestContext, origin: string, key: string, tls: boolean,
) {
  const url=origin+"/admin/api";
  const login=await request.post(url+"/login",{headers:{Authorization:"Bearer "+key}});
  expect(login.status()).toBe(200);
  const headers={Authorization:"Bearer "+(await login.json()).session};
  try {
    const response=await request.get(url+"/storage",{headers});
    expect(response.status()).toBe(200);
    const sample:StorageSample=await response.json();
    const db=sample.database;
    if (db?.kind!=="postgres") throw new Error("Expected PostgreSQL storage measurements");
    expect(db.version).toMatch(/^19\.\d+$/);
    expect(db.writable).toBe(true);
    expect(db.tls).toMatch(tls?/^TLSv1\.[23]$/:/^off$/);
    expect(db.poolOpen).toBeGreaterThan(0);
    expect(db.poolIdle).toBeLessThanOrEqual(db.poolOpen);
    expect(db.bytes).toBeGreaterThan(0);
    expect(sample.volume?.available).toBeGreaterThan(0);
  } finally {
    await request.delete(url+"/session",{headers});
  }
}
