// 1.15.0: a statement whose first word isn't one any statement of this
// database starts with is almost always a typo (`SELEC * FROM t`). It is asked about before
// anything else — the placeholders, the dangerous-statement confirmation, the backup — and
// 「仍然执行」 goes on with all of them exactly as before. A word missing from these lists only
// adds this question: it never skips a protection.
import type { Dialect } from "./sql";

/** Words a statement can start with, in every SQL database here. */
const COMMON = [
  "ALTER", "ANALYZE", "BEGIN", "CALL", "COMMIT", "CREATE", "DELETE", "DROP", "END", "EXPLAIN", "GRANT", "INSERT",
  "RELEASE", "REPLACE", "REVOKE", "ROLLBACK", "SAVEPOINT", "SELECT", "SET", "SHOW", "START", "TABLE", "TRUNCATE",
  "UPDATE", "VALUES", "WITH",
];

/** The statements of each database's manual ("SQL Commands" / "SQL Statements"). */
const BY_DIALECT: Record<Exclude<Dialect, "generic">, string[]> = {
  // PostgreSQL 17 "SQL Commands".
  postgres: [
    "ABORT", "CHECKPOINT", "CLOSE", "CLUSTER", "COMMENT", "COPY", "DEALLOCATE", "DECLARE", "DISCARD", "DO", "EXECUTE",
    "FETCH", "IMPORT", "LISTEN", "LOAD", "LOCK", "MERGE", "MOVE", "NOTIFY", "PREPARE", "REASSIGN", "REFRESH", "REINDEX",
    "RESET", "SECURITY", "UNLISTEN", "VACUUM",
  ],
  // MySQL 8.4 "SQL Statements", the compound-statement words (a BEGIN … END body sent on its
  // own) and the client's DELIMITER.
  mysql: [
    "BINLOG", "CACHE", "CHANGE", "CHECK", "CHECKSUM", "CLONE", "DEALLOCATE", "DESC", "DESCRIBE", "DO", "EXECUTE", "FLUSH",
    "GET", "HANDLER", "HELP", "IMPORT", "INSTALL", "KILL", "LOAD", "LOCK", "OPTIMIZE", "PREPARE", "PURGE", "RENAME",
    "REPAIR", "RESET", "RESIGNAL", "RESTART", "SHUTDOWN", "SIGNAL", "STOP", "UNINSTALL", "UNLOCK", "USE", "XA",
    "DECLARE", "IF", "CASE", "LOOP", "REPEAT", "WHILE", "ITERATE", "LEAVE", "RETURN", "OPEN", "CLOSE", "FETCH",
    "DELIMITER",
  ],
  // SQLite "SQL As Understood By SQLite".
  sqlite: ["ATTACH", "DETACH", "PRAGMA", "REINDEX", "VACUUM"],
};

const KNOWN: Record<Exclude<Dialect, "generic">, Set<string>> = {
  postgres: new Set([...COMMON, ...BY_DIALECT.postgres]),
  mysql: new Set([...COMMON, ...BY_DIALECT.mysql]),
  sqlite: new Set([...COMMON, ...BY_DIALECT.sqlite]),
};

/** Every word a statement of `dialect` may start with (for tests and the docs). */
export function statementWords(dialect: Exclude<Dialect, "generic">): ReadonlySet<string> {
  return KNOWN[dialect];
}

/** Whether the word starts statements in another database's SQL (`MERGE` on MySQL): not a typo,
 *  this database just doesn't have the statement. */
export function elsewhere(word: string, dialect: Dialect): boolean {
  const w = word.toUpperCase();
  return Object.entries(KNOWN).some(([d, set]) => d !== dialect && set.has(w));
}

/** Past a `/* … *\/` comment starting at `i`; PostgreSQL's nest. `-1`: it never ends. */
function commentEnd(sql: string, i: number, nested: boolean): number {
  let depth = 1;
  for (let j = i + 2; j < sql.length - 1; j++) {
    if (sql[j] === "*" && sql[j + 1] === "/") {
      depth--;
      j++;
      if (depth === 0) return j + 1;
    } else if (nested && sql[j] === "/" && sql[j + 1] === "*") {
      depth++;
      j++;
    }
  }
  return -1;
}

/**
 * The statement's first word when no statement of `dialect` starts with it (`SELEC`), else
 * `null`. Comments and opening parentheses before it are skipped. Anything that doesn't start
 * with a plain word (a quote, a number, psql's `\d`, SQLite's `.tables`, a MySQL executable comment `/*!`),
 * a word followed by `:` (a MySQL label) and other databases: `null` — the database answers.
 */
export function unknownFirstWord(sql: string, dialect: Dialect): string | null {
  if (dialect === "generic") return null;
  let i = 0;
  const n = sql.length;
  for (;;) {
    while (i < n && (/\s/.test(sql[i]!) || sql[i] === "(")) i++;
    if (sql.startsWith("--", i) || (dialect === "mysql" && sql[i] === "#")) {
      const end = sql.indexOf("\n", i);
      if (end < 0) return null;
      i = end + 1;
    } else if (sql.startsWith("/*", i)) {
      // MySQL's executable comment is code: not read here.
      if (dialect === "mysql" && sql[i + 2] === "!") return null;
      const end = commentEnd(sql, i, dialect === "postgres");
      if (end < 0) return null;
      i = end;
    } else break;
  }
  const m = /^[A-Za-z_][A-Za-z0-9_]*/.exec(sql.slice(i, i + 64));
  if (!m) return null;
  const word = m[0];
  // `label: BEGIN …` (MySQL), `name:` anywhere: not a keyword position.
  if (/^\s*:/.test(sql.slice(i + word.length, i + word.length + 8))) return null;
  return KNOWN[dialect].has(word.toUpperCase()) ? null : word;
}
