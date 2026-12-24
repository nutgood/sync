import type { Page } from "@playwright/test";

export type Span = [number, number];
declare global { interface Window { requestedRanges: (Span|null)[] } }

// Record the actual requests to the encrypted reader, including any
// accidental whole-file fallback. Never log link URLs or account data.
export async function observe(page: Page) {
  await page.addInitScript(() => {
    window.requestedRanges = [];
    for (const proto of [Worker.prototype, MessagePort.prototype]) {
      proto.postMessage = new Proxy(proto.postMessage, {
        apply(send, receiver, args) {
          const [message] = args;
          if (message?.request?.op === "read" && message.preview === "previews")
            window.requestedRanges.push(message.request.range ?? null);
          return Reflect.apply(send, receiver, args);
        }
      });
    }
  });
}
