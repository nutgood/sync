// Accept only an application-configured origin, never an arbitrary path,
// redirect, URL parameter, file reference or discovery result.
export function apiOrigin(raw: string) {
  const url = new URL(raw);
  if (url.origin !== raw || (url.protocol !== "https:" &&
    (url.protocol !== "http:" || location.protocol === "https:" ||
      !/^(localhost|127\.\d+\.\d+\.\d+|\[::1\])$/.test(url.hostname)))) {
    throw new Error("Invalid Sync API origin.");
  }
  return url.origin;
}

// Firefox can send Origin: null for worker POSTs under no-referrer. A
// same-origin policy still excludes referrers from cross-origin requests.
export const requestOptions = (syncOrigin: string) => ({
  credentials: "omit", mode: syncOrigin === location.origin ? "same-origin" : "cors",
  redirect: "error", referrerPolicy: "same-origin", cache: "no-store",
} as const);
