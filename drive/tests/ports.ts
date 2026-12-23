import { once } from "node:events";
import { createServer, type Server } from "node:net";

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
