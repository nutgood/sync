// Web Locks release automatically after a tab crash, even if no detach
// message was delivered. The lock name never contains an account or token.
export function holdTab(name: string, signal: AbortSignal): Promise<string> {
  return new Promise((resolve, reject) => {
    navigator.locks.request(name, {signal}, () => {
      signal.throwIfAborted();
      resolve(name);
      return new Promise<void>(release => signal.addEventListener("abort", () => release(), {once: true}));
    }).catch(reject);
  });
}
