import type { Token } from "marked";
import { assetError, OutdatedError } from "../release";

export type Preview = Token[] | "complex" | "unavailable" | "outdated";

// Allow one fresh worker after a failed load. Never repeat a parse that
// hit a document limit. Changing the text cancels the worker and its timers.
export function previewMarkdown(text: string, show: (result: Preview) => void) {
  let active: Worker | undefined;
  let timer: number;
  let attempts = 0;
  let stopped = false;

  function stop() {
    clearTimeout(timer);
    active?.terminate();
    active = undefined;
  }
  function finish(result: Preview) {
    stop();
    show(result);
  }
  function failed() {
    stop();
    if (attempts < 2) timer = window.setTimeout(start, 150);
    else void assetError().then(error => {
      if (!stopped) show(error instanceof OutdatedError ? "outdated" : "unavailable");
    });
  }
  function start() {
    attempts++;
    let worker: Worker;
    try {
      worker = new Worker(new URL("./markdown.worker.ts", import.meta.url), { type: "module" });
    } catch {
      failed();
      return;
    }
    active = worker;
    timer = window.setTimeout(failed, 5000);
    worker.onerror = worker.onmessageerror = (event: Event) => {
      event.preventDefault();
      if (active === worker) failed();
    };
    worker.onmessage = ({ data }: MessageEvent<"ready" | Token[] | null>) => {
      if (active !== worker) return;
      if (data === "ready") {
        clearTimeout(timer);
        timer = window.setTimeout(() => finish("complex"), 3500);
        worker.postMessage(text);
      } else {
        finish(data ?? "complex");
      }
    };
  }

  if (text.length > 512 * 1024) show("complex");
  else start();
  return () => { stopped = true; stop(); };
}
