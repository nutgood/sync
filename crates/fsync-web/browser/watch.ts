import type { Change } from "./wire.js";

export type WatchOptions = {
  signal?: AbortSignal;
  onError?(error: Error): void;
};

/** One live subscription per observer. Register before reading the first
 * snapshot and fold a burst of changes into at most one pending re-read. */
export class Watches {
  private all = new Map<(event: Change) => void, (error?: Error) => void>();
  private closed = false;
  constructor(private onError?: (error: Error) => void) {}

  change(event: Change) {
    for (const notify of this.all.keys()) notify(event);
  }
  close(error?: Error) {
    this.closed = true;
    for (const stop of this.all.values()) stop(error);
  }

  watch<T>(
    read: () => Promise<T>, receive: (value: T) => void,
    {signal, onError}: WatchOptions = {},
  ) {
    if (this.closed) throw new Error("Sync is closed.");
    let busy = false;
    let again = false;
    let stopped = false;
    const stop = () => {
      stopped = true;
      this.all.delete(changed);
      signal?.removeEventListener("abort", stop);
    };
    const ended = (error?: Error) => {
      stop();
      // Fatal connection failures also reach the client's onError handler.
      if (error && onError) queueMicrotask(() => onError(error));
    };
    const refresh = async () => {
      if (stopped) return;
      if (busy) { again = true; return; }
      busy = true;
      try {
        do {
          again = false;
          const value = await read();
          if (!stopped) receive(value);
        } while (again && !stopped);
      } catch (error) {
        if (stopped) return;
        stop();
        const report = onError ?? this.onError ?? (e => globalThis.reportError(e));
        queueMicrotask(() => report(error as Error));
      } finally { busy = false; }
    };
    // A mounted path may actually live in a different space.
    const changed = (event: Change) => {
      if (event.type === "changed" || event.type === "verificationFailed") void refresh();
    };
    if (!signal?.aborted) {
      this.all.set(changed, ended);
      signal?.addEventListener("abort", stop, {once: true});
      void refresh();
    }
    return stop;
  }
}
