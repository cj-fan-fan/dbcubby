// What the web view keeps in its own storage (localStorage) never holds a password (1.17.0).
// Before, the Redis console's ↑ / ↓ history kept every command as typed (AUTH with its
// password too), and the placeholder panel kept every value it was given.
//
// Whether a text holds a password is the query history's rule (`store::redact` in the backend:
// AUTH, CONFIG SET requirepass, IDENTIFIED BY, commented-out statements, `scheme://user:pw@host`,
// `password=…`), asked through `texts_with_secrets`. Placeholder values are also left out by
// their name (password, pw, secret, token…) and when the statement takes them where a password
// goes. When the backend can't be asked, nothing new is kept.
import { invoke } from "@/lib/invoke";

import { secretName } from "./secretName";

import type { DbKind } from "./types";

export const REDIS_HISTORY = "redis-history:";
export const PARAM_VALUES = "param-values:";
const MAX_REDIS_HISTORY = 300;

/** Bumped each time [`purgeKeptSecrets`] has run: a copy read before it is read again. */
let generation = 0;

/** The Redis console's command history per connection, kept across console tabs (and restarts,
 * when storage works). What storage holds is checked before any of it is shown or written back
 * (also when the start's purge hasn't run yet, or runs meanwhile); read
 * again after a purge. `ok`: the check answered (else nothing stored is shown, nor overwritten). */
type Kept = { gen: number; lines: string[]; ready: Promise<void>; ok: boolean };
const redisHistories = new Map<string, Kept>();

function storedLines(connId: string, storage: Storage): string[] {
  try {
    const got = JSON.parse(storage.getItem(`${REDIS_HISTORY}${connId}`) ?? "[]") as unknown;
    return Array.isArray(got) ? got.filter((l): l is string => typeof l === "string") : [];
  } catch {
    return [];
  }
}

function kept(connId: string, storage: Storage): Kept {
  let h = redisHistories.get(connId);
  if (!h || h.gen !== generation) {
    const k: Kept = { gen: generation, lines: [], ready: Promise.resolve(), ok: false };
    const stored = storedLines(connId, storage);
    k.ready = (async () => {
      const secret = stored.length ? await textsWithSecrets("redis", stored) : [];
      if (!secret) return;
      // In place: the console holds this array. Lines added meanwhile stay after them.
      const fresh = stored.filter((l, i) => !secret[i] && !k.lines.includes(l));
      k.lines.unshift(...fresh);
      k.ok = true;
    })();
    redisHistories.set(connId, k);
    h = k;
  }
  return h;
}

/** The history for ↑ / ↓: only lines checked to hold no password (empty until checked). */
export function redisHistory(connId: string, storage: Storage = localStorage): string[] {
  return kept(connId, storage).lines;
}

/** Adds `line` to the history, unless it holds a password (1.17.0: AUTH, CONFIG SET requirepass,
 * a `redis://:pw@` URL…; not even for this session). Written to storage with the lines checked
 * before it (so a line with a password read from storage is never written back). */
export async function rememberRedisLine(connId: string, line: string, storage: Storage = localStorage): Promise<void> {
  const [secret] = (await textsWithSecrets("redis", [line])) ?? [true];
  if (secret) return;
  const k = kept(connId, storage);
  await k.ready;
  // A purge ran meanwhile: read again (by the new generation).
  if (redisHistories.get(connId) !== k) return rememberRedisLine(connId, line, storage);
  const i = k.lines.indexOf(line);
  if (i >= 0) k.lines.splice(i, 1);
  k.lines.push(line);
  if (k.lines.length > MAX_REDIS_HISTORY) k.lines.splice(0, k.lines.length - MAX_REDIS_HISTORY);
  // What storage holds couldn't be checked: kept for this run only, storage left for the next.
  if (!k.ok) return;
  try {
    storage.setItem(`${REDIS_HISTORY}${connId}`, JSON.stringify(k.lines));
  } catch {
    // History is a convenience.
  }
}

/** Which of `texts` hold a password; `null` when that can't be told. */
export async function textsWithSecrets(kind: DbKind, texts: string[]): Promise<boolean[] | null> {
  if (texts.length === 0) return [];
  try {
    const got = await invoke<boolean[]>("texts_with_secrets", { kind, texts });
    return Array.isArray(got) && got.length === texts.length ? got : null;
  } catch {
    return null;
  }
}

/** A placeholder named like a password (`secretName.ts`). */
export { secretName };

/** A value as one SQL string literal, so the URL and `password=` rules look inside it. */
export function asLiteral(value: string): string {
  return `SELECT '${value.replace(/'/g, "''")}'`;
}

/**
 * Removes what holds a password from what earlier versions kept: Redis console histories and
 * remembered placeholder values. Runs once after the window shows; returns how many it removed.
 */
export async function purgeKeptSecrets(storage: Storage = localStorage): Promise<number> {
  let removed = 0;
  let keys: string[];
  try {
    keys = Array.from({ length: storage.length }, (_, i) => storage.key(i)).filter((k): k is string => !!k);
  } catch {
    return 0;
  }
  for (const key of keys) {
    try {
      const raw = storage.getItem(key);
      if (raw === null) continue;
      if (key.startsWith(REDIS_HISTORY)) {
        const lines = JSON.parse(raw) as unknown;
        if (!Array.isArray(lines)) continue;
        const texts = lines.filter((l): l is string => typeof l === "string");
        const secret = await textsWithSecrets("redis", texts);
        // Not told: left as it is, and looked at again at the next start.
        if (!secret) continue;
        // Written meanwhile by the console (from lines checked the same way): that one stays.
        if (storage.getItem(key) !== raw) continue;
        const left = texts.filter((_, i) => !secret[i]);
        if (left.length !== lines.length) {
          removed += lines.length - left.length;
          storage.setItem(key, JSON.stringify(left));
        }
      } else if (key.startsWith(PARAM_VALUES)) {
        const all = JSON.parse(raw) as Record<string, { type?: string; value?: unknown }>;
        if (!all || typeof all !== "object") continue;
        const names = Object.keys(all);
        const values = names.map((n) => String(all[n]?.value ?? ""));
        const secret = await textsWithSecrets("postgres", values.map(asLiteral));
        if (!secret) continue;
        const out: typeof all = {};
        names.forEach((n, i) => {
          if (secretName(n) || secret[i]) removed++;
          else out[n] = all[n];
        });
        if (Object.keys(out).length !== names.length) storage.setItem(key, JSON.stringify(out));
      }
    } catch {
      // Unreadable: it isn't ours to fix here; nothing is read from it either.
    }
  }
  // Copies read before (a console used in the first seconds) are read again.
  generation++;
  return removed;
}

/** Asks the backend to read what older versions kept on disk by today's rules (1.17.0): the
 * query history, backup records, the agent's and the AI's logs, the Q&A history, scheduled
 * runs' errors. Once a start, after the window shows; nothing waits for it. */
export async function scrubStoredPasswords(): Promise<void> {
  try {
    await invoke("stored_passwords_scrub");
  } catch {
    // Tried again at the next start.
  }
}
