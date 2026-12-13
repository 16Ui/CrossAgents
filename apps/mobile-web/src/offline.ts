// One database per pairing. Only UI preferences and the pairing itself need synchronous storage.
let db: IDBDatabase | undefined;
let generation = 0;
const memory = new Map<string, unknown>();
const listeners = new Set<() => void>();
let revision = 0;
let pending = 0;
const unsaved = new Set<string>();
export const unsafeToReload = () => pending > 0 || unsaved.size > 0;
export const busy = () => pending > 0;
export const version = () => revision;
export function subscribe(cb: () => void) {
  listeners.add(cb);
  return () => { listeners.delete(cb); };
}
export function notify() {
  revision++;
  listeners.forEach(cb => cb());
}

export async function initOffline(device?: string) {
  const epoch = ++generation;
  db?.close();
  db = undefined;
  memory.clear();
  unsaved.clear();
  if (!device) return;
  try {
    const opened = await new Promise<IDBDatabase>((resolve, reject) => {
      const req = indexedDB.open("crossagents-mobile-" + device, 1);
      req.onupgradeneeded = () => req.result.createObjectStore("records");
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error);
    });
    if (epoch !== generation) { opened.close(); return; }
    db = opened;
    opened.onversionchange = () => opened.close();
    await new Promise<void>((resolve, reject) => {
      const tx = opened.transaction("records");
      const req = tx.objectStore("records").openCursor();
      req.onsuccess = () => {
        const cursor = req.result;
        if (cursor && epoch === generation) {
          memory.set(String(cursor.key), cursor.value);
          cursor.continue();
        }
      };
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error);
    });
  } catch {
    // Private mode / storage unavailable. Never acknowledge an unsaved offline send.
    if (epoch === generation) { db?.close(); db = undefined; memory.clear(); }
  }
}

export function forgetOffline(device?: string) {
  void initOffline();
  if (device && typeof indexedDB !== "undefined") indexedDB.deleteDatabase("crossagents-mobile-" + device);
  notify();
}
export const read = <T>(key: string) => memory.get(key) as T | undefined;
export const keys = (prefix: string) => Array.from(memory.keys()).filter(k => k.startsWith(prefix));

// Cache writes are visible synchronously when switching screens. Durable actions (enqueue,
// claim and acknowledge) become visible only after the entire transaction commits.
export async function write(changes: Record<string, unknown>, durable = false,
    guard?: {key:string; state:string}) {
  const epoch = generation;
  const ok = await commit(changes, durable, guard);
  if (epoch === generation) for (const key of Object.keys(changes)) {
    if (!key.startsWith("draft:") && !key.startsWith("files:")) continue;
    if (ok) unsaved.delete(key);
    else if (memory.has(key)) unsaved.add(key);
  }
  return ok;
}

async function commit(changes: Record<string, unknown>, durable: boolean, guard?: {key:string; state:string}) {
  const epoch = generation;
  function apply() {
    for (const [key, value] of Object.entries(changes)) {
      if (value === undefined) memory.delete(key);
      else memory.set(key, value);
    }
  }
  if (!durable) apply();
  if (!db) return false;
  pending++;
  try {
    const tx = db.transaction("records", "readwrite");
    const store = tx.objectStore("records");
    return await new Promise<boolean>(resolve => {
      let conflict = false;
      tx.onabort = () => resolve(false);
      tx.oncomplete = () => {
        if (epoch !== generation || conflict) return resolve(false);
        if (durable) apply();
        resolve(true);
      };
      function save() {
        try {
          for (const [key, value] of Object.entries(changes)) {
            if (value === undefined) store.delete(key);
            else store.put(value, key);
          }
        } catch { tx.abort(); }
      }
      // A second tab may have claimed or removed the record since this page loaded.
      if (!guard) return save();
      const check = store.get(guard.key);
      check.onsuccess = () => {
        if (check.result?.state === guard.state) return save();
        conflict = true;
        if (epoch !== generation) return;
        if (check.result) memory.set(guard.key, check.result);
        else memory.delete(guard.key);
        notify();
      };
    });
  } catch { return false; }
  finally { pending--; }
}
