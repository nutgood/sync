// A tab can outlive its release. The host then no longer has the hashed
// files that the tab hasn't loaded yet. Ask for the page again to tell this
// apart from a lost connection. Never reload without the user's decision.

// A Svelte store without the import, which would otherwise split the runtime
// into another file that every page has to load.
let stale=false;
const watchers=new Set<(value:boolean)=>void>();
export const outdated = {
  subscribe(watch:(value:boolean)=>void) {
    watch(stale);
    watchers.add(watch);
    return () => { watchers.delete(watch); };
  },
};

export class OutdatedError extends Error {
  constructor() { super("Drive was updated. Save your work, then reload this page."); }
}

const connection="Couldn’t load this part of Drive. Check your connection and try again.";
const script=(page:Document)=>
  page.querySelector('script[type="module"][src]')?.getAttribute("src");

async function changed() {
  if (stale) return true;
  try {
    const response=await fetch(location.pathname.startsWith("/admin") ? "/admin/" : "/",{
      cache:"no-store",redirect:"error",signal:AbortSignal.timeout(10_000),
    });
    if (!response.ok) return false;
    const page=new DOMParser().parseFromString(await response.text(),"text/html");
    // A network's sign-in page is not a new release.
    if (!page.querySelector('meta[name="sync-api"]')) return false;
    const latest=script(page);
    if (!latest || latest===script(document)) return false;
    stale=true;
    for (const watch of watchers) watch(stale);
    return true;
  } catch { return false; }
}

// Say why a public file is missing. The caller knows best what else failed.
export async function assetError(otherwise:unknown=new Error(connection)) {
  return await changed() ? new OutdatedError() : otherwise;
}

export async function load<T>(module:()=>Promise<T>):Promise<T> {
  try { return await module(); }
  catch { throw await assetError(); }
}

// Editors and transfers already object when the page is about to close. Some
// mobile browsers never ask them, so ask before reloading from a button.
export function unsaved() {
  return !window.dispatchEvent(new Event("beforeunload",{cancelable:true}));
}

// A shared link leaves the address bar as soon as it opens, so reloading would
// only show the sign-in page. Navigate to the link instead. If the browser
// asks and the visitor stays, its secret is still not in the address bar.
export function reload(link?:string|null) {
  if (link) location.replace(link);
  else location.reload();
}
