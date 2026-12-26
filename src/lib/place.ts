// Where a connection leads, as what is on screen remembers it (src-tauri/src/place.rs). A tab,
// a result or a dialog keeps the place it was read from; what is written from it names that
// place, and the backend runs nothing when the connection leads elsewhere by then. Here only so
// the interface can say so before.

export interface Place {
  /** Two places are the same when their keys are. Nothing can be read from it. */
  key: string;
  /** The connection's default database: counts only for what names none of its own. */
  database: string;
  /** The connection's name and its server or file, for people to read. */
  label: string;
}

/** The place something was read from, as the backend takes it. */
export interface Seen {
  key: string;
  database: string | null;
}

/** Of something whose place isn't known: no connection leads there, so running is always asked. */
export const UNKNOWN_PLACE: Place = { key: "", database: "", label: "" };

/** `ownDb`: what was read names its database, so the connection's default one doesn't matter. */
export function samePlace(a: Place, b: Place, ownDb: boolean): boolean {
  return a.key === b.key && (ownDb || a.database === b.database);
}

/** `from` isn't where the connection leads now. Without a `now` (the connection is gone, or not
 *  listed yet) there is nothing to say; the backend checks anyway. */
export function movedFrom(from: Place | null | undefined, now: Place | undefined, ownDb: boolean): boolean {
  return !!now && !samePlace(from ?? UNKNOWN_PLACE, now, ownDb);
}

export function seenOf(from: Place | null | undefined, ownDb = true): Seen {
  const p = from ?? UNKNOWN_PLACE;
  return { key: p.key, database: ownDb ? null : p.database };
}

/** The label, with the default database where that is what changed. */
export function placeLabel(p: Place, other: Place | null | undefined, ownDb: boolean): string {
  return !ownDb && p.database && other?.key === p.key ? `${p.label} · ${p.database}` : p.label;
}

let changed: (() => void) | null = null;

/** Called when the backend refused something because the connection was changed meanwhile: what
 *  the interface knows of the connections is then old (the connections store reads it again). */
export function onPlaceChanged(fn: () => void) {
  changed = fn;
}

export function placeChanged() {
  changed?.();
}
