// The dangerous-statement check of a scheduled script (1.6.0), with the same rules as running
// a statement on a production connection (lib/sqlDanger.ts). The schedule pages load it.
import { dialectOf, splitStatements } from "@/lib/sql";
import { dangerReason, findDangers, targetText, type Danger, type DangerWhy } from "@/lib/sqlDanger";
import type { Action, DangerItem } from "@/lib/schedule";
import type { DbKind } from "@/lib/types";
import { tr } from "@/i18n";

/** The dangerous statements of a script, as found (worded when shown). */
export function scriptDangers(text: string, kind: DbKind): DangerItem[] {
  const dialect = dialectOf(kind);
  const statements = splitStatements(text, { dialect }).map((s) => ({ sql: s.text }));
  return findDangers(statements, dialect).map((d) => ({
    kind: d.kind,
    why: d.why,
    ...(d.condition !== undefined ? { condition: d.condition } : {}),
    targets: d.targets.map(targetText),
  }));
}

const VERBS: Record<Danger["kind"], string> = { update: "UPDATE", delete: "DELETE", truncate: "TRUNCATE", drop: "DROP" };
const WHYS = new Set<string>(["noWhere", "alwaysTrue", "truncate", "dropTable", "dropDatabase", "dropSchema"]);

/** One line per danger, in the current language (`DELETE t：没有 WHERE 条件`). */
export function describeScriptDanger(d: DangerItem): string {
  const what = (d.targets ?? []).join(tr("common.listSep"));
  const verb = VERBS[d.kind as Danger["kind"]] ?? d.kind.toUpperCase();
  const reason = WHYS.has(d.why) ? dangerReason(d.why as DangerWhy, d.condition) : d.why;
  return tr("misc.verbTargetsReason", { verb, what: what ? ` ${what}` : "", reason });
}

/**
 * What a script task stores for its dangers: the lines as worded now (what 1.9.0 and earlier
 * read and show, so going back to them keeps the tasks) and what was found.
 */
export function dangerFields(found: DangerItem[]): { dangers: string[]; dangerItems: DangerItem[] } {
  return { dangers: found.map(describeScriptDanger), dangerItems: found };
}

/** The dangers of a script task as shown now: worded from what was found, else the saved lines. */
export function shownDangers(action: Extract<Action, { type: "script" }>): string[] {
  return action.dangerItems?.length ? action.dangerItems.map(describeScriptDanger) : action.dangers;
}
