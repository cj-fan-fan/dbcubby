// The web view's own storage (localStorage), written anew once (1.18.0).
//
// Up to 1.16.0 the Redis console's history and remembered placeholder values went there as typed,
// passwords included. 1.17.0 takes them out (`keptLocally.ts`), but the web view only marks what
// is deleted: the old text stays in its files. When it empties the storage by its own means it
// writes them anew, so: read what is there (clean by now), have it emptied, put it back.
import { invoke } from "@/lib/invoke";

/** Kept in the storage itself, so it is gone when the storage is. */
export const REWRITTEN = "storage-rewritten";

/** Tells of every change to `storage` until the function returned is called. */
function watch(storage: Storage, changed: (key: string, value: string | null) => void): () => void {
  // `localStorage.setItem = …` would store an entry of that name; the methods are the prototype's,
  // which sessionStorage has too.
  const proto = Object.getPrototypeOf(storage) as Storage;
  const { setItem, removeItem } = proto;
  proto.setItem = function (this: Storage, key: string, value: string) {
    setItem.call(this, key, value);
    if (this === storage) changed(key, String(value));
  };
  proto.removeItem = function (this: Storage, key: string) {
    removeItem.call(this, key);
    if (this === storage) changed(key, null);
  };
  return () => {
    proto.setItem = setItem;
    proto.removeItem = removeItem;
  };
}

/**
 * Does it once, or again when `again` (something was taken out just now: an older version was used
 * in between). Runs well after the window shows. What is written or removed meanwhile counts, not
 * what was read before. Marked as done only when the storage was emptied and holds everything
 * again; otherwise the next start tries again. Returns whether it was done.
 */
export async function rewriteStorage(again: boolean, storage: Storage = localStorage, pause = 400): Promise<boolean> {
  if (!again && storage.getItem(REWRITTEN) !== null) return false;
  const all = new Map<string, string>();
  for (let i = 0; i < storage.length; i++) {
    const key = storage.key(i);
    if (key !== null) all.set(key, storage.getItem(key) ?? "");
  }
  const stop = watch(storage, (key, value) => (value === null ? all.delete(key) : all.set(key, value)));
  try {
    const emptied = await invoke<boolean>("web_storage_clear").catch(() => false);
    // The page may hear that the storage was emptied later than we do: looked at again after a
    // while, until nothing was missing.
    let missing = true;
    for (let i = 0; missing && i < 5; i++) {
      for (const [key, value] of [...all]) if (storage.getItem(key) !== value) storage.setItem(key, value);
      await new Promise((r) => setTimeout(r, pause));
      missing = [...all].some(([key, value]) => storage.getItem(key) !== value);
    }
    if (!emptied || missing) return false;
    storage.setItem(REWRITTEN, "1.18.0");
    return true;
  } finally {
    stop();
  }
}
