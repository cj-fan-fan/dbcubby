// Running a health-check fix (1.13.0): the statements of a plan as one script, a confirmation
// on production connections first (so that "you'll be asked again" is true), and always
// auto-commit, so no DDL is left holding a table lock in an open transaction. More than one
// statement: sent as one `BEGIN; …; COMMIT;` script, which 1.12.0 backs up and
// runs as one transaction — one failing undoes the others. The backup comes first: a structure
// backup is written before the statements run, and they run only if it worked.
import type { FixPlan } from "@/lib/health";
import type { DbKind } from "@/lib/types";
import type { RunStatement } from "@/stores/tabs";

export interface FixDeps {
  prod: boolean;
  /** The production confirmation; `false`: nothing happens. */
  confirm: (statements: string[]) => Promise<boolean>;
  /** Opens a new query tab with `sql`; its id, or null when it couldn't. */
  open: (sql: string) => string | null;
  /** Switches that tab to auto-commit. */
  autoCommit: (id: string) => Promise<void>;
  run: (id: string, statements: RunStatement[]) => Promise<void>;
}

/** The editor text and the statements to run (a policy template stays in the text as comments). */
export function fixScript(plan: FixPlan, withOptional: boolean, kind: DbKind | null = null): { text: string; statements: RunStatement[] } {
  const optionalRuns = !!plan.optional && !plan.optionalIsTemplate;
  const runs = [...plan.statements, ...(optionalRuns && withOptional && plan.optional ? [plan.optional] : [])];
  const end = (s: string) => (s.trimEnd().endsWith(";") ? s.trimEnd() : `${s.trimEnd()};`);
  let text = "";
  const statements: RunStatement[] = [];
  // CREATE INDEX CONCURRENTLY can't run in a transaction; MySQL's DDL commits on its own.
  const oneTx = runs.length > 1 && kind !== "mysql" && !runs.some((s) => /\bCONCURRENTLY\b/i.test(s));
  if (oneTx) {
    text = ["BEGIN;", ...runs.map(end), "COMMIT;"].join("\n");
    statements.push({ sql: text, from: 0 });
    text += "\n";
  } else {
    for (const s of runs) {
      const sql = end(s);
      statements.push({ sql, from: text.length });
      text += `${sql}\n`;
    }
  }
  if (plan.optional && plan.optionalIsTemplate) text += `\n${plan.optional}\n`;
  return { text, statements };
}

/** Opens the fix in a new query tab and, with `execute`, runs it there. Returns the tab id
 * (null: cancelled at the production confirmation, or no tab). */
export async function runFix(plan: FixPlan, withOptional: boolean, execute: boolean, deps: FixDeps, opened?: (id: string) => void, kind: DbKind | null = null): Promise<string | null> {
  const { text, statements } = fixScript(plan, withOptional, kind);
  if (execute && deps.prod && !(await deps.confirm(statements.map((s) => s.sql)))) return null;
  const id = deps.open(text);
  if (!id) return null;
  opened?.(id);
  if (!execute) return id;
  await deps.autoCommit(id);
  await deps.run(id, statements);
  return id;
}
