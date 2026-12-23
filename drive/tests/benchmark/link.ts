// Stream the real browser traffic, including WebSockets, through a loopback
// relay. All connections share a serialization budget in each direction.
// This models bandwidth and propagation delay, not TCP loss or slow start.
import { createConnection, createServer, type Socket, type Server } from "node:net";
import { once } from "node:events";

export const profiles = {
  local: { up: 0, down: 0, rtt: 0 },
  fiber: { up: 1000, down: 1000, rtt: 10 },
  home: { up: 50, down: 250, rtt: 40 },
  remote: { up: 200, down: 200, rtt: 150 },
  mobile: { up: 10, down: 40, rtt: 90 },
  // Opt in with a smaller file to exercise the first-request budget.
  limited: { up: 2, down: 20, rtt: 80 },
  // Verify that the download window fits the transport deadline.
  narrow: { up: 100, down: 3, rtt: 100 },
} as const;
export type Profile = keyof typeof profiles;

export async function listen(server:Server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("Missing loopback port");
  return address.port;
}

export async function availablePort() {
  const server = createServer();
  const port = await listen(server);
  server.close();
  await once(server,"close");
  return port;
}

class Lane {
  bytes = 0;
  next = 0;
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
      if (!drain && pending < 4 * 1024 * 1024) source.resume();
      if (source.readableEnded && !queue.length) target.end();
    };
    source.on("data", (data:Buffer) => {
      const ms = this.mbps ? data.length / (125 * this.mbps) : 0;
      this.next = Math.max(performance.now(), this.next) + ms;
      queue.push({ at:this.next + this.delay, data });
      pending += data.length;
      if (pending >= 4 * 1024 * 1024 || drain) source.pause();
      if (!timer && !drain) flush();
    });
    source.on("end", () => { if (!queue.length) target.end(); });
    target.on("close", () => { clearTimeout(timer); source.destroy(); });
  }
}

export async function relay(port:number) {
  const sockets = new Set<Socket>();
  const up = new Lane(), down = new Lane();
  const server = createServer({allowHalfOpen:true}, client => {
    const host = createConnection({host:"127.0.0.1",port,allowHalfOpen:true});
    for (const socket of [client,host]) {
      sockets.add(socket);
      socket.setNoDelay();
      socket.on("error", () => socket.destroy());
      socket.on("close", () => sockets.delete(socket));
    }
    up.attach(client,host);
    down.attach(host,client);
  });
  const origin = "http://127.0.0.1:" + await listen(server);
  return {
    origin, up, down,
    profile(name:Profile) {
      const p = profiles[name];
      up.mbps = p.up;
      down.mbps = p.down;
      up.delay = down.delay = p.rtt / 2;
    },
    close() {
      server.close();
      for (const socket of sockets) socket.destroy();
    },
  };
}
