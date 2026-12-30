// Only used where the shared worker cannot clone CryptoKey. The owning
// engine holds the storage lock. The document never receives key bytes.
import { BrowserPasswordError } from "./password";
import { storage } from "./store";

const scope = self as unknown as DedicatedWorkerGlobalScope;
scope.onmessage = ({data: port}: MessageEvent<MessagePort>) => {
  port.onmessage = async ({data: {origin, instance, user}}) => {
    let raw: Uint8Array<ArrayBuffer> | undefined;
    try {
      raw = await storage("sync", origin).Replica.unlockProvider({mode: "automatic"}, instance, user);
      port.postMessage(raw, [raw.buffer]);
    } catch (error) {
      port.postMessage(error instanceof BrowserPasswordError ? "password" : false);
    } finally {
      if (raw?.byteLength) raw.fill(0);
      port.close();
      scope.close();
    }
  };
};
