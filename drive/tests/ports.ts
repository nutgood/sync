import { createServer } from "node:net";

// Choose a free loopback port independently of the user's service or .env.
export async function loopbackPort() {
  const listener = createServer();
  await new Promise<void>((done,fail) => {
    listener.once("error",fail);
    listener.listen(0,"127.0.0.1",done);
  });
  const address = listener.address();
  await new Promise<void>(done => listener.close(() => done()));
  if (!address || typeof address === "string") throw new Error("Missing loopback address");
  return String(address.port);
}
