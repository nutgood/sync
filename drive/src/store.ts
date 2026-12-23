// The Rust host uses lowercase hex(table byte || key). A hex range has exactly
// the same order as its byte range. All values are sealed. Two tables also have
// user-controlled names in their keys, so keep their sorted keys in memory only.
type Bytes = Uint8Array<ArrayBuffer>;
type Edit = ["put", string, Bytes] | ["delete", string] | ["range", string, string];
type Mutation = [string | IDBKeyRange, Bytes?];

const text = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
const privateTables = ["0f", "13"]; // SPACE_NAME and TREE_OVERLAY, client/store/mod.rs
const privateKey = (key: string) => privateTables.includes(key.slice(0, 2));

function hex(bytes: Bytes) {
  return Array.from(bytes, b => b.toString(16).padStart(2, "0")).join("");
}

function binary(s: string): Bytes {
  if (s.length % 2 || !/^[a-f0-9]+$/.test(s)) throw new Error("Invalid encrypted index.");
  return Uint8Array.from(s.match(/../g)!, pair => Number.parseInt(pair, 16));
}

export function passwordKey(password: string) {
  return crypto.subtle.importKey("raw", text.encode(password), "PBKDF2", false, ["deriveBits", "deriveKey"]);
}

function derivation(purpose: string, instance: string, user: string, salt = "") {
  return {
    name: "PBKDF2", iterations: 600_000, hash: "SHA-256",
    salt: text.encode(JSON.stringify(["drive-v1", purpose, instance, user, salt])),
  };
}

// This is the only password-derived value sent to the host.
export async function credential(password: CryptoKey, instance: string, user: string) {
  const bits = await crypto.subtle.deriveBits(derivation("login", instance, user), password, 256);
  return hex(new Uint8Array(bits));
}

async function seal(key: CryptoKey, label: string, data: Bytes): Promise<Bytes> {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const result = await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: text.encode(label) }, key, data);
  const out = new Uint8Array(iv.length + result.byteLength);
  out.set(iv);
  out.set(new Uint8Array(result), iv.length);
  return out;
}

async function unseal(key: CryptoKey, label: string, data: Bytes): Promise<Bytes> {
  if (!(data instanceof Uint8Array) || data.byteLength < 28) throw new Error("Incomplete encrypted record.");
  try {
    return new Uint8Array(await crypto.subtle.decrypt({
      name: "AES-GCM", iv: data.subarray(0, 12), additionalData: text.encode(label),
    }, key, data.subarray(12)));
  } catch {
    throw new Error("Could not verify the encrypted browser data. Keep a copy before recovering on another device.");
  }
}

function result<T>(request: IDBRequest<T>) {
  return new Promise<T>((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

function read<T>(db: IDBDatabase, table: string, key: string): Promise<T | undefined> {
  return result(db.transaction(table).objectStore(table).get(key));
}

// No crypto or await inside this transaction. Completion, not success of the
// last request, is the durability boundary for a LocalStore WriteBatch.
function write(db: IDBDatabase, table: string, apply: (store: IDBObjectStore) => void) {
  return new Promise<void>((resolve, reject) => {
    const tx = db.transaction(table, "readwrite", { durability: "strict" });
    tx.oncomplete = () => resolve();
    tx.onabort = () => reject(tx.error ?? new Error("Browser storage transaction aborted."));
    try { apply(tx.objectStore(table)); }
    catch (err) { tx.abort(); reject(err); }
  });
}

async function openDatabase(name: string) {
  const req = indexedDB.open(name, 1);
  req.onupgradeneeded = () => {
    for (const table of ["salt", "rows", "blobs"]) req.result.createObjectStore(table);
  };
  const db = await result(req);
  db.onversionchange = () => db.close();
  return db;
}

async function exclusive(name: string) {
  if (!navigator.locks) throw new Error("Web Locks are required to safely open this drive.");
  // The dedicated worker owns the lock until terminated (tab closes or locks).
  await new Promise<void>((resolve, reject) => {
    navigator.locks.request(name, { ifAvailable: true }, lock => {
      if (!lock) throw new Error("This account is open in another tab. Close that tab or sign out there first.");
      resolve();
      return new Promise<void>(() => {});
    }).catch(reject);
  });
}

async function databaseName(instance:string,user:string) {
  const id = await crypto.subtle.digest("SHA-256", text.encode(JSON.stringify([instance, user])));
  return "drive-v1-" + hex(new Uint8Array(id));
}

export async function hasBrowserPassword(instance:string,user:string) {
  const db=await openDatabase(await databaseName(instance,user));
  try { return !!await read<Bytes>(db,"salt","unlock"); }
  finally { db.close(); }
}

export class Replica {
  private index = new Map<string, string>();
  private tail: Promise<unknown> = Promise.resolve();

  private constructor(private db: IDBDatabase, private key: CryptoKey) {}

  static async open(source: CryptoKey | Bytes, instance: string, user: string,
    onUnlock: (raw:Bytes)=>Promise<void>) {
    const name = await databaseName(instance,user);
    await exclusive(name);
    const db = await openDatabase(name);
    let salt = await read<string>(db, "salt", "device");
    if (!salt) {
      if (source instanceof Uint8Array) {
        db.close();
        throw new Error("This browser's replica has changed.");
      }
      if (await result(db.transaction("rows").objectStore("rows").count())) {
        throw new Error("Missing device salt. Keep your browser data and recover on another device.");
      }
      const fresh = hex(crypto.getRandomValues(new Uint8Array(32)));
      await write(db, "salt", s => s.add(fresh, "device"));
      salt = fresh;
    }
    // Derive the same key as the original PBKDF2/AES-GCM deriveKey call.
    // Import non-extractably, then seal and erase the short-lived input.
    const raw = source instanceof Uint8Array ? source :
      new Uint8Array(await crypto.subtle.deriveBits(derivation("device", instance, user, salt),source,256));
    try {
      const key = await crypto.subtle.importKey("raw",raw,"AES-GCM",false,["encrypt","decrypt"]);
      const replica = await Replica.readIndex(db,key,user,source instanceof Uint8Array);
      await onUnlock(raw);
      return replica;
    } catch (err) {
      db.close();
      throw err;
    } finally { raw.fill(0); }
  }

  private static async readIndex(db:IDBDatabase,key:CryptoKey,user:string,restoring:boolean) {
    if (user.startsWith("oidc:")) {
      // A local unlock phrase is never presented to the identity provider.
      // Verify it before opening the replica, including an interrupted setup.
      const check = await read<Bytes>(db,"salt","unlock");
      if (check) {
        try { await unseal(key,"browser-unlock",check); }
        catch {
          db.close();
          throw new Error("Couldn’t unlock this browser. Check your browser password. You can also recover on a different browser with your recovery key.");
        }
      } else {
        if (restoring || await result(db.transaction("rows").objectStore("rows").count())) {
          db.close();
          throw new Error("Missing unlock record. Keep your data and recover on another browser.");
        }
        const encrypted=await seal(key,"browser-unlock",crypto.getRandomValues(new Uint8Array(32)));
        await write(db,"salt",store=>store.add(encrypted,"unlock"));
      }
    }
    const replica = new Replica(db, key);
    for (const prefix of privateTables) {
      const names = await result(db.transaction("rows").objectStore("rows").getAllKeys(
        IDBKeyRange.bound(prefix, prefix + "~", false, true)));
      for (const name of names) {
        const real = String(name);
        const clear = decoder.decode(await unseal(key, "index:" + prefix, binary(real.slice(2))));
        if (!clear.startsWith(prefix) || replica.index.has(clear)) throw new Error("Invalid encrypted key index.");
        replica.index.set(clear, real);
      }
    }
    return replica;
  }

  // Sync and foreground requests may overlap. Serialize ordered-store access
  // across the WebCrypto await points as well as the IndexedDB transactions.
  ordered<T>(op: () => Promise<T>) {
    const pending = this.tail.then(op);
    this.tail = pending.catch(() => {});
    return pending;
  }

  // Only called after removal was confirmed and the user explicitly chose to
  // discard the old device. The worker holds this account's exclusive lock.
  async forgetRemoved() {
    await new Promise<void>((resolve, reject) => {
      const tx = this.db.transaction(["rows","blobs","salt"], "readwrite", {durability:"strict"});
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error ?? new Error("Could not clear this device."));
      for (const name of ["rows","blobs","salt"]) tx.objectStore(name).clear();
    });
    this.index.clear();
    this.db.close();
  }

  async get(key: string) {
    const real = privateKey(key) ? this.index.get(key) : key;
    if (real === undefined) return null;
    const data = await read<Bytes>(this.db, "rows", real);
    return data === undefined ? null : unseal(this.key, "row:" + real, data);
  }

  async scan(start: string, end: string | undefined, limit: number) {
    const until = end ?? start.slice(0, 2) + "~";
    if (limit === 0 || start >= until) return [];
    if (privateKey(start)) {
      const keys = [...this.index.keys()].filter(k => k >= start && k < until).sort().slice(0, limit);
      return Promise.all(keys.map(async key => [key, await this.get(key)]));
    }
    const rows = this.db.transaction("rows").objectStore("rows");
    const range = IDBKeyRange.bound(start, until, false, true);
    const [keys, values] = await Promise.all([result(rows.getAllKeys(range, limit)), result(rows.getAll(range, limit))]);
    return Promise.all(keys.map(async (key, i) => [key, await unseal(this.key, "row:" + key, values[i])]));
  }

  async commit(ops: Edit[]) {
    if (!ops.length) return;
    const updated = ops.some(([, k]) => privateKey(k)) ? new Map(this.index) : this.index;
    const mutations: Mutation[] = [];
    for (const op of ops) {
      const [name, key] = op;
      if (name === "range") {
        if (key >= op[2]) continue;
        if (privateKey(key)) {
          for (const [clear, real] of updated) {
            if (clear >= key && clear < op[2]) {
              updated.delete(clear);
              mutations.push([real]);
            }
          }
        } else {
          mutations.push([IDBKeyRange.bound(key, op[2], false, true)]);
        }
        continue;
      }
      let real = key;
      if (privateKey(key)) {
        const existing = updated.get(key);
        if (name === "delete" && !existing) continue;
        const prefix = key.slice(0, 2);
        real = existing ?? prefix + hex(await seal(this.key, "index:" + prefix, text.encode(key)));
        if (name === "delete") updated.delete(key);
        else updated.set(key, real);
      }
      mutations.push([real, name === "put" ? await seal(this.key, "row:" + real, op[2]) : undefined]);
    }
    await write(this.db, "rows", s => {
      for (const [key, data] of mutations) {
        if (data === undefined) s.delete(key);
        else s.put(data, key as string);
      }
    });
    this.index = updated;
  }

  async putBlob(kind: number, id: string, bytes: Bytes) {
    const key = kind + ":" + id;
    const ciphertext = await seal(this.key, "blob:" + key, bytes);
    await write(this.db, "blobs", s => s.put(ciphertext, key));
  }

  async getBlob(kind: number, id: string) {
    const key = kind + ":" + id;
    const data = await read<Bytes>(this.db, "blobs", key);
    return data === undefined ? null : unseal(this.key, "blob:" + key, data);
  }

  deleteBlob(kind: number, id: string) {
    return write(this.db, "blobs", s => s.delete(kind + ":" + id));
  }

  deleteBlobs(kind: number, ids: string[]) {
    return write(this.db, "blobs", s => {
      for (const id of ids) s.delete(kind + ":" + id);
    });
  }

  async listBlobs(kind: number) {
    const prefix = kind + ":";
    const keys = await result(this.db.transaction("blobs").objectStore("blobs")
      .getAllKeys(IDBKeyRange.bound(prefix, prefix + "~", false, true)));
    return keys.map(k => String(k).slice(prefix.length));
  }
}
