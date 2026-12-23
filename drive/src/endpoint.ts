// The operator installs this value in the static HTML. Never take an endpoint
// from an account name, browser storage, URL parameter, share link or discovery.
function endpoint() {
  const raw = typeof document === "undefined"
    ? (self as unknown as DedicatedWorkerGlobalScope).name.split("#", 1)[0]
    : document.querySelector<HTMLMetaElement>('meta[name="sync-api"]')?.content;
  if (!raw) return location.origin;
  const url = new URL(raw);
  if (url.origin !== raw || (url.protocol !== "https:" &&
    (url.protocol !== "http:" || location.protocol === "https:" ||
      !/^(localhost|127\.\d+\.\d+\.\d+|\[::1\])$/.test(url.hostname)))) {
    throw new Error("Invalid Sync API origin.");
  }
  return url.origin;
}

export const syncOrigin = endpoint();
export const identityURL = syncOrigin + "/v1/identity/";
// Firefox can send Origin: null for worker POSTs under no-referrer. A
// same-origin policy still excludes referrers from cross-origin requests.
export const directRequest = {
  credentials: "omit", mode: syncOrigin === location.origin ? "same-origin" : "cors",
  redirect: "error", referrerPolicy: "same-origin", cache: "no-store",
} as const;
