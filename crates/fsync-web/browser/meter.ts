// Compare events from a shared worker and its tabs on the same monotonic
// timeline, including when the operating system adjusts the wall clock.
export const transferTime = () => performance.timeOrigin + performance.now();

// Grouping changes the wire format only. Both routes are replayable
// reads and contribute bytes to the same download meter.
export const isChunkRead = (url: URL, method: string) => method === "POST" &&
  (url.pathname.endsWith("/chunks/read") || url.pathname.endsWith("/chunks/read-batch"));

// Only aggregate counters cross the worker boundary. Keep neither request
// paths nor response contents, and never persist activity between sessions.
export function emptyTransfers() {
  return {
    preparing: false, uploading: 0, downloading: 0, publishing: 0, checking: 0,
    up: 0, down: 0, upRate: 0, downRate: 0,
    lastContact: 0, lastConfirmedStart: 0, lastCheck: 0, lastUpload: 0, lastDownload: 0, lastCommit: 0,
    delay: "", retryAt: 0,
  };
}
export type Transfers = ReturnType<typeof emptyTransfers>;
type Lane = "uploading" | "downloading" | "publishing";

// Fetch exposes streamed download progress but no portable sent-byte count.
// Credit uploads when the host acknowledges a chunk. Spread the bytes over
// the measured request interval, clipping contributions to a five-second window.
const windowMs = 5000;
type Sample = { start: number; end: number; bytes: number };
class Rate {
  samples: Sample[] = [];
  add(start: number, end: number, bytes: number) {
    if (!bytes) return;
    const last = this.samples.at(-1);
    if (last && end - last.end < 80 && Math.abs(start - last.start) < 80) {
      last.end = end;
      last.start = Math.min(last.start, start);
      last.bytes += bytes;
    } else {
      this.samples.push({ start, end, bytes });
    }
  }
  read(now: number) {
    const cutoff = now - windowMs;
    this.samples = this.samples.filter(sample => sample.end > cutoff);
    let bytes = 0;
    let oldest = now;
    for (const s of this.samples) {
      oldest = Math.min(oldest, s.start);
      bytes += s.bytes * Math.min(1, (s.end - cutoff) / Math.max(s.end - s.start, 1));
    }
    return Math.round(bytes * 1000 / Math.min(windowMs, Math.max(1000, now - oldest)));
  }
}

export class TransferMeter {
  private data = emptyTransfers();
  private up = new Rate();
  private down = new Rate();
  private timer?: ReturnType<typeof setTimeout>;
  private last = -Infinity;
  private wasBusy = false;
  private delayed?: Lane;

  constructor(private emit: (data: Transfers) => void) {}

  private publish = () => {
    clearTimeout(this.timer);
    this.timer = undefined;
    const now = performance.now();
    // Throttle progress, but never leave a finished transfer showing
    // "Syncing" until the next sample. Only bypass the timer if the UI
    // actually received a busy state.
    const busy = !!(this.data.preparing || this.data.checking || this.data.uploading ||
      this.data.publishing || this.data.downloading);
    if ((!this.wasBusy || busy) && now - this.last < 180) {
      this.timer = setTimeout(this.publish, Math.ceil(180 - (now - this.last)));
      return;
    }
    this.last = now;
    this.wasBusy = busy;
    this.data.upRate = this.up.read(now);
    this.data.downRate = this.down.read(now);
    this.emit({ ...this.data });
    if (this.up.samples.length || this.down.samples.length)
      this.timer = setTimeout(this.publish, 500);
  };

  contacted(started: number) {
    // A buffered response can finish after a disconnect. Keep the wall
    // clock for display and the latest successful start for connectivity.
    this.data.lastContact = Date.now();
    this.data.lastConfirmedStart = Math.max(this.data.lastConfirmedStart, started);
    this.publish();
  }

  private resume() {
    this.delayed = undefined;
    this.data.delay = "";
    this.data.retryAt = 0;
  }

  async check<T>(run: () => Promise<T>) {
    this.data.checking++;
    this.publish();
    try {
      const result = await run();
      if (!(result as { offline?: boolean } | undefined)?.offline) {
        this.data.lastCheck = Date.now();
        if (this.delayed !== "downloading") this.resume();
      }
      return result;
    } finally {
      this.data.checking--;
      this.publish();
    }
  }

  preparing(value: boolean) {
    this.data.preparing = value;
    this.publish();
  }

  request(url: URL, method: string, bytes: number) {
    const commit = method === "POST" && url.pathname.endsWith("/commit");
    const lane: Lane | null = method === "PUT" && url.pathname.endsWith("/chunks") ? "uploading" :
      isChunkRead(url, method) ? "downloading" :
      commit || (method === "POST" && url.pathname.endsWith("/log")) ? "publishing" : null;
    if (!lane) return;
    this.data[lane]++;
    const started = performance.now();
    let previous = started;
    this.publish();
    return {
      received: (length: number) => {
        if (lane !== "downloading" || !length) return;
        const now = performance.now();
        this.down.add(previous, now, length);
        previous = now;
        this.data.down += length;
        this.data.lastDownload = Date.now();
        this.publish();
      },
      finish: (response?: Response, aborted = false) => {
        this.data[lane]--;
        if (response?.ok) {
          if (this.delayed === lane) this.resume();
          if (lane === "uploading" || commit) {
            this.up.add(started, performance.now(), bytes);
            this.data.up += bytes;
            this.data.lastUpload = Date.now();
          }
          if (lane === "publishing") {
            this.data.lastCommit = Date.now();
          }
        } else if (!aborted && lane !== "downloading" && (!response || response.status === 429 || response.status >= 500)) {
          this.delayed = lane;
          this.data.delay = response?.status === 429 ? "Server rate limit" :
            response ? "Server temporarily unavailable" : "Network interrupted";
          const retry = response?.headers.get("retry-after");
          this.data.retryAt = retry && /^\d{1,7}$/.test(retry) ? Date.now() + Number(retry) * 1000 : 0;
        }
        this.publish();
      },
    };
  }
}
