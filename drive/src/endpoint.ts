import { apiOrigin, requestOptions } from "../../crates/fsync-web/browser/origin";

// The operator installs this value in the static HTML. Never take an endpoint
// from an account name, browser storage, URL parameter, share link or discovery.
function endpoint() {
  const raw = typeof document === "undefined"
    ? (self as unknown as DedicatedWorkerGlobalScope).name.split("#", 1)[0]
    : document.querySelector<HTMLMetaElement>('meta[name="sync-api"]')?.content;
  return apiOrigin(raw || location.origin);
}

export const syncOrigin = endpoint();
export const identityURL = syncOrigin + "/v1/identity/";
export const directRequest = requestOptions(syncOrigin);
