// Import the optional local unlock password before crossing a worker boundary.
export function passwordKey(password: string) {
  return crypto.subtle.importKey("raw", new TextEncoder().encode(password), "PBKDF2", false, ["deriveBits", "deriveKey"]);
}

// The key worker can report this condition to its caller without
// forwarding any storage error details across the port.
export class BrowserPasswordError extends Error {
  constructor() { super("Couldn’t unlock this browser. Check your browser password. You can also recover on a different browser with your recovery key."); }
}
