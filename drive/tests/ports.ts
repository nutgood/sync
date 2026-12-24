import { once } from "node:events";
import type { IncomingMessage } from "node:http";
import { connect, createServer, type Server } from "node:net";
import type { Duplex } from "node:stream";

// Keep each socket bound until the whole group has an address. The OS
// can immediately reuse a closed port for another origin in the same test.
export async function loopbackPorts(count: number) {
  const listeners: Server[] = [];
  try {
    for (let i = 0; i < count; i++) {
      const listener = createServer().listen(0, "127.0.0.1");
      await once(listener, "listening");
      listeners.push(listener);
    }
    return listeners.map((listener) => {
      const address = listener.address();
      if (!address || typeof address === "string") throw new Error("Missing loopback address");
      return String(address.port);
    });
  } finally {
    await Promise.all(listeners.map((listener) =>
      new Promise<void>((done) => listener.close(() => done())),
    ));
  }
}

export async function loopbackPort() {
  return (await loopbackPorts(1))[0];
}

// Forward an upgrade between loopback fixtures. Upgraded connections are
// no longer owned by the HTTP server, so track them until teardown.
export function forwardUpgrade(
  port: number, peers: Set<Duplex>, req: IncomingMessage, socket: Duplex, head: Buffer,
) {
  const upstream = connect(port, "127.0.0.1");
  peers.add(socket);
  const stop = () => {
    peers.delete(socket);
    upstream.destroy();
    socket.destroy();
  };
  socket.on("error", stop).on("close", stop);
  upstream.on("error", stop).on("close", stop);
  upstream.on("connect", () => {
    const headers = [req.method + " " + req.url + " HTTP/1.1"];
    for (let n = 0; n < req.rawHeaders.length; n += 2)
      headers.push(req.rawHeaders[n] + ": " + req.rawHeaders[n + 1]);
    upstream.write(headers.join("\r\n") + "\r\n\r\n");
    if (head.length) upstream.write(head);
    socket.pipe(upstream).pipe(socket);
  });
  return upstream;
}
