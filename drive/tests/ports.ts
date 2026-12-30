import { once } from "node:events";
import type { IncomingMessage } from "node:http";
import { connect, createServer, type Server } from "node:net";
import type { Duplex } from "node:stream";

// A provider or a parallel worker can reuse a port as soon as it closes.
// Keep each address reserved until its own server is ready to bind it.
export async function withLoopbackPorts<T>(
  count: number,
  run: (ports: { port: string; release: () => Promise<void> }[]) => T | Promise<T>,
) {
  const listeners: Server[] = [];
  const release = async (listener: Server) => {
    if (listener.listening) await new Promise<void>(done => listener.close(() => done()));
  };
  try {
    for (let i = 0; i < count; i++) {
      const listener = createServer(socket => socket.destroy()).listen(0, "127.0.0.1");
      await once(listener, "listening");
      listeners.push(listener);
    }
    const ports = listeners.map((listener) => {
      const address = listener.address();
      if (!address || typeof address === "string") throw new Error("Missing loopback address");
      return { port: String(address.port), release: () => release(listener) };
    });
    return await run(ports);
  } finally {
    await Promise.all(listeners.map(release));
  }
}

export function loopbackPorts(count: number) {
  return withLoopbackPorts(count, ports => ports.map(item => item.port));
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
