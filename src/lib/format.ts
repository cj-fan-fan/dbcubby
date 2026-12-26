// SQL formatting (⌥⌘L). Loaded on demand: sql-formatter stays out of the main bundle.
import { formatDialect, mysql, postgresql, sql, sqlite, type DialectOptions } from "sql-formatter";

import { splitStatements, type Dialect } from "@/lib/sql";

const DIALECTS: Record<Dialect, DialectOptions> = { mysql, postgres: postgresql, sqlite, generic: sql };

/** Bodies the formatter would mangle: routines and triggers with BEGIN … END, dollar quotes. */
function compound(text: string): boolean {
  return /\bBEGIN\b[\s\S]*\bEND\b/i.test(text) || /\$[A-Za-z_]*\$/.test(text);
}

function formatOne(text: string, dialect: Dialect): string | null {
  if (compound(text)) return null;
  try {
    return formatDialect(text, { dialect: DIALECTS[dialect], tabWidth: 2, keywordCase: "preserve", linesBetweenQueries: 1 });
  } catch {
    // Not understood (a client command, vendor syntax): leave it as written.
    return null;
  }
}

export interface FormatResult {
  text: string;
  /** Statements left as written (compound bodies or syntax the formatter does not know). */
  skipped: number;
}

/**
 * Formats every statement in `src` on its own. Text between statements (terminators,
 * comments, DELIMITER lines, blank lines) stays as it was.
 */
export function formatSql(src: string, dialect: Dialect, delimiter?: string): FormatResult {
  const statements = splitStatements(src, { dialect, delimiter });
  let out = "";
  let at = 0;
  let skipped = 0;
  for (const s of statements) {
    out += src.slice(at, s.from);
    const formatted = formatOne(s.text, dialect);
    if (formatted === null) skipped++;
    out += formatted ?? s.text;
    at = s.to;
  }
  out += src.slice(at);
  return { text: out, skipped };
}
