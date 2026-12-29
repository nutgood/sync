import { expect, type Request } from "@playwright/test";
import manifest from "../src/office/engine.json" with { type: "json" };

// Every file must finish once. A retry is valid only after a network
// failure or a temporary HTTP error, never after a successful download.
export async function expectOfficeDownload(requests: Request[]) {
  const paths = requests.map(r => new URL(r.url()).pathname);
  const expected = manifest.map(item => "/zetaoffice_latest/" + item.name);
  expect([...new Set(paths)].sort()).toEqual(expected.sort());
  for (const path of expected) {
    const attempts = requests.filter((_, i) => paths[i] === path);
    expect(attempts.length, path).toBeLessThanOrEqual(2);
    if (attempts.length === 2 && !attempts[0].failure()) {
      expect([408, 500, 502, 503, 504], path).toContain((await attempts[0].response())?.status());
    }
    const last = attempts.at(-1)!;
    expect(last.failure(), path).toBeNull();
    expect((await last.response())?.ok(), path).toBe(true);
  }
}
