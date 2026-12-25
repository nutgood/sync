// A reload replaces the document AND its worker. Keep only an opaque sealed
// handoff in memory while the page is open. Its one-use, non-extractable key
// lives separately in IndexedDB, with no account data or device secrets.
// Neither store has enough information by itself to unlock a replica.
type Wrap = { key: CryptoKey; expires: number };
export type Handoff = { id: string; iv: number[]; sealed: number[]; session?: string };
export type Arrival = Handoff & {leftAt:number};
type Site = "drive" | "admin";
const storageKey = (site:Site) => "sync.reload." + site;
export const reloadWindow = 90_000;
const table = "pending";
const encoder = new TextEncoder();
const context = (scope:string,id:string) => encoder.encode(JSON.stringify(["sync-reload-1",location.origin,scope,id]));

async function store(id:string, value?:Wrap):Promise<Wrap | undefined> {
  const db = await new Promise<IDBDatabase>((ok,fail) => {
    const open = indexedDB.open("sync-reload-1",1);
    open.onupgradeneeded = () => open.result.createObjectStore(table).createIndex("expires","expires");
    open.onerror = () => fail(open.error);
    open.onsuccess = () => ok(open.result);
  });
  try {
    return await new Promise<Wrap | undefined>((ok,fail) => {
      const tx = db.transaction(table,"readwrite");
      tx.onabort = () => fail(tx.error);
      const rows = tx.objectStore(table);
      if (!value) {
        // Claim and delete in one transaction, even for a malformed handoff.
        const request = rows.get(id);
        rows.delete(id);
        tx.oncomplete = () => ok(request.result);
      } else {
        const byTime = rows.index("expires");
        const count = rows.count();
        const cursor = byTime.openKeyCursor();
        let remaining: number | undefined;
        count.onsuccess = () => { remaining = count.result; };
        cursor.onsuccess = () => {
          const item = cursor.result;
          if (!item) return;
          if (Number(item.key) > Date.now() && (remaining ?? 0) < 128) return;
          rows.delete(item.primaryKey);
          if (remaining) remaining--;
          item.continue();
        };
        rows.add(value,id);
        tx.oncomplete = () => ok(undefined);
      }
    });
  } finally { db.close(); }
}

// No fallback to a plaintext credential if the browser disallows key storage.
export async function prepare(scope:string, value:unknown, expires:number):Promise<Handoff | undefined> {
  const clear = encoder.encode(JSON.stringify(value));
  try {
    const key = await crypto.subtle.generateKey({ name:"AES-GCM",length:256 },false,["encrypt","decrypt"]);
    const id = crypto.randomUUID();
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const sealed = await crypto.subtle.encrypt({name:"AES-GCM",iv,additionalData:context(scope,id)},key,clear);
    await store(id,{key,expires});
    return {id,iv:Array.from(iv),sealed:Array.from(new Uint8Array(sealed))};
  } catch { return undefined; }
  finally { clear.fill(0); }
}

export async function claim<T>(scope:string, handoff:Handoff):Promise<T> {
  const row = await store(handoff.id);
  if (!row || row.expires<=Date.now()) throw new Error("Session expired.");
  const clear = await crypto.subtle.decrypt({
    name:"AES-GCM",iv:new Uint8Array(handoff.iv),additionalData:context(scope,handoff.id),
  },row.key,new Uint8Array(handoff.sealed));
  const data = new Uint8Array(clear);
  try { return JSON.parse(new TextDecoder().decode(data)) as T; }
  finally { data.fill(0); }
}

export function discard(handoff?:Handoff) {
  if (handoff) void store(handoff.id).catch(()=>{});
}

// Write synchronously on pagehide. There is no credential in a running tab's
// sessionStorage to inherit via window.open. A fresh navigation never unlocks.
export function leave(site:Site, handoff?:Handoff, at=Date.now()) {
  try {
    if (handoff) sessionStorage.setItem(storageKey(site),JSON.stringify({at,handoff}));
    else sessionStorage.removeItem(storageKey(site));
  } catch { discard(handoff); }
}

export function arriving(site:Site):Arrival | undefined {
  try {
    const name=storageKey(site);
    const raw=sessionStorage.getItem(name);
    sessionStorage.removeItem(name);
    if (!raw || raw.length>100_000) return;
    const {at,handoff}=JSON.parse(raw);
    if (typeof handoff?.id!=="string" || handoff.iv?.length!==12 || !Array.isArray(handoff.sealed)) return;
    const entry=performance.getEntriesByType("navigation")[0] as PerformanceNavigationTiming|undefined;
    const elapsed=Date.now()-at;
    if (entry?.type==="reload" && Number.isFinite(at) && elapsed>=0 && elapsed<reloadWindow)
      return {...handoff,leftAt:at};
    discard(handoff);
  } catch { /* Locked-down or damaged storage means a normal interactive login. */ }
}
