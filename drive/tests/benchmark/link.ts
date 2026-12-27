// Stream the real browser traffic, including WebSockets, through a loopback
// relay. All connections share a serialization budget in each direction.
// This models bandwidth and propagation delay, not TCP loss or slow start.
import { createConnection, createServer, type Socket } from "node:net";
import { once } from "node:events";
import { loopbackPorts } from "../ports";

export const profiles = {
  local: { up: 0, down: 0, rtt: 0 },
  fiber: { up: 1000, down: 1000, rtt: 10 },
  home: { up: 50, down: 250, rtt: 40 },
  remote: { up: 200, down: 200, rtt: 150 },
  mobile: { up: 10, down: 40, rtt: 90 },
  // Exercise the first-request budget and long uploads.
  limited: { up: 2, down: 20, rtt: 80 },
  // A single 4 MiB part would take more than a minute to cross this uplink.
  edge: { up: 0.5, down: 5, rtt: 160 },
  // Verify that the download window fits the transport deadline.
  narrow: { up: 100, down: 3, rtt: 100 },
} as const;
export type Profile = keyof typeof profiles;

// Keep generated inputs bounded, but allow an opt-in transfer past the
// 32-bit byte offset boundary (4,295 decimal MB). Defaults stop at 1 GB.
export function validFileSize(mb: number) {
  return Number.isSafeInteger(mb) && mb >= 1 && mb <= 5_000;
}

// One timed trial includes both directions. At 2 Mbps a 1 GB upload
// alone takes at least 4,000 seconds, longer than the usual test budget.
export function transferTimeout(network: Profile, mb: number) {
  const {up, down} = profiles[network];
  const wireMs = 8_000 * mb * ((up ? 1 / up : 0) + (down ? 1 / down : 0));
  return Math.max(40 * 60_000, Math.ceil(wireMs * 1.5) + 60_000);
}

export function suiteTimeout(network: Profile, sizes: number[], repeat: number) {
  const ms = sizes.reduce((sum, mb) => sum + transferTimeout(network, mb), 0);
  // Larger timer delays can wrap to 1 ms in Node.
  return Math.min(2_147_483_647, ms * repeat);
}

class Lane {
  bytes = 0;
  next = 0;
  maxQueued = 4 * 1024 * 1024;
  constructor(public mbps = 0, public delay = 0) {}

  attach(source:Socket, target:Socket) {
    const queue:{ at:number; data:Buffer }[] = [];
    let pending = 0;
    let drain = false;
    let timer:NodeJS.Timeout | undefined;
    const flush = () => {
      timer = undefined;
      while (queue.length > 0 && !target.destroyed) {
        const wait = queue[0].at - performance.now();
        if (wait >= 1) {
          timer = setTimeout(flush, wait);
          break;
        }
        const chunk = queue.shift()!.data;
        pending -= chunk.length;
        this.bytes += chunk.length;
        if (!target.write(chunk)) {
          drain = true;
          target.once("drain", () => { drain = false; flush(); });
          break;
        }
      }
      if (!drain && pending < this.maxQueued) source.resume();
      if (source.readableEnded && !queue.length) target.end();
    };
    source.on("data", (data:Buffer) => {
      const ms = this.mbps ? data.length / (125 * this.mbps) : 0;
      this.next = Math.max(performance.now(), this.next) + ms;
      queue.push({ at:this.next + this.delay, data });
      pending += data.length;
      if (pending >= this.maxQueued || drain) source.pause();
      if (!timer && !drain) flush();
    });
    source.on("end", () => { if (!queue.length) target.end(); });
    target.on("close", () => { clearTimeout(timer); source.destroy(); });
  }
}

export async function relay() {
  const [backend, proxy, web] = await loopbackPorts(3);
  const port = Number(backend);
  const sockets = new Set<Socket>();
  const up = new Lane(), down = new Lane();
  let reads: {singleReads:number;groupedReads:number}|undefined;
  let calls: string[] | undefined;
  let connected = true;
  const server = createServer({allowHalfOpen:true}, client => {
    if (!connected) { client.destroy(); return; }
    const host = createConnection({host:"127.0.0.1",port,allowHalfOpen:true});
    for (const socket of [client,host]) {
      sockets.add(socket);
      socket.setNoDelay();
      socket.on("error", () => socket.destroy());
      socket.on("close", () => sockets.delete(socket));
    }
    // This loopback benchmark uses HTTP/1.1. Count only request lines in
    // the save interval. Playwright page listeners miss SharedWorker reads.
    // Carry one partial line per socket in case a write splits the path.
    let tail = "";
    client.on("data",(chunk:Buffer)=>{
      if (!reads && !calls) return;
      const text=tail+chunk.toString("latin1");
      // The browser does not pipeline HTTP/1.1. Count complete request
      // lines only and discard query strings, identifiers and bodies.
      if (calls) {
        for (const m of text.matchAll(/(GET|HEAD|POST|PUT|PATCH|DELETE|OPTIONS) (\/v1\/[^?\s]*|\/\.well-known\/fsync\.json)(?:\?[^\s]*)? HTTP\/1\.1\r\n/g)) {
          calls.push(m[1]+" "+m[2].replace(/[a-f0-9]{32,}/g, ":id"));
        }
      }
      if (reads) for (const match of text.matchAll(/POST \/v1\/spaces\/[a-f0-9]{32}\/chunks\/read(-batch)? HTTP\/1\.1\r\n/g)) {
        if (match[1]) reads.groupedReads++;
        else reads.singleReads++;
      }
      tail=text.slice(Math.max(text.lastIndexOf("\n")+1,text.length-1024));
    });
    up.attach(client,host);
    down.attach(host,client);
  });
  server.listen(Number(proxy), "127.0.0.1");
  await once(server, "listening");
  const origin = "http://127.0.0.1:" + proxy;
  return {
    origin, up, down,
    countRequests() {
      calls = [];
      return calls;
    },
    countReads() {
      reads = {singleReads:0,groupedReads:0};
      return reads;
    },
    backend: "http://127.0.0.1:" + backend,
    web: "http://127.0.0.1:" + web,
    profile(name:Profile) {
      const p = profiles[name];
      up.mbps = p.up;
      down.mbps = p.down;
      up.delay = down.delay = p.rtt / 2;
    },
    online(enabled: boolean) {
      connected = enabled;
      if (!enabled) for (const socket of sockets) socket.destroy();
    },
    close() {
      server.close();
      for (const socket of sockets) socket.destroy();
    },
  };
}

// Drop from fiber to a 3 Mbps download after the reader has filled its
// window. Keep queued traffic and every connection across both changes.
export function slowDownload(link: Awaited<ReturnType<typeof relay>>) {
  const start = link.down.bytes;
  const slowMs = 100_000;
  let slowedAt = 0, restoredAt = 0;
  let restore: NodeJS.Timeout | undefined;
  const watch = setInterval(() => {
    if (link.down.bytes - start < 70_000_000) return;
    clearInterval(watch);
    slowedAt = link.down.bytes - start;
    link.profile("narrow");
    restore = setTimeout(() => {
      restoredAt = link.down.bytes - start;
      link.profile("fiber");
    }, slowMs);
  }, 8);
  return {
    stop() {
      clearInterval(watch);
      clearTimeout(restore);
      link.profile("fiber");
    },
    report() {
      if (slowedAt < 70_000_000 || restoredAt <= slowedAt)
        throw Error("The download did not span both link changes");
      return {network: "fiber-narrow-fiber", slowedAt, restoredAt, slowProfile: profiles.narrow, slowMs};
    },
  };
}
