// 新手界面 (1.15.0): what the table grid shows on top of the stored values — the names foreign
// keys point at (`42 · 张三`) and values in plain words (已付款, ¥12.30, a local date). All of it
// is display only: the grid's cell values, copying, pasting, editing, filtering, sorting and
// exporting keep the raw values, and none of it is sent to AI or to agent tools.
import { Filter, Tag, Type } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { ContextMenuItem, ContextMenuSeparator, ContextMenuSub, ContextMenuSubContent, ContextMenuSubTrigger } from "@/components/ui/context-menu";
import { confirmAction } from "@/components/ui/confirm";
import { api, toDbError } from "@/lib/api";
import { sameTable } from "@/lib/fkJump";
import type { BriefTable } from "@/lib/notes";
import { showValue, tableDisplay } from "@/lib/novice/display";
import { quoteIdent } from "@/lib/sql";
import type { Cell, DbKind, DisplayRule, LabelCandidate, LabelsOut, QueryResult, TableDisplay, TableLink } from "@/lib/types";
import { useConnections } from "@/stores/connections";
import { fkDeniedFor, fkLabelsOn, noteFkDenied, plainValuesOn, useNovice } from "@/stores/novice";
import { type TableTab, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { locale, tr } from "@/i18n";

import type { GridDisplay } from "./EditGrid";

const DEBOUNCE_MS = 150;

/** A display setting that couldn't be saved (novice.json / the rules file): said, not swallowed. */
export function saveFailed(e: unknown) {
  void confirmAction({ title: tr("novice.displaySaveFailed"), message: toDbError(e).message, confirmLabel: tr("common.close") });
}
const MAX_VALUES = 200;

/** A single-column foreign key of the shown table (declared or a virtual relation). */
interface FkCol {
  col: number;
  /** The referenced table as the backend names it, and its column. */
  schema: string | null;
  table: string;
  keyColumn: string;
  virtual: boolean;
}

const refKey = (f: Pick<FkCol, "schema" | "table" | "keyColumn">) => `${f.schema ?? ""}\u0001${f.table}\u0001${f.keyColumn}`;

/** The links that start at this table with one column each, by result column. */
export function fkColumns(tab: Pick<TableTab, "table">, dialect: DbKind, links: TableLink[] | undefined, names: string[]): FkCol[] {
  if (!links) return [];
  const out: FkCol[] = [];
  for (const l of links) {
    if (l.fromColumns.length !== 1 || l.toColumns.length !== 1 || !sameTable(l.from, tab.table, dialect)) continue;
    const col = names.indexOf(l.fromColumns[0]);
    if (col < 0 || out.some((f) => f.col === col)) continue;
    out.push({
      col,
      // MySQL: another database's table keeps its name here, so the backend can say it doesn't look there.
      schema: dialect === "postgres" ? (l.to.schema ?? "public") : dialect === "mysql" ? (l.to.schema ?? null) : null,
      table: l.to.name,
      keyColumn: l.toColumns[0],
      virtual: l.virtual,
    });
  }
  return out;
}

/** The distinct values to look up: loaded rows in view, not looked up before, at most 200 per table. */
export function wantedValues(fks: FkCol[], rows: Cell[][], from: number, to: number, known: Map<string, string | null>): Map<string, { f: FkCol; values: string[] }> {
  const out = new Map<string, { f: FkCol; values: string[] }>();
  const end = Math.min(rows.length, to);
  for (const f of fks) {
    const k = refKey(f);
    const entry = out.get(k) ?? { f, values: [] };
    const seen = new Set(entry.values);
    for (let r = Math.max(0, from); r < end && entry.values.length < MAX_VALUES; r++) {
      const v = rows[r]?.[f.col];
      if (typeof v !== "string" || seen.has(v) || known.has(`${k}\u0000${v}`)) continue;
      seen.add(v);
      entry.values.push(v);
    }
    if (entry.values.length > 0) out.set(k, entry);
  }
  return out;
}

/** The condition 「按这个值筛选」 puts in the filter: the raw value, quoted (never the shown text). */
export function valueFilter(column: string, raw: Cell | undefined, dialect: DbKind): string | null {
  const name = quoteIdent(column, dialect === "mysql" ? "mysql" : "ansi");
  if (raw === null) return `${name} IS NULL`;
  if (typeof raw !== "string") return null;
  // MySQL reads backslashes in strings as escapes (unless NO_BACKSLASH_ESCAPES): not offered.
  if (dialect === "mysql" && raw.includes("\\")) return null;
  if (raw.includes("\u0000")) return null;
  return `${name} = '${raw.replace(/'/g, "''")}'`;
}

function ruleTip(rule: DisplayRule): string | undefined {
  if (rule.kind === "money") {
    const currency = rule.currency ?? rule.symbol;
    return currency ? tr("novice.ruleMoneyTip", { divisor: rule.divisor, currency }) : tr("novice.ruleMoneyNoCurrencyTip", { divisor: rule.divisor });
  }
  if (rule.kind === "epoch") return rule.unit === "s" ? tr("novice.ruleEpochSTip") : rule.unit === "ms" ? tr("novice.ruleEpochMsTip") : tr("novice.ruleEpochUsTip");
  return undefined;
}

interface Args {
  tab: TableTab;
  dialect: DbKind;
  links: TableLink[] | undefined;
  brief: BriefTable | undefined;
  result: QueryResult;
}

export function useNoviceDisplay({ tab, dialect, links, brief, result }: Args): GridDisplay | undefined {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const sql = dialect === "postgres" || dialect === "mysql" || dialect === "sqlite";
  const database = tab.table.database;
  const dKey = `${tab.connId}\u0000${database}`;
  const list = useNovice((s) => s.displays[dKey]);
  // Plain values off (full mode's default): the stored values, meanings on hover as in 1.14.0.
  const raw = useNovice((s) => !plainValuesOn(s, cfg));
  const fkOn = useNovice((s) => fkLabelsOn(s, cfg));
  useEffect(() => {
    if (sql) void useNovice.getState().loadDisplays(tab.connId, database);
  }, [sql, tab.connId, database]);

  const names = useMemo(() => result.columns.map((c) => c.name), [result]);
  const own = tableDisplay(list, tab.table.schema ?? null, tab.table.name);
  const noteCols = useMemo(() => new Map((brief?.columns ?? []).map((c) => [c.name, c])), [brief]);
  const fks = useMemo(() => (sql ? fkColumns(tab, dialect, links, names) : []), [sql, tab, dialect, links, names]);
  const fkByCol = useMemo(() => new Map(fks.map((f) => [f.col, f])), [fks]);
  // A rule or a value meaning added while the table is open: a new version, so the grid
  // redraws and measures the columns again (1.15.0).
  const metaSig = JSON.stringify([own?.columns ?? {}, [...noteCols.values()].map((c) => [c.name, c.values ?? null])]);
  const metaVersion = useMemo(() => {
    let h = 5381;
    for (let i = 0; i < metaSig.length; i++) h = ((h * 33) ^ metaSig.charCodeAt(i)) >>> 0;
    return h % 9973;
  }, [metaSig]);

  // ---- Names of what foreign keys point at ---------------------------------------------
  const known = useRef(new Map<string, string | null>());
  const status = useRef(new Map<string, LabelsOut>());
  const [version, setVersion] = useState(0);
  const range = useRef<[number, number]>([0, 60]);
  const timer = useRef<number | undefined>(undefined);
  const busy = useRef(false);
  const again = useRef(false);
  const live = useRef({ fks, rows: result.rows, on: fkOn });
  live.current = { fks, rows: result.rows, on: fkOn };

  const fetchNow = useCallback(async () => {
    if (busy.current) {
      again.current = true;
      return;
    }
    const { fks: f, rows, on } = live.current;
    if (!on || f.length === 0) return;
    // Tables this account may not read: not asked again until a refresh (1.15.0).
    const readable = f.filter((x) => !fkDeniedFor(tab.connId, database, refKey(x)));
    const want = wantedValues(readable, rows, range.current[0], range.current[1], known.current);
    if (want.size === 0) return;
    busy.current = true;
    try {
      const reqs = [...want.values()].map(({ f: x, values }) => ({ schema: x.schema, table: x.table, keyColumn: x.keyColumn, values }));
      const out = await api.fkLabels(tab.connId, database, reqs).catch(() => null);
      if (out) {
        for (const [i, o] of out.entries()) {
          const req = reqs[i];
          if (!req) continue;
          const k = refKey(req);
          status.current.set(k, o);
          if (o.status === "denied") noteFkDenied(tab.connId, database, k, o);
          // Only answers are kept: a name, or "no such row" (looked up and not there), or "no
          // column to name rows with". A lookup that failed or timed out is
          // asked again on the next page, scroll or refresh (1.15.0: a lock held for a while
          // left the names empty for good).
          if (o.status !== "ok" && o.status !== "noLabelColumn") continue;
          for (const v of req.values) known.current.set(`${k}\u0000${v}`, o.labels[v] ?? null);
        }
        setVersion((v) => v + 1);
      }
    } finally {
      busy.current = false;
      if (again.current) {
        again.current = false;
        void fetchNow();
      }
    }
  }, [tab.connId, database]);

  const schedule = useCallback(() => {
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => void fetchNow(), DEBOUNCE_MS);
  }, [fetchNow]);
  useEffect(() => () => window.clearTimeout(timer.current), []);

  // A changed choice of name column (or connection switch) starts over, and looks up what is
  // in view at once. Only the name columns count: adding a display rule to a table doesn't
  // throw away the names (1.15.0).
  const listSig = labelSig(list);
  const started = useRef(false);
  useEffect(() => {
    if (!started.current) {
      started.current = true;
      return;
    }
    known.current.clear();
    status.current.clear();
    setVersion((v) => v + 1);
    if (live.current.on && live.current.fks.length > 0) schedule();
  }, [listSig, fkOn, tab.connId, database, schedule]);
  // A new page, new links or the switch turned on: look up what is in view.
  useEffect(() => {
    if (fkOn && fks.length > 0) schedule();
  }, [result, fks, fkOn, schedule, version === 0]); // eslint-disable-line react-hooks/exhaustive-deps

  const onVisible = useCallback(
    (from: number, to: number) => {
      range.current = [from, to];
      if (live.current.on && live.current.fks.length > 0) schedule();
    },
    [schedule],
  );

  return useMemo<GridDisplay | undefined>(() => {
    const rules = own?.columns ?? {};
    const textOf = (col: number, value: string): string | undefined => {
      if (raw) return undefined;
      const name = names[col];
      if (name === undefined) return undefined;
      return showValue(value, noteCols.get(name)?.values, rules[name], locale());
    };
    const sideOf = (col: number, value: string): string | undefined => {
      if (!fkOn) return undefined;
      const f = fkByCol.get(col);
      if (!f) return undefined;
      return known.current.get(`${refKey(f)}\u0000${value}`) ?? undefined;
    };
    const columns = new Set<number>(fks.map((f) => f.col));
    for (const [i, n] of names.entries()) if (rules[n] || noteCols.get(n)?.values?.length) columns.add(i);
    if (columns.size === 0 && !sql) return undefined;
    return {
      version: (metaVersion * 100000 + version) * 4 + (raw ? 1 : 0) + (fkOn ? 2 : 0),
      columns,
      text: textOf,
      side: sideOf,
      hover: (col, value) => (textOf(col, value) !== undefined || sideOf(col, value) !== undefined ? tr("novice.rawValue", { value }) : undefined),
      header: (col) => {
        const name = names[col];
        const parts: string[] = [];
        const rule = name !== undefined ? rules[name] : undefined;
        const tip = rule ? ruleTip(rule) : undefined;
        if (tip) parts.push(tip);
        const f = fkByCol.get(col);
        if (f) {
          const s = fkDeniedFor(tab.connId, database, refKey(f)) ?? status.current.get(refKey(f));
          const target = `${f.table}`;
          if (!fkOn) parts.push(tr("novice.fkOffTip"));
          else if (s?.status === "ok" && s.labelColumn) parts.push(tr("novice.fkHeaderTip", { table: target, column: s.labelColumn }));
          else if (s?.status === "noLabelColumn") parts.push(tr("novice.fkNoLabelTip", { table: target }));
          else if (s?.status === "unavailable") parts.push(tr("novice.fkUnavailableTip"));
          else if (s?.status === "denied") parts.push(tr("novice.fkDeniedTip", { table: target }));
        }
        return parts.length ? parts.join("\n") : undefined;
      },
      menu: sql ? (col, _row, value) => <CellMenu tab={tab} dialect={dialect} column={names[col] ?? ""} value={value} fk={fkByCol.get(col)} own={own} /> : undefined,
      onVisible,
    };
  }, [own, raw, fkOn, names, noteCols, fks, fkByCol, sql, version, metaVersion, tab, dialect, onVisible]);
}

/** 「显示成…」's choices. A foreign key's value is a key, not an amount or a time (1.15.0):
 *  only 「原样」 there. */
export function showAsChoices(isFk: boolean): { label: string; rule: DisplayRule | null }[] {
  const choices: { label: string; rule: DisplayRule | null }[] = [
    { label: tr("novice.showAsRaw"), rule: null },
    { label: tr("novice.showAsCnyCents"), rule: { kind: "money", divisor: 100, currency: "CNY" } },
    { label: tr("novice.showAsUsdCents"), rule: { kind: "money", divisor: 100, currency: "USD" } },
    { label: tr("novice.showAsMoney1000"), rule: { kind: "money", divisor: 1000, currency: null } },
    { label: tr("novice.showAsEpochS"), rule: { kind: "epoch", unit: "s" } },
    { label: tr("novice.showAsEpochMs"), rule: { kind: "epoch", unit: "ms" } },
    { label: tr("novice.showAsEpochUs"), rule: { kind: "epoch", unit: "us" } },
  ];
  return isFk ? choices.filter((c) => c.rule === null) : choices;
}

/** What the cached names depend on: the chosen name columns only (a display rule added to a
 *  table doesn't throw the names away; 1.15.0). */
export function labelSig(list: readonly TableDisplay[] | undefined): string {
  return JSON.stringify(list?.filter((d) => d.labelColumn).map((d) => [d.schema, d.table, d.labelColumn]) ?? []);
}

/**
 * Choosing how to show a column turns plain values on for the whole connection when they are
 * off (full mode's default), else the choice would seem to do nothing; a note says so, since
 * every table of the connection now shows its values' meanings.
 */
export function plainValuesForRule(connId: string): void {
  const n = useNovice.getState();
  const cfg = useConnections.getState().configs.find((c) => c.id === connId);
  if (plainValuesOn(n, cfg)) return;
  void n
    .setPlainValues(connId, true)
    .then(() => useUi.getState().showHint(tr("novice.plainValuesTurnedOn", { toggle: tr("novice.plainValuesToggle") })))
    .catch(saveFailed);
}

/** 「按这个值筛选」, 「显示成…」 and 「显示名用…」 for a cell's column. */
function CellMenu({ tab, dialect, column, value, fk, own }: { tab: TableTab; dialect: DbKind; column: string; value: Cell | undefined; fk: FkCol | undefined; own: TableDisplay | undefined }) {
  const filter = valueFilter(column, value, dialect);
  const rule = own?.columns?.[column];
  const save = (next: DisplayRule | null) => {
    if (next) plainValuesForRule(tab.connId);
    const columns = { ...(own?.columns ?? {}) };
    if (next) columns[column] = next;
    else delete columns[column];
    void useNovice
      .getState()
      .setTableDisplay(tab.connId, tab.table.database, { schema: tab.table.schema ?? null, table: tab.table.name, labelColumn: own?.labelColumn ?? null, columns })
      .catch(saveFailed);
  };
  const offered = showAsChoices(!!fk);
  const same = (a: DisplayRule | null | undefined, b: DisplayRule | null) =>
    !a ? !b : !!b && a.kind === b.kind && (a.kind !== "money" || (b.kind === "money" && a.divisor === b.divisor && (a.currency ?? null) === (b.currency ?? null) && !a.symbol)) && (a.kind !== "epoch" || (b.kind === "epoch" && a.unit === b.unit));
  return (
    <>
      <ContextMenuItem
        disabled={!filter}
        title={filter ?? tr("novice.filterByValueNo")}
        onSelect={() => filter && void useTabs.getState().setFilter(tab.id, filter)}
      >
        <Filter />
        {tr("novice.filterByValue")}
      </ContextMenuItem>
      <ContextMenuSub>
        <ContextMenuSubTrigger>
          <Type />
          {tr("novice.showAs")}
        </ContextMenuSubTrigger>
        <ContextMenuSubContent>
          {offered.map((c) => (
            <ContextMenuItem key={c.label} onSelect={() => save(c.rule)}>
              <span className="w-3.5 text-center">{same(rule, c.rule) ? "✓" : ""}</span>
              {c.label}
            </ContextMenuItem>
          ))}
          <ContextMenuSeparator />
          <ContextMenuItem onSelect={() => useTabs.getState().openTable(tab.connId, tab.table, { view: "notes" })}>
            <span className="w-3.5" />
            {tr("novice.showAsMeanings")}
          </ContextMenuItem>
        </ContextMenuSubContent>
      </ContextMenuSub>
      {fk && <LabelColumnSub tab={tab} fk={fk} />}
      <ContextMenuSeparator />
    </>
  );
}

/** 「显示名用…」: which column of the referenced table names its rows (saved with the notes). */
function LabelColumnSub({ tab, fk }: { tab: TableTab; fk: FkCol }) {
  const [list, setList] = useState<LabelCandidate[] | null>(null);
  const dKey = `${tab.connId}\u0000${tab.table.database}`;
  const displays = useNovice((s) => s.displays[dKey]);
  const entry = tableDisplay(displays, fk.schema, fk.table);
  const load = () => {
    if (list) return;
    api.fkLabelCandidates(tab.connId, tab.table.database, fk.schema, fk.table).then(setList, () => setList([]));
  };
  const choose = (labelColumn: string | null) =>
    void useNovice
      .getState()
      .setTableDisplay(tab.connId, tab.table.database, { schema: fk.schema, table: fk.table, labelColumn, columns: entry?.columns ?? {} })
      .catch(saveFailed);
  const why = (r: LabelCandidate["refused"]) =>
    r === "sensitive" ? tr("novice.labelRefusedSensitive") : r === "notText" ? tr("novice.labelRefusedNotText") : r === "isKey" ? tr("novice.labelRefusedKey") : r ? tr("novice.labelRefusedMissing") : "";
  return (
    <ContextMenuSub onOpenChange={(o) => o && load()}>
      <ContextMenuSubTrigger>
        <Tag />
        {tr("novice.labelColumnMenu", { table: fk.table })}
      </ContextMenuSubTrigger>
      <ContextMenuSubContent className="max-h-80 overflow-y-auto">
        <ContextMenuItem onSelect={() => choose(null)}>
          <span className="w-3.5 text-center">{entry?.labelColumn ? "" : "✓"}</span>
          {tr("novice.labelColumnAuto")}
        </ContextMenuItem>
        <ContextMenuSeparator />
        {list === null && <div className="px-2 py-1 text-xs text-muted-foreground">{tr("common.loading")}</div>}
        {list?.map((c) => (
          <ContextMenuItem key={c.name} disabled={!!c.refused} title={why(c.refused) || undefined} onSelect={() => choose(c.name)}>
            <span className="w-3.5 text-center">{entry?.labelColumn === c.name ? "✓" : ""}</span>
            {c.name}
            {c.refused && <span className="ml-auto pl-3 text-[11px]">{why(c.refused)}</span>}
          </ContextMenuItem>
        ))}
      </ContextMenuSubContent>
    </ContextMenuSub>
  );
}
