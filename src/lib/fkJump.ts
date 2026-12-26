/**
 * 跳到关联行 (data grid): from a foreign key column (declared, or a virtual relation of the ER
 * diagram) to the referenced row, and from a referenced column to the rows that point at it.
 * The target opens as a table tab filtered with a WHERE condition on the key columns.
 */
import { quoteIdent } from "./sql";
import type { Cell, DbKind, ResultEditInfo, TableLink, TableRef } from "./types";
import { tr } from "@/i18n";

type LinkTable = TableLink["from"];

/** `key` (as the ER model names tables) is the table tab's `table`. */
export function sameTable(key: LinkTable, table: TableRef, kind: DbKind): boolean {
  if (key.name !== table.name) return false;
  if (kind === "mysql") return key.schema === null || key.schema === table.database;
  if (kind === "postgres") return (key.schema ?? "public") === (table.schema ?? "public");
  return true;
}

/** A table of the ER model as a table tab's reference, from the tab it was reached from. */
export function refOf(key: LinkTable, from: TableRef, kind: DbKind): TableRef {
  if (kind === "mysql") return { database: key.schema ?? from.database, schema: null, name: key.name };
  if (kind === "postgres") return { database: from.database, schema: key.schema ?? "public", name: key.name };
  return { database: from.database, schema: from.schema ?? null, name: key.name };
}

function literal(v: string): string {
  return `'${v.replace(/'/g, "''")}'`;
}

/** `a = '1' AND b = 'x'`; `null` when a value is NULL (no row to go to) or binary. */
export function keyFilter(columns: string[], values: Cell[], kind: DbKind): string | null {
  const parts: string[] = [];
  for (const [i, c] of columns.entries()) {
    const v = values[i];
    if (v === null || v === undefined || typeof v !== "string") return null;
    parts.push(`${quoteIdent(c, kind === "mysql" ? "mysql" : "ansi")} = ${literal(v)}`);
  }
  return parts.join(" AND ");
}

export interface FollowTarget {
  /** Menu text, e.g. `customers（id = 5）` or `orders.customer_id`. */
  label: string;
  /** `out`: the row this one references; `in`: rows referencing this one. */
  direction: "out" | "in";
  virtual: boolean;
  table: TableRef;
  /** WHERE condition for the target tab; `null` = not possible (reason in `disabled`). */
  filter: string | null;
  disabled: string | null;
}

const display = (t: LinkTable) => (t.schema ? `${t.schema}.${t.name}` : t.name);

/**
 * Where a cell can lead: for every link whose columns on this table include `column`, the
 * other side, with the condition built from this row's values of all the link's columns.
 */
export function followTargets(
  table: TableRef,
  kind: DbKind,
  links: TableLink[],
  columnNames: string[],
  row: Cell[],
  column: string,
): FollowTarget[] {
  const valuesOf = (cols: string[]): Cell[] | null => {
    const out: Cell[] = [];
    for (const c of cols) {
      const i = columnNames.indexOf(c);
      if (i < 0) return null;
      out.push(row[i] ?? null);
    }
    return out;
  };
  const out: FollowTarget[] = [];
  for (const l of links) {
    for (const direction of ["out", "in"] as const) {
      const mine = direction === "out" ? l.from : l.to;
      const theirs = direction === "out" ? l.to : l.from;
      const myCols = direction === "out" ? l.fromColumns : l.toColumns;
      const theirCols = direction === "out" ? l.toColumns : l.fromColumns;
      if (!sameTable(mine, table, kind) || !myCols.includes(column)) continue;
      const values = valuesOf(myCols);
      const filter = values ? keyFilter(theirCols, values, kind) : null;
      const shown = values ? theirCols.map((c, i) => `${c} = ${values[i] ?? "NULL"}`).join(", ") : "";
      out.push({
        label: direction === "out" ? tr("grid.theirsWithShown", { theirs: display(theirs), shown }) : `${display(theirs)}.${theirCols.join(", ")}`,
        direction,
        virtual: l.virtual,
        table: refOf(theirs, table, kind),
        filter,
        disabled: filter
          ? null
          : !values
            ? tr("grid.resultMissingColumn", { missing: myCols.filter((c) => !columnNames.includes(c)).join(tr("common.listSep")) })
            : tr("grid.valueNULLSoTheresNo"),
      });
    }
  }
  return out;
}

/** Columns of the table that lead somewhere (a mark in their header). */
export function linkedColumns(table: TableRef, kind: DbKind, links: TableLink[]): Set<string> {
  const out = new Set<string>();
  for (const l of links) {
    if (sameTable(l.from, table, kind)) l.fromColumns.forEach((c) => out.add(c));
  }
  return out;
}

/**
 * 跳到关联行 in a query result: a column leads somewhere only when the result's origin
 * analysis is sure it is a column of a table (`certain`); anything else gets no arrow.
 * `linksOf` gives the links of a source table's database (undefined while not loaded).
 */
export function resultFollow(
  info: ResultEditInfo,
  kind: DbKind,
  linksOf: (table: TableRef) => TableLink[] | undefined,
): { columns: Set<number>; targets: (row: Cell[], col: number) => FollowTarget[] } {
  const certain = (col: number) => {
    const c = info.columns[col];
    if (!c || c.source === null || c.column === null) return null;
    const source = info.sources[c.source];
    return source?.certain ? { source: c.source, table: source.table, column: c.column } : null;
  };
  const columns = new Set<number>();
  for (let col = 0; col < info.columns.length; col++) {
    const o = certain(col);
    if (!o) continue;
    const links = linksOf(o.table);
    if (links && linkedColumns(o.table, kind, links).has(o.column)) columns.add(col);
  }
  return {
    columns,
    targets: (row, col) => {
      const o = certain(col);
      const links = o && linksOf(o.table);
      if (!o || !links) return [];
      // This source's columns by result position; other sources' columns never match.
      const names = info.columns.map((c) => (c.source === o.source && c.column !== null ? c.column : "\u0000"));
      return followTargets(o.table, kind, links, names, row, o.column);
    },
  };
}
