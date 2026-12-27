import { isChunkRead, transferTime, type TransferMeter } from "./meter";
import { apiOrigin, requestOptions } from "./origin";

type Bytes = Uint8Array<ArrayBuffer>;
export const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

export function network(configured: string, meter: TransferMeter,
  state: { closing(): boolean; initializing(): boolean }) {
  const origin = apiOrigin(configured);
  const directRequest = requestOptions(origin);

  function validate(url: string, socket = false) {
    const expected = socket ? origin.replace(/^http/, "ws") : origin;
    const parsed = new URL(url);
    if (parsed.origin !== expected || parsed.username || parsed.password) {
      throw new Error("Only the configured Sync API origin is allowed.");
    }
    return parsed;
  }

  async function responseBytes(res: Response, activity: ReturnType<TransferMeter["request"]>) {
    // Reject unbounded responses before copying them into 32-bit WASM memory.
    const limit = 64 * 1024 * 1024;
    const hint = Number(res.headers.get("content-length"));
    // A read response normally has a known length. Avoid holding a second
    // copy of a whole group. Encoded bodies and proxies can report a different
    // length, so the cap is always enforced on the actual bytes read.
    let direct = Number.isSafeInteger(hint) && hint > 0 && hint <= 10*1024*1024 ?
      new Uint8Array(hint) : undefined;
    const chunks: Bytes[] = [];
    let size = 0;
    const reader = res.body?.getReader();
    if (reader) {
      for (;;) {
        const chunk = await reader.read();
        if (chunk.done) break;
        size += chunk.value.byteLength;
        if (size > limit) {
          await reader.cancel();
          throw new Error("Response exceeded the browser limit.");
        }
        if (res.ok) activity?.received(chunk.value.byteLength);
        const offset = size - chunk.value.byteLength;
        if (direct && size <= direct.length) direct.set(chunk.value,offset);
        else {
          if (direct) {
            chunks.push(direct.subarray(0,offset));
            direct = undefined;
          }
          chunks.push(chunk.value);
        }
      }
    }
    const bytes = direct ? direct.subarray(0,size) : new Uint8Array(size);
    let at = 0;
    for (const chunk of chunks) { bytes.set(chunk, at); at += chunk.length; }
    return bytes;
  }

  async function http(method: string, url: string, headers: [string, string][], body: Bytes,
    timeout: number, controller: AbortController) {
    const timer = setTimeout(() => controller.abort(), timeout);
    let activity: ReturnType<TransferMeter["request"]>;
    let completed: Response | undefined;
    try {
      const target = validate(url);
      activity = meter.request(target, method, body.length);
      // Blob-backed PUTs let the browser stream from its own backing store.
      // Reuse the same body if a safe setup request needs a replay.
      const payload = method === "PUT" && body.length >= 256*1024 ? new Blob([body]) : body;
      const sendRequest = () => fetch(target, {
        method, headers, body: body.length ? payload : undefined,
        ...directRequest, signal: controller.signal,
        // In Chromium a no-store request also bypasses the CORS preflight
        // cache. This POST returns private, no-store and is always sent.
        cache: method === "POST" && target.pathname.endsWith("/commit") ? "default" : "no-store",
      });
      const reading = isChunkRead(target, method);
      for (let attempt = 0; ; attempt++) {
        let res: Response | undefined;
        try {
          const started = transferTime();
          res = await sendRequest();
          const bytes = await responseBytes(res, activity);
          if (res.ok) meter.contacted(started);
          completed = res;
          return [res.status, Array.from(res.headers), bytes];
        } catch (err) {
          if (attempt || state.closing() || controller.signal.aborted) throw err;
          // A broken response stream can arrive after the headers. Only repeat
          // this immutable chunk group, from byte zero, inside its original
          // deadline. No bytes from a partial response reach the Rust reader.
          if (reading) {
            if ((res && !res.ok) || !(err instanceof TypeError ||
                (err instanceof DOMException && err.name === "NetworkError"))) throw err;
          } else {
            // A network switch can interrupt setup after consuming the invite.
            // Only replay a safe or keyed request before receiving headers.
            const safe = method === "GET" || (method === "POST" &&
              headers.some(([name]) => name === "idempotency-key"));
            if (res || !state.initializing() || !safe) throw err;
          }
          await sleep(reading ? 150 : 350);
          if (state.closing()) throw err;
          controller.signal.throwIfAborted();
        }
      }
    } catch (err) {
      if (controller.signal.aborted) throw "timeout";
      throw err;
    } finally {
      clearTimeout(timer);
      activity?.finish(completed, controller.signal.aborted);
    }
  }

  class Connection {
    private frames: Bytes[] = [];
    private queued = 0;
    private ended = false;
    private receiver?: (data: Bytes | null) => void;

    constructor(private ws: WebSocket) {
      ws.binaryType = "arraybuffer";
      ws.onmessage = ({ data }) => {
        if (!(data instanceof ArrayBuffer) || this.queued + data.byteLength > 32 * 1024 * 1024 || this.frames.length >= 512) {
          this.close();
          return;
        }
        const bytes = new Uint8Array(data);
        if (this.receiver) {
          const receive = this.receiver;
          this.receiver = undefined;
          receive(bytes);
        } else {
          this.frames.push(bytes);
          this.queued += bytes.length;
        }
      };
      ws.onclose = () => this.end();
    }

    static async open(url: string) {
      if (typeof WebSocket === "undefined") return null;
      const ws = new WebSocket(validate(url, true), "fsync.v1");
      const connection = new Connection(ws);
      return new Promise<Connection>((resolve, reject) => {
        const timer = setTimeout(() => { ws.close(); reject(new Error("WebSocket timed out.")); }, 15_000);
        ws.onopen = () => {
          clearTimeout(timer);
          if (ws.protocol === "fsync.v1") resolve(connection);
          else { ws.close(); reject(new Error("Unexpected sync protocol.")); }
        };
        ws.onerror = () => { clearTimeout(timer); reject(new Error("WebSocket disconnected.")); };
      });
    }

    send(frame: Bytes) {
      if (this.ws.readyState !== WebSocket.OPEN) throw new Error("WebSocket is closed.");
      this.ws.send(frame);
    }

    recv() {
      const frame = this.frames.shift();
      if (frame) { this.queued -= frame.length; return frame; }
      if (this.ended) return null;
      if (this.receiver) throw new Error("Concurrent WebSocket reads.");
      return new Promise<Bytes | null>(resolve => { this.receiver = resolve; });
    }

    private end() { this.ended = true; this.receiver?.(null); this.receiver = undefined; }
    close() { this.end(); this.ws.close(); }
  }

  return {
    sleep, http,
    connect: Connection.open,
    send: (conn: Connection, frame: Bytes) => conn.send(frame),
    recv: (conn: Connection) => conn.recv(),
    close: (conn: Connection) => conn.close(),
  };
}
