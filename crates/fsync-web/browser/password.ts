// Import the optional local unlock password before crossing a worker boundary.
export function passwordKey(password: string) {
  return crypto.subtle.importKey("raw", new TextEncoder().encode(password), "PBKDF2", false, ["deriveBits", "deriveKey"]);
}
