// Checks before the AI helpers ask for a plan (1.9.0): one statement only, and whether it writes.
import { type Dialect, splitStatements } from "./sql";
import { tokenizeSql } from "./sqlTokens";
import { tr } from "@/i18n";

/**
 * Why `sql` cannot be explained as it is: more than one statement. EXPLAIN of `SELECT 1;
 * DELETE …` would run the DELETE on PostgreSQL and MySQL (the backend refuses it too).
 */
export function notSingle(sql: string, dialect: Dialect): string | null {
  const n = splitStatements(sql, { dialect }).length;
  if (n === 1) return null;
  return n === 0 ? tr("ai.noStatement") : tr("ai.thereStatementsHerePlanCovers", { n });
}

const WRITES = new Set(["INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "UPSERT"]);

/** Whether `sql` changes data (for the 实际执行 confirmation): a write keyword anywhere, except FOR UPDATE / KEY UPDATE. */
export function writes(sql: string, dialect: Dialect): boolean {
  const toks = tokenizeSql(sql, dialect);
  return toks.some(
    (t, i) => t.kind === "word" && WRITES.has(t.up) && !(t.up === "UPDATE" && ["FOR", "KEY"].includes(toks[i - 1]?.up ?? "")),
  );
}
