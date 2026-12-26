// 大白话 (1.15.0): which plain-language explanation fits an error. Goes by the error's code —
// SQLSTATE (PostgreSQL), the server error number (MySQL), SQLite's extended result code, the
// MongoDB error code, Redis's first word — never by the message's wording, which changes with
// the server's language and version. Two agreed exceptions: SQLite's generic SQLITE_ERROR (1)
// is split by the fixed English prefixes SQLite itself writes (no such table / no such column /
// syntax error), and connection failures without a code are explained as one kind.
import type { DbError, DbKind } from "@/lib/types";

export type PlainId =
  | "unique"
  | "foreignKey"
  | "fkMissing"
  | "fkInUse"
  | "notNull"
  | "check"
  | "badValue"
  | "outOfRange"
  | "permission"
  | "auth"
  | "lockTimeout"
  | "deadlock"
  | "timeout"
  | "syntax"
  | "noTable"
  | "noColumn"
  | "noDatabase"
  | "readOnlyTx"
  | "tooManyConnections"
  | "connection"
  | "connectionLost"
  | "diskFull"
  | "fileLocked"
  | "uniqueDoc"
  | "mongoBadValue"
  | "fileReadOnly"
  | "sqliteError"
  | "wrongType"
  | "noAuth"
  | "noPerm"
  | "wrongPass"
  | "moved"
  | "replicaReadOnly"
  | "outOfMemory"
  | "scriptBusy"
  | "loading"
  | "noScript"
  | "execAbort"
  | "redisError"
  | "writeConflict";

// ---- PostgreSQL: SQLSTATE --------------------------------------------------------------

const PG: Record<string, PlainId> = {
  "23505": "unique",
  "23503": "foreignKey",
  "23502": "notNull",
  "23514": "check",
  "22P02": "badValue",
  "22007": "badValue",
  "22008": "outOfRange",
  "22003": "outOfRange",
  "22001": "outOfRange",
  "42804": "badValue",
  "42501": "permission",
  "28P01": "auth",
  "28000": "auth",
  "55P03": "lockTimeout",
  "40P01": "deadlock",
  "40001": "writeConflict",
  "57014": "timeout",
  "42601": "syntax",
  "42P01": "noTable",
  "42703": "noColumn",
  "3D000": "noDatabase",
  "25006": "readOnlyTx",
  "53300": "tooManyConnections",
  "53100": "diskFull",
};

function pg(code: string): PlainId | null {
  const hit = PG[code];
  if (hit) return hit;
  if (code.startsWith("08")) return "connection";
  return null;
}

// ---- MySQL: server error numbers (`1062 (23000)`) --------------------------------------

const MYSQL: Record<number, PlainId> = {
  1062: "unique",
  1586: "unique",
  1451: "fkInUse",
  1452: "fkMissing",
  1216: "fkMissing",
  1217: "fkInUse",
  1048: "notNull",
  1364: "notNull",
  3819: "check",
  1366: "badValue",
  1292: "badValue",
  1411: "badValue",
  1264: "outOfRange",
  1265: "outOfRange",
  1406: "outOfRange",
  1142: "permission",
  1143: "permission",
  1044: "permission",
  1227: "permission",
  1370: "permission",
  1045: "auth",
  1205: "lockTimeout",
  1213: "deadlock",
  3024: "timeout",
  1317: "timeout",
  1064: "syntax",
  1146: "noTable",
  1054: "noColumn",
  1049: "noDatabase",
  1792: "readOnlyTx",
  1040: "tooManyConnections",
  1203: "tooManyConnections",
  1021: "diskFull",
  2002: "connection",
  2003: "connection",
  2005: "connection",
  2013: "connectionLost",
  2006: "connectionLost",
};

function mysql(code: string): PlainId | null {
  const m = /^(\d+)(?: \([0-9A-Z]{5}\))?$/.exec(code);
  if (!m) return null;
  return MYSQL[Number(m[1])] ?? null;
}

// ---- SQLite: extended result codes -----------------------------------------------------

const SQLITE_EXTENDED: Record<number, PlainId> = {
  2067: "unique", // SQLITE_CONSTRAINT_UNIQUE
  1555: "unique", // SQLITE_CONSTRAINT_PRIMARYKEY
  787: "foreignKey", // SQLITE_CONSTRAINT_FOREIGNKEY
  1299: "notNull", // SQLITE_CONSTRAINT_NOTNULL
  275: "check", // SQLITE_CONSTRAINT_CHECK
  3091: "badValue", // SQLITE_CONSTRAINT_DATATYPE (STRICT tables)
};

const SQLITE_PRIMARY: Record<number, PlainId> = {
  3: "permission", // SQLITE_PERM
  5: "fileLocked", // SQLITE_BUSY
  6: "fileLocked", // SQLITE_LOCKED
  8: "fileReadOnly", // SQLITE_READONLY
  9: "timeout", // SQLITE_INTERRUPT
  13: "diskFull", // SQLITE_FULL
  14: "connection", // SQLITE_CANTOPEN
  18: "outOfRange", // SQLITE_TOOBIG
  20: "badValue", // SQLITE_MISMATCH
  23: "permission", // SQLITE_AUTH
};

const SQLITE_NAMES: Record<string, number> = {
  SQLITE_PERM: 3,
  SQLITE_BUSY: 5,
  SQLITE_LOCKED: 6,
  SQLITE_READONLY: 8,
  SQLITE_INTERRUPT: 9,
  SQLITE_FULL: 13,
  SQLITE_CANTOPEN: 14,
  SQLITE_TOOBIG: 18,
  SQLITE_MISMATCH: 20,
};

/** SQLITE_ERROR (1): the fixed English beginnings SQLite writes for these cases. */
function sqliteGeneric(message: string): PlainId {
  if (message.startsWith("no such table:")) return "noTable";
  if (message.startsWith("no such column:")) return "noColumn";
  if (/^near ".*": syntax error$/s.test(message) || message.startsWith("syntax error") || message === "incomplete input") return "syntax";
  return "sqliteError";
}

function sqlite(e: DbError): PlainId | null {
  const ext = typeof e.data?.sqliteExtended === "number" ? e.data.sqliteExtended : null;
  if (ext !== null) {
    const hit = SQLITE_EXTENDED[ext];
    if (hit) return hit;
    const primary = ext & 0xff;
    if (primary === 1) return sqliteGeneric(e.message);
    if (primary === 19) return "check"; // other constraints
    return SQLITE_PRIMARY[primary] ?? null;
  }
  if (e.code === "SQLITE_CONSTRAINT") return "check";
  const n = e.code ? SQLITE_NAMES[e.code] : undefined;
  if (n !== undefined) return SQLITE_PRIMARY[n] ?? null;
  return null;
}

// ---- MongoDB: numeric codes (`11000 DuplicateKey`) -------------------------------------

const MONGO: Record<number, PlainId> = {
  // MongoDB has fields and documents, not columns and rows.
  11000: "uniqueDoc",
  11001: "uniqueDoc",
  13: "permission",
  18: "auth",
  50: "timeout",
  121: "check",
  112: "writeConflict",
  26: "noTable",
  9: "syntax",
  // BadValue: an argument MongoDB can't use (an unknown operator, a bad option…), not a value's format.
  2: "mongoBadValue",
  14: "badValue",
  24: "lockTimeout",
  10107: "replicaReadOnly",
  13435: "replicaReadOnly",
};

function mongo(code: string): PlainId | null {
  const m = /^(\d+)(?: \w+)?$/.exec(code);
  if (!m) return null;
  return MONGO[Number(m[1])] ?? null;
}

// ---- Redis: the error's first word -----------------------------------------------------

const REDIS: Record<string, PlainId> = {
  WRONGTYPE: "wrongType",
  NOAUTH: "noAuth",
  NOPERM: "noPerm",
  WRONGPASS: "wrongPass",
  MOVED: "moved",
  ASK: "moved",
  READONLY: "replicaReadOnly",
  OOM: "outOfMemory",
  BUSY: "scriptBusy",
  LOADING: "loading",
  NOSCRIPT: "noScript",
  EXECABORT: "execAbort",
  ERR: "redisError",
};

/** A cause that means "someone else holds the table, or it took too long": locks, lock
 *  timeouts, deadlocks, write conflicts and timeouts, in any database's codes (1.15.0: the
 *  automatic backup failing for one of these says "wait and try again", not "check the disk"). */
export function busyCause(code: string | null | undefined): boolean {
  if (!code) return false;
  if (["TIMEOUT", "NOVICE_TIMEOUT", "SQLITE_BUSY", "SQLITE_LOCKED", "55P03", "57014", "40P01", "40001"].includes(code)) return true;
  const my = /^(\d+)(?: \([0-9A-Z]{5}\))?$/.exec(code);
  if (my && ["1205", "1213", "3024", "1317", "3572"].includes(my[1]!)) return true;
  return /^(24|50|112)(?: \w+)?$/.test(code); // MongoDB LockTimeout, MaxTimeMSExpired, WriteConflict
}

/** A connection that was there and dropped (so the address is fine): ours,
 *  PostgreSQL's terminated sessions (57P01 admin, 57P02 crash, 57P05 idle timeout) and MySQL's
 *  2013 (lost during a query) and 2006 (gone away). */
export function lostConnection(code: string | null | undefined): boolean {
  if (!code) return false;
  return code === "CONNECTION_LOST" || /^57P0[125]$/.test(code) || /^20(13|06)(?: \(\w+\))?$/.test(code);
}

/** A MongoDB write that was told to stop and hadn't ended when waiting for that was given up: it
 *  isn't "stopped", the server may still be changing data (1.18.0). */
export function notStopped(code: string | null | undefined): boolean {
  return code === "NOT_STOPPED";
}

/** The code to show beside an error: the database's own (PostgreSQL's 23505, MySQL's 1062,
 *  SQLite's SQLITE_CONSTRAINT, Redis's WRONGTYPE), not the app's (`CONNECTION_LOST`, `EDIT_…`):
 *  those are for the program, the message says it in words. The app's have words joined by `_` (SQLite's own begin with `SQLITE_`), or are one
 *  of the few below; `ownCode.test.ts` checks every code the app sets. */
export function shownCode(code: string | null | undefined): string | null {
  if (!code) return null;
  const own = (/^[A-Z]+(_[A-Z0-9]+)+$/.test(code) && !code.startsWith("SQLITE_")) || OWN_SINGLE.has(code);
  return own ? null : code;
}

const OWN_SINGLE = new Set(["CANCELLED", "PERMISSION", "timeout"]);

/** The explanation for an error, or `null` when there is none (the raw error is shown alone). */
export function classify(e: DbError, kind: DbKind | null | undefined): PlainId | null {
  if (e.code === "CANCELLED") return null;
  if (lostConnection(e.code)) return "connectionLost";
  const code = e.code ?? "";
  let hit: PlainId | null = null;
  switch (kind) {
    case "postgres":
      hit = code ? pg(code) : null;
      break;
    case "mysql":
      hit = code ? mysql(code) : null;
      break;
    case "sqlite":
      hit = sqlite(e);
      break;
    case "mongodb":
      hit = code ? mongo(code) : null;
      break;
    case "redis":
      hit = code ? (REDIS[code] ?? null) : null;
      break;
    default:
      hit = null;
  }
  if (hit) return hit;
  if (e.kind === "connection") return "connection";
  return null;
}

/** A Redis console error reply (`WRONGTYPE Operation against…`) as an error: its first word is
 *  the code, as for the errors the app's own commands return. */
export function redisReplyError(text: string): DbError {
  const word = text.split(" ", 1)[0] ?? "";
  return { kind: "query", message: text, code: /^[A-Z]+$/.test(word) ? word : undefined };
}
