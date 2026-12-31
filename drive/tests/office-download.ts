import { expect, type BrowserContext, type Request } from "@playwright/test";
import manifest from "../src/office/engine.json" with { type: "json" };

// route.abort drops a request before headers. For a mid-body connection
// loss, mark the response with a 202 and fail its second read.
export async function interruptOfficeBody(context: BrowserContext, waitForProgress = false) {
  await context.addInitScript(wait => {
    if (location.pathname !== "/office/v1/download") return;
    const original = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const response = await original(input, init);
      if (response.status !== 202) return response;
      const ready = wait && new Promise<void>(done => {
        addEventListener("drop-office-body", () => done(), { once: true });
      });
      let started = false;
      return new Response(new ReadableStream({
        async pull(controller) {
          if (started) {
            if (ready) await ready;
            controller.error(new TypeError("Connection lost"));
            return;
          }
          started = true;
          controller.enqueue(new Uint8Array(1024 * 1024));
        },
      }, { highWaterMark: 0 }));
    };
  }, waitForProgress);
}

// Every file must finish once. A retry is valid only after a network
// failure or a temporary HTTP error, never after a successful download.
// The browser reports failed requests here. The installer test in
// office-host.spec.ts also checks the byte counts for each interruption.
export async function expectOfficeDownload(requests: Request[]) {
  const paths = requests.map(r => new URL(r.url()).pathname);
  const expected = manifest.map(item => "/zetaoffice_latest/" + item.name);
  expect([...new Set(paths)].sort()).toEqual(expected.sort());
  for (const path of expected) {
    const attempts = requests.filter((_, i) => paths[i] === path);
    expect(attempts.length, path).toBeLessThanOrEqual(3);
    for (const attempt of attempts.slice(0, -1)) {
      if (attempt.failure()) continue;
      expect(attempts, path).toHaveLength(2);
      expect([408, 500, 502, 503, 504], path).toContain((await attempt.response())?.status());
    }
    const last = attempts.at(-1)!;
    expect(last.failure(), path).toBeNull();
    expect((await last.response())?.ok(), path).toBe(true);
  }
}
