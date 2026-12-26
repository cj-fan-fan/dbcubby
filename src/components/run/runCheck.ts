// What happens between "run" and the statements going out: placeholder values are asked for
// (and bound), then dangerous statements are confirmed. SQL here (production connections, or
// all of them when the setting says so); MongoDB and Redis use `confirmDangerousCommand`, which
// asks on every connection as before 1.1.0. Loaded on the first run (not in the main bundle).
import { confirmAction } from "@/components/ui/confirm";
import { api } from "@/lib/api";
import { dialectOf, lineEnds } from "@/lib/sql";
import { findDangers, type FoundDanger, targetText } from "@/lib/sqlDanger";
import { elsewhere, unknownFirstWord } from "@/lib/sqlFirstWord";
import { bindStatement, findPlaceholders, placeholderNames, probeStatements, rememberedValues, rememberValues } from "@/lib/sqlParams";
import type { AppSettings, CommandCheck, DbKind, TableRef } from "@/lib/types";
import { formatCount } from "@/lib/utils";
import { askParams } from "@/stores/paramAsk";
import type { RunStatement } from "@/stores/tabs";
import { tr } from "@/i18n";

export interface RunContext {
  connId: string;
  database: string | null;
  kind: DbKind;
  prod: boolean;
  /** The query tab's session (opened if needed), for the backup line (1.12.0); none: no line. */
  session?: () => Promise<string | null>;
}

async function settings(): Promise<AppSettings | null> {
  return api.settingsGet().then(
    (i) => i.settings,
    () => null,
  );
}

/**
 * The statements ready to send (with their bound values), or `null` when the user cancelled
 * the placeholder panel or the confirmation.
 */
export async function prepareRun(ctx: RunContext, statements: RunStatement[]): Promise<RunStatement[] | null> {
  const s = await settings();
  const dialect = dialectOf(ctx.kind);
  // A typo in the first word (1.15.0): asked before anything else, so a mistyped SELECT
  // doesn't bring up the backup warning. 仍然执行 goes on with every step below unchanged.
  if (!(await confirmTypos(dialect, statements))) return null;
  let out = statements;
  if (s?.placeholders !== false && dialect !== "generic") {
    const counter = { n: 0 };
    const found = statements.map((st) => findPlaceholders(st.sql, dialect, counter));
    const names = placeholderNames(found.flat());
    if (names.length > 0) {
      const values = await askParams({
        connId: ctx.connId,
        names,
        statements: statements.filter((_, i) => found[i].length > 0).map((st) => st.sql),
        initial: rememberedValues(ctx.connId),
      });
      if (!values) return null;
      void rememberValues(ctx.connId, values, ctx.kind, probeStatements(statements.map((st) => st.sql), found));
      out = statements.map((st, i) => (found[i].length > 0 ? { ...st, bind: bindStatement(st.sql, dialect, found[i], values) } : st));
    }
  }
  // MariaDB `DROP DATABASE` of a database holding what no backup holds yet is asked about by
  // the backend when it runs, on every connection (the confirmation here names it too).
  if ((ctx.prod || s?.confirmDangerousAll) && !(await confirmIfDangerous(ctx, statements))) return null;
  return out;
}

/** The question about the dangerous ones of `statements`; `true` when there are none. */
export async function confirmIfDangerous(ctx: RunContext, statements: RunStatement[]): Promise<boolean> {
  const dangers = findDangers(statements, dialectOf(ctx.kind));
  return dangers.length === 0 || confirmDangers(ctx, dangers, statements.length);
}

const DB_NAME: Record<string, string> = { postgres: "PostgreSQL", mysql: "MySQL", sqlite: "SQLite" };

/** 「开头的 SELEC 不是 SQL 关键字，是不是打错了？」: `true` to go on (nothing odd, or 仍然执行). */
export async function confirmTypos(dialect: ReturnType<typeof dialectOf>, statements: RunStatement[]): Promise<boolean> {
  for (const st of statements) {
    const word = unknownFirstWord(st.sql, dialect);
    if (!word) continue;
    return confirmAction({
      title: tr("run.typoTitle"),
      message: elsewhere(word, dialect) ? tr("run.typoNotHere", { word: word.toUpperCase(), db: DB_NAME[dialect] }) : tr("run.typoMessage", { word }),
      detail: st.sql.length > SQL_PREVIEW ? `${st.sql.slice(0, SQL_PREVIEW)}…` : st.sql,
      confirmLabel: tr("run.runAnyway"),
      focusCancel: true,
    });
  }
  return true;
}

/** The table a target names, as the statistics are looked up. */
function tableRef(ctx: RunContext, schema: string | null, name: string): TableRef {
  const db = ctx.database ?? "";
  if (ctx.kind === "mysql") return { database: schema ?? db, schema: null, name };
  if (ctx.kind === "postgres") return { database: db, schema: schema ?? "public", name };
  return { database: schema ?? (db || "main"), schema: null, name };
}

async function estimates(ctx: RunContext, dangers: FoundDanger[]): Promise<Map<string, number | null>> {
  const out = new Map<string, number | null>();
  const refs: { key: string; ref: TableRef }[] = [];
  for (const d of dangers) {
    for (const t of d.targets) {
      if (t.type !== "table" || t.name === "?") continue;
      const key = targetText(t);
      if (out.has(key)) continue;
      out.set(key, null);
      refs.push({ key, ref: tableRef(ctx, t.schema, t.name) });
    }
  }
  if (refs.length === 0 || !ctx.database) return out;
  // Statistics only (no COUNT); a slow catalog must not hold up the question.
  const rows = await Promise.race([
    api.tableRowEstimates(ctx.connId, ctx.database, refs.map((r) => r.ref)).catch(() => null),
    new Promise<null>((r) => setTimeout(() => r(null), 1500)),
  ]);
  rows?.forEach((n, i) => out.set(refs[i].key, n));
  return out;
}

const SQL_PREVIEW = 400;

/** The backup lines of the statements (1.12.0), empty when they can't be had within 2 s. */
async function backupLines(ctx: RunContext, dangers: FoundDanger[]) {
  if (!ctx.session || ctx.kind === "mongodb" || ctx.kind === "redis") return [];
  const { backupApi, planLines, routinesLine } = await import("@/lib/backup");
  const session = ctx.session;
  const plans = await Promise.race([
    session()
      .then((sid) => (sid ? backupApi.plan(sid, ctx.database, dangers.map((d) => d.sql)) : null))
      .catch(() => null),
    new Promise<null>((r) => setTimeout(() => r(null), 2000)),
  ]);
  if (!plans) return [];
  // A dropped schema or database: what it holds besides its tables isn't in the backup.
  const routines = plans.map((p, i) => (dangers[i]?.why === "dropSchema" || dangers[i]?.why === "dropDatabase" ? routinesLine(p, ctx.kind) : null)).find((l) => l !== null);
  return routines ? [...planLines(plans), routines] : planLines(plans);
}

export async function confirmDangers(ctx: RunContext, dangers: FoundDanger[], total: number): Promise<boolean> {
  const [rows, backup] = await Promise.all([estimates(ctx, dangers), backupLines(ctx, dangers)]);
  // Backed up first, all of it: "can't be undone" would contradict the line that says so.
  const saved = backup.some((b) => b.tone === "ok") && backup.every((b) => !b.asks && !b.lost && b.tone !== "off");
  const items = dangers.map((d) => {
    const what = d.targets
      .filter((t) => t.name !== "?")
      .map((t) => {
        const n = t.type === "table" ? rows.get(targetText(t)) : null;
        const label = t.type === "database" ? tr("run.database") : t.type === "schema" ? "schema" : tr("run.table");
        return `${label} ${targetText(t)}${n !== null && n !== undefined ? tr("run.aboutRows", { n: formatCount(n) }) : ""}`;
      })
      .join(tr("common.listSep"));
    const head = total > 1 ? tr("run.statement", { index: d.index + 1 }) : "";
    const sql = lineEnds(d.sql);
    return {
      text: sql.length > SQL_PREVIEW ? `${sql.slice(0, SQL_PREVIEW)}…` : sql,
      notes: [`${head}${what ? `${what} · ` : ""}${d.reason}`],
    };
  });
  return confirmAction({
    title: tr("run.dangerousStatement"),
    message:
      dangers.length === 1
        ? tr(saved ? "run.statementBelowBackedUp" : "run.statementBelowChangesWholeTable")
        : tr(saved ? "run.statementsBelowBackedUp" : "run.statementsBelowChangeWholeTables", { dangersCount: dangers.length }),
    items,
    backup,
    confirmLabel: tr("common.run"),
    tone: ctx.prod ? "prod" : "danger",
  });
}

/**
 * MongoDB / Redis: the question for statements / commands their checks call dangerous (dropping
 * a database or collection, updateMany / deleteMany with an empty filter, FLUSHDB / FLUSHALL,
 * deleting several keys at once…). Asked on every connection, production or not; the
 * production tone only changes the look.
 */
export async function confirmDangerousCommand(opts: {
  prod: boolean;
  items: { text: string; notes: string[] }[];
  message: string;
}): Promise<boolean> {
  return confirmAction({
    title: tr("run.dangerousOperation"),
    message: opts.message,
    items: opts.items,
    confirmLabel: tr("common.run"),
    tone: opts.prod ? "prod" : "danger",
  });
}

/**
 * The question before MongoDB statements run: the dangerous ones on every connection, any that
 * writes on production. `count`: documents in a collection, from the fast estimate.
 */
export async function confirmMongo(prod: boolean, statements: { text: string }[], count: (collection: string) => Promise<number | null>): Promise<boolean> {
  // Parse-only checks (no round trip to the server).
  const checks = await Promise.all(statements.map((s) => api.mongoCheck(s.text).catch(() => null)));
  const dangerous = statements.flatMap((s, i) => (checks[i]?.dangerous ? [{ s, check: checks[i]! }] : []));
  const writes = statements.filter((_, i) => checks[i]?.write);
  if (dangerous.length > 0) {
    const counts = await Promise.all(
      dangerous.map(({ check }) =>
        check.collection
          ? Promise.race([count(check.collection).catch(() => null), new Promise<null>((r) => setTimeout(() => r(null), 1500))])
          : Promise.resolve(null),
      ),
    );
    return confirmDangerousCommand({
      prod,
      message:
        dangerous.length === 1
          ? tr("mongo.statementDropsCollectionDatabaseChan")
          : tr("mongo.statementsDropCollectionDatabaseChan", { dangerousCount: dangerous.length }),
      items: dangerous.map(({ s, check }, i) => ({
        text: s.text,
        notes: [
          `${check.collection ? tr("mongo.collection", { collection: check.collection, aboutDocuments: counts[i] !== null ? tr("mongo.aboutDocuments", { count: formatCount(counts[i]!) }) : "" }) : ""}${check.reason ?? tr("run.dangerousOperation")}`,
        ],
      })),
    });
  }
  if (!prod || writes.length === 0) return true;
  return confirmAction({
    title: tr("common.writeProductionDatabase"),
    message: tr("mongo.connectionMarkedProductionStatements", { writesCount: writes.length }),
    detail: writes.map((s) => s.text).join("\n\n"),
    confirmLabel: tr("common.run"),
    tone: "prod",
  });
}

/** The same for a Redis command. */
export async function confirmRedis(
  prod: boolean,
  text: string,
  db: number,
  check: CommandCheck,
  databases: () => Promise<{ index: number; keys: number }[]>,
): Promise<boolean> {
  if (check.dangerous) {
    // FLUSHDB / FLUSHALL: the key counts the server reports for its databases.
    let note = check.reason ?? tr("redis.dangerousCommand");
    if (check.name === "FLUSHDB" || check.name === "FLUSHALL") {
      const dbs = await databases().catch(() => null);
      const n = dbs ? (check.name === "FLUSHDB" ? (dbs.find((d) => d.index === db)?.keys ?? 0) : dbs.reduce((a, d) => a + d.keys, 0)) : null;
      if (n !== null) note += tr("redis.aboutKeysNow", { n: formatCount(n) });
    }
    return confirmDangerousCommand({
      prod,
      message: tr("redis.dangerousCommandRunDb", { name: check.name, db }),
      items: [{ text, notes: [note] }],
    });
  }
  if (!prod || !check.write) return true;
  return confirmAction({
    title: tr("common.writeProductionDatabase"),
    message: tr("redis.connectionMarkedProductionChangesDat", { name: check.name }),
    detail: text,
    confirmLabel: tr("common.run"),
    tone: "prod",
  });
}
