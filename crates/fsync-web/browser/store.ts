// The Rust host uses lowercase hex(table byte || key). A hex range has exactly
// the same order as its byte range. Seal rows here and keep the keys for
// private tables in memory only. Non-hex prefixes are reserved for application tables.
type Bytes = Uint8Array<ArrayBuffer>;
type Edit = ["put", string, Bytes] | ["delete", string] | ["range", string, string];
type Mutation = [string | IDBKeyRange, Bytes?];

// The IndexedDB format version is independent of the wire format. Only
// encrypted v1 suite 1 wire containers can skip the local envelope. Wrap
// server-readable and unknown formats the same way as legacy offline edits.
type Container = { version: 2; ciphertext: Bytes };
const cacheKind = 1;
const isContainer = (kind: number) => kind === cacheKind || kind === 2 || kind === 4; // Cache, Pending, Pinned

const text = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
const privateTables = ["0f", "13", "om", "od", "ox"]; // SPACE_NAME, TREE_OVERLAY, draft index, base and changes
const privateKey = (key: string) => privateTables.includes(key.slice(0, 2));

function hex(bytes: Bytes) {
  return Array.from(bytes, b => b.toString(16).padStart(2, "0")).join("");
}

function binary(s: string): Bytes {
  if (s.length % 2 || !/^[a-f0-9]+$/.test(s)) throw new Error("Invalid encrypted index.");
  return Uint8Array.from(s.match(/../g)!, pair => Number.parseInt(pair, 16));
}

// Some shared workers implement Web Crypto but cannot persist a
// non-extractable CryptoKey in IndexedDB. Probe the structured clone path.
export async function supportsKeyStorage() {
  try {
    const key = await crypto.subtle.generateKey({name:"AES-GCM",length:256},false,["encrypt","decrypt"]);
    return !structuredClone(key).extractable;
  } catch { return false; }
}

export { passwordKey } from "./password";

export type Protection = "automatic" | "password";
export type BrowserLock = Protection | "new" | "legacy";
export type ProviderUnlock = {mode:Protection; password?: CryptoKey};

// Bind the persistent storage format to an application and its API origin.
// Existing embedders must keep the same domain across upgrades.
// A positive patience (ms) lets every open wait for an outgoing writer.
export function storage(domain: string, syncOrigin: string,
  busy = "This device is already open in another worker.", patience = 0) {
  const inUse = () => Object.assign(new Error(busy), {name: "DeviceBusyError"});
  function derivation(purpose: string, instance: string, user: string, salt = "") {
    return {
      name: "PBKDF2", iterations: 600_000, hash: "SHA-256",
      salt: text.encode(JSON.stringify([domain + "-v1", purpose, instance, user, salt])),
    };
  }

  // This is the only password-derived value sent to the host.
  async function credential(password: CryptoKey, instance: string, user: string) {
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
    return writeTransaction(db, table, tx => apply(tx.objectStore(table)));
  }

  function writeTransaction(db: IDBDatabase, tables: string | string[], apply: (tx: IDBTransaction) => void) {
    return new Promise<void>((resolve, reject) => {
      const tx = db.transaction(tables, "readwrite", { durability: "strict" });
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error ?? new Error("Browser storage transaction aborted."));
      try { apply(tx); }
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

  async function exclusive(name: string, restoring: boolean) {
    if (!navigator.locks) throw new Error("This device needs Web Locks to open local storage safely.");
    // A reload can reach storage before the outgoing worker has released
    // its lock. Queue a claimed handoff, or any open if the embedder asks
    // for it. A new Drive login still fails fast.
    const limit = patience || (restoring ? 3000 : 0);
    const wait = limit ? new AbortController() : undefined;
    const timer = wait && setTimeout(() => wait.abort(inUse()), limit);
    try {
      await new Promise<void>((resolve, reject) => {
        navigator.locks.request(name, wait ? { signal: wait.signal } : { ifAvailable: true }, lock => {
          if (!lock) throw inUse();
          resolve();
          // The worker remains the sole writer for its entire lifetime.
          return new Promise<void>(() => {});
        }).catch(reject);
      });
    } finally { clearTimeout(timer); }
  }

  async function databaseName(instance:string,user:string) {
    const id = await crypto.subtle.digest("SHA-256", text.encode(JSON.stringify([instance, user])));
    return domain + "-v1-" + hex(new Uint8Array(id));
  }

  // A signed-in OIDC user may authorize this browser to unlock its local
  // replica automatically. The random data key is never sent to the provider.
  // Only the wrapping method changes when switching to or from a password.
  type Envelope = {version:1; box:Bytes} & (
    {mode:"automatic"; key:CryptoKey} | {mode:"password"}
  );

  const damaged = () => new Error("This browser’s unlock data is incomplete. Keep its data and use another browser to recover.");
  const wrong = () => new Error("Couldn’t unlock this browser. Check your browser password. You can also recover on a different browser with your recovery key.");

  function lockType(envelope:Envelope|undefined,check:Bytes|undefined):BrowserLock {
    if (envelope===undefined) return check===undefined?"new":"legacy";
    if (!check || envelope?.version!==1 || !(envelope.box instanceof Uint8Array)) throw damaged();
    if (envelope.mode==="automatic" && envelope.key instanceof CryptoKey &&
        !envelope.key.extractable && envelope.key.type==="secret" && envelope.key.algorithm.name==="AES-GCM") return "automatic";
    if (envelope.mode==="password") return "password";
    throw damaged();
  }

  async function browserLock(instance:string,user:string) {
    const db=await openDatabase(await databaseName(instance,user));
    try {
      return lockType(await read<Envelope>(db,"salt","protection"),await read<Bytes>(db,"salt","unlock"));
    } finally { db.close(); }
  }

  type Device = {instance:string; user:string; salt:string};
  const wrapContext = (d:Device) => JSON.stringify([domain + "-unlock-v1",location.origin,syncOrigin,d.instance,d.user,d.salt]);

  async function passwordWrap(password: CryptoKey | undefined, d:Device) {
    if (!password) throw wrong();
    return crypto.subtle.deriveKey(derivation("local-wrap",d.instance,d.user,d.salt),
      password,{name:"AES-GCM",length:256},false,["encrypt","decrypt"]);
  }

  async function providerKey(d:Device, source:ProviderUnlock, envelope:Envelope|undefined, check:Bytes|undefined) {
    const mode=lockType(envelope,check);
    if (mode==="new") return crypto.getRandomValues(new Uint8Array(32));
    if (!envelope) {
      // Releases before local envelopes derived the data key from the password.
      if (!source.password) throw wrong();
      return new Uint8Array(await crypto.subtle.deriveBits(derivation("device",d.instance,d.user,d.salt),source.password,256));
    }
    const key=envelope.mode==="automatic"?envelope.key:await passwordWrap(source.password,d);
    try {
      const raw=await unseal(key,wrapContext(d),envelope.box);
      if (raw.length!==32) { raw.fill(0); throw damaged(); }
      return raw;
    } catch { throw envelope.mode==="password"?wrong():damaged(); }
  }

  async function protect(d:Device, raw:Bytes, source:ProviderUnlock):Promise<Envelope> {
    if (source.mode==="password") {
      const key=await passwordWrap(source.password,d);
      return {mode:"password",version:1,box:await seal(key,wrapContext(d),raw)};
    }
    const key=await crypto.subtle.generateKey({name:"AES-GCM",length:256},false,["encrypt","decrypt"]);
    return {mode:"automatic",version:1,key,box:await seal(key,wrapContext(d),raw)};
  }

  class Replica {
    private index = new Map<string, string>();
    private tail: Promise<unknown> = Promise.resolve();

    private constructor(private db: IDBDatabase, private key: CryptoKey) {}

    static async open(source:CryptoKey|Bytes|ProviderUnlock|(()=>Promise<Bytes>), instance:string, user:string,
      onUnlock:(raw:Bytes)=>Promise<void>) {
      await exclusive(await databaseName(instance,user), source instanceof Uint8Array);
      return Replica.openLocked(typeof source==="function"?await source():source,instance,user,onUnlock);
    }

    // For a shared worker that cannot persist CryptoKeys. Its exclusive
    // writer lock spans this entire request, including the protection update.
    static async unlockProvider(source:ProviderUnlock, instance:string, user:string) {
      let raw:Bytes|undefined;
      const replica=await Replica.openLocked(source,instance,user,async bytes=>{raw=bytes.slice();});
      replica.db.close();
      return raw!;
    }

    private static async openLocked(source:CryptoKey|Bytes|ProviderUnlock, instance:string, user:string,
      onUnlock:(raw:Bytes)=>Promise<void>) {
      const name = await databaseName(instance,user);
      const db = await openDatabase(name);
      let raw:Bytes|undefined;
      try {
        const oidc=user.startsWith("oidc:");
        const restoring=source instanceof Uint8Array;
        const login=!restoring && !(source instanceof CryptoKey) ? source : undefined;
        if (!restoring && oidc!==!!login) throw damaged();

        const previous=await read<string>(db,"salt","device");
        const check=oidc ? await read<Bytes>(db,"salt","unlock") : undefined;
        const envelope=oidc && !restoring ? await read<Envelope>(db,"salt","protection") : undefined;
        if (!previous || (oidc && !check)) {
          // A lost key must never be replaced underneath pending local edits.
          if (restoring || check || envelope ||
            await result(db.transaction("rows").objectStore("rows").count()) ||
            await result(db.transaction("blobs").objectStore("blobs").count())) throw damaged();
        }
        const salt=previous ?? hex(crypto.getRandomValues(new Uint8Array(32)));
        if(!/^[a-f0-9]{64}$/.test(salt)) throw damaged();
        const device={instance,user,salt};
        raw=source instanceof Uint8Array ? source :
          source instanceof CryptoKey ? new Uint8Array(await crypto.subtle.deriveBits(derivation("device",instance,user,salt),source,256)) :
          await providerKey(device,source,envelope,check);
        if (raw.byteLength!==32) throw damaged();
        const key=await crypto.subtle.importKey("raw",raw,"AES-GCM",false,["encrypt","decrypt"]);
        if (check) {
          try { await unseal(key,"browser-unlock",check); }
          catch { throw login?.password ? wrong() : damaged(); }
        }

        // Authenticate the previous record and encrypted index *before* changing
        // protection. A wrong password or an aborted write leaves both untouched.
        const replica=await Replica.readIndex(db,key);
        const created=oidc && !check ? await seal(key,"browser-unlock",crypto.getRandomValues(new Uint8Array(32))) : undefined;
        const protection=login && login.mode!==envelope?.mode ? await protect(device,raw,login) : undefined;
        if (!previous || created || protection) {
          try {
            await write(db,"salt",s=>{
              if(!previous) s.add(salt,"device");
              if(created) s.add(created,"unlock");
              if(protection) s.put(protection,"protection");
            });
          } catch(e) {
            if (protection?.mode==="automatic" && e instanceof DOMException && e.name==="DataCloneError")
              throw new Error("This browser cannot remember a key. Choose a browser password to continue.");
            throw e;
          }
        }
        await onUnlock(raw);
        return replica;
      } catch (err) {
        db.close();
        throw err;
      } finally { raw?.fill(0); }
    }

    private static async readIndex(db:IDBDatabase,key:CryptoKey) {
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

    commit(ops: Edit[]) {
      return this.commitRows(ops);
    }

    private storedBlob(kind: number, id: string, bytes: Bytes): Container | Promise<Bytes> {
      // fsync_chunk::consts::HEADER_BYTES. The SDK verifies the content and
      // requested version independently when reading a container.
      if (isContainer(kind) && bytes[0] === 1 && bytes[1] === 1)
        return {version:2, ciphertext:bytes};
      return seal(this.key, "blob:" + kind + ":" + id, bytes);
    }

    private async commitRows(ops: Edit[], containers?: {kind: number; group: [string, Bytes][]; evict?: string[]}) {
      if (!ops.length && !containers?.group.length) return;
      const hasPrivate = ops.some(([, k]) => privateKey(k));
      const updated = hasPrivate ? new Map(this.index) : this.index;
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
        mutations.push([real, name === "put" ? op[2] : undefined]);
      }
      // Resolve private keys in edit order, then seal independent rows in
      // bounded batches. Only ciphertext enters the write transaction.
      for (let i = 0; i < mutations.length; i += 16) {
        await Promise.all(mutations.slice(i, i + 16).map(async row => {
          if (row[1]) row[1] = await seal(this.key, "row:" + row[0], row[1]);
        }));
      }
      const stored: (Container | Bytes)[] = [];
      if (containers) {
        const {kind, group} = containers;
        // Finish Web Crypto before opening the transaction. Limit concurrent
        // buffers without splitting one atomic update into separate commits.
        for (let i = 0; i < group.length; i += 8) {
          const records = group.slice(i, i+8).map(([id, bytes]) => this.storedBlob(kind, id, bytes));
          stored.push(...await Promise.all(records));
        }
      }
      const tables = containers ? (mutations.length ? ["rows", "blobs"] : "blobs") : "rows";
      await writeTransaction(this.db, tables, tx => {
        if (containers) {
          const blobs = tx.objectStore("blobs");
          for (const id of containers.evict ?? []) blobs.delete(containers.kind + ":" + id);
          containers.group.forEach(([id], i) => blobs.put(stored[i], containers.kind + ":" + id));
        }
        if (mutations.length) {
          const rows = tx.objectStore("rows");
          for (const [key, data] of mutations) {
            if (data === undefined) rows.delete(key);
            else rows.put(data, key as string);
          }
        }
      });
      if (hasPrivate) this.index = updated;
    }

    async putBlob(kind: number, id: string, bytes: Bytes) {
      const key = kind + ":" + id;
      const data = await this.storedBlob(kind, id, bytes);
      await write(this.db, "blobs", s => s.put(data, key));
    }

    // A verified container and its size row can share one strict commit.
    // Other blob types still require local encryption before writing.
    async commitBlobs(kind: number, group: [string, Bytes][], ops: Edit[], evict?: string[]) {
      if (evict?.length && kind !== cacheKind) throw new Error("Only cache entries can be evicted.");
      if (isContainer(kind)) return this.commitRows(ops, {kind, group, evict});
      for (const [id, bytes] of group) await this.putBlob(kind, id, bytes);
      return this.commit(ops);
    }

    async getBlob(kind: number, id: string) {
      const key = kind + ":" + id;
      const data = await read<Container | Bytes>(this.db, "blobs", key);
      if (data === undefined) return null;
      if (data instanceof Uint8Array) return unseal(this.key, "blob:" + key, data);
      if (!isContainer(kind) || data?.version!==2 || !(data.ciphertext instanceof Uint8Array))
        throw new Error("Incomplete encrypted container.");
      return data.ciphertext;
    }

    deleteBlob(kind: number, id: string) {
      return write(this.db, "blobs", s => s.delete(kind + ":" + id));
    }

    deleteBlobs(kind: number, ids: string[]) {
      return write(this.db, "blobs", s => {
        for (const id of ids) s.delete(kind + ":" + id);
      });
    }

    async hasCache() {
      const prefix = cacheKind + ":";
      const keys = IDBKeyRange.bound(prefix, prefix + "~", false, true);
      return (await result(this.db.transaction("blobs").objectStore("blobs").getKey(keys))) !== undefined;
    }

    async listBlobs(kind: number) {
      const prefix = kind + ":";
      const keys = await result(this.db.transaction("blobs").objectStore("blobs")
        .getAllKeys(IDBKeyRange.bound(prefix, prefix + "~", false, true)));
      return keys.map(k => String(k).slice(prefix.length));
    }
  }
  return { Replica, credential, browserLock };
}

export type Replica = ReturnType<typeof storage>["Replica"]["prototype"];
