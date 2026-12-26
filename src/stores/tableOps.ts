// Sidebar table operations: rename, copy (structure / structure and data), truncate, drop.
// Each one shows the statements it will run and asks first; on a production connection the
// table's name has to be typed. Open tabs on the table follow (rename) or close (drop).
import { confirmAction, promptText } from "@/components/ui/confirm";
import { api, toDbError } from "@/lib/api";
import type { TableOp } from "@/lib/design";
import { notifyHistory } from "@/lib/historyBus";
import { seenOf } from "@/lib/place";
import type { TableRef } from "@/lib/types";
import { tablesKey, useConnections } from "@/stores/connections";
import { type EditingTab, placeNow, type Tab, useTabs } from "@/stores/tabs";
import { tr } from "@/i18n";

export type TableOpKind = TableOp["kind"] | "copyData";

const TITLES: Record<TableOpKind, string> = {
  get rename() { return tr("tabs.renameTable"); },
  get copy() { return tr("tabs.duplicateTableStructureOnly"); },
  get copyData() { return tr("tabs.duplicateTableStructureData"); },
  get truncate() { return tr("tabs.emptyTable"); },
  get drop() { return tr("tabs.deleteTable"); },
};

function sameTable(connId: string, table: TableRef) {
  return (t: Tab) =>
    (t.kind === "table" || t.kind === "design") &&
    t.connId === connId &&
    t.table.database === table.database &&
    (t.table.schema ?? null) === (table.schema ?? null) &&
    t.table.name === table.name;
}

function label(table: TableRef) {
  return table.schema ? `${table.schema}.${table.name}` : table.name;
}

export async function runTableOp(connId: string, table: TableRef, kind: TableOpKind) {
  const conns = useConnections.getState();
  const cfg = conns.getConfig(connId);
  if (!cfg) return;
  // The table was picked in what was read there: run there or not at all.
  const from = seenOf(placeNow(connId));
  const prod = cfg.environment === "prod";
  const title = TITLES[kind];

  let op: TableOp;
  if (kind === "rename" || kind === "copy" || kind === "copyData") {
    const existing = new Set(
      (conns.tables[tablesKey(connId, table.database, table.schema ?? null)] ?? []).map((t) => t.name),
    );
    const name = await promptText({
      title,
      message: kind === "rename" ? tr("tabs.giveNewName", { table: label(table) }) : tr("tabs.duplicateNewTable", { table: label(table), dataNote: kind === "copyData" ? tr("tabs.data") : tr("tabs.withoutData") }),
      label: tr("tabs.newTableName"),
      initial: kind === "rename" ? table.name : freeName(existing, `${table.name}_copy`),
      confirmLabel: tr("common.next"),
      mono: true,
      validate: (v) => {
        const n = v.trim();
        if (!n) return tr("tabs.tableNameCantEmpty");
        if (kind === "rename" && n === table.name) return tr("tabs.thatsCurrentName");
        if (existing.has(n) && n !== table.name) return tr("tabs.tableViewNameAlreadyExists");
        return null;
      },
    });
    if (name === null) return;
    op = kind === "rename" ? { kind: "rename", newName: name.trim() } : { kind: "copy", newName: name.trim(), withData: kind === "copyData" };
  } else {
    op = { kind };
  }

  let statements: string[];
  let notes: string[];
  // 1.12.0: what is backed up first, for the confirmation (none when it can't be had in 2 s).
  const backupLine =
    kind === "truncate" || kind === "drop"
      ? import("@/lib/backup").then(async (m) => {
          const plan = await m.planForTables(connId, table.database, kind === "drop" ? "dropTable" : "truncate", [m.targetOf(cfg.kind, table)]);
          return m.planLines([plan]);
        })
      : Promise.resolve([]);
  try {
    const plan = await api.tableOpPreview(connId, table, op);
    statements = plan.statements;
    notes = plan.notes;
  } catch (e) {
    await confirmAction({ title: tr("tabs.failed", { title }), message: toDbError(e).message, confirmLabel: tr("common.close") });
    return;
  }

  const destructive = kind === "truncate" || kind === "drop";
  const message =
    kind === "truncate"
      ? tr("tabs.deletesEveryRowKeepsStructure", { table: label(table) })
      : kind === "drop"
        ? tr("tabs.deletesAllDataIndexesTriggers", { table: label(table) })
        : kind === "rename"
          ? tr("tabs.renamesViewsRoutinesQueriesUse", { table: label(table), newName: op.kind === "rename" ? op.newName : "" })
          : tr("tabs.createsColumnsIndexesConstraints", { newName: op.kind === "copy" ? op.newName : "", table: label(table), dataNote: kind === "copyData" ? tr("tabs.allData") : "" });
  const ok = await confirmAction({
    title,
    message: [message, ...notes].join("\n"),
    detail: statements.map((s) => `${s};`).join("\n"),
    confirmLabel: kind === "drop" ? tr("sidebar.delete") : kind === "truncate" ? tr("tabs.empty") : kind === "rename" ? tr("tabs.rename") : tr("tabs.duplicate"),
    tone: prod ? "prod" : destructive ? "danger" : "default",
    typeToConfirm: prod ? table.name : undefined,
    backup: await backupLine.catch(() => []),
  });
  if (!ok) return;

  // Unsaved edits in this table's data / designer tabs refer to what is about to change.
  const tabs = useTabs.getState();
  const affected = sameTable(connId, table);
  if (kind !== "copy" && kind !== "copyData") {
    const reason = kind === "rename" ? tr("tabs.renaming") : kind === "drop" ? tr("tabs.deletingTable") : tr("tabs.emptyingTable");
    if (!(await tabs.resolveUnsaved((t: EditingTab) => affected(t), reason))) return;
  }

  try {
    await api.tableOpRun(connId, from, table, op);
  } catch (e) {
    const err = toDbError(e);
    if (err.code === "BACKUP_NOT_RUN") return;
    await confirmAction({ title: tr("tabs.failed", { title }), message: [err.message, err.hint].filter(Boolean).join("\n"), confirmLabel: tr("common.close") });
    return;
  } finally {
    notifyHistory();
  }

  void conns.refresh(connId, table.database, table.schema ?? null);
  const after = useTabs.getState();
  const open = after.tabs.filter(affected);
  switch (op.kind) {
    case "drop":
      for (const t of open) await after.closeTab(t.id, { force: true });
      break;
    case "rename":
      await after.tableChanged(connId, table, op.newName);
      await retargetDesigners(open, op.newName);
      break;
    case "truncate":
      await after.tableChanged(connId, table);
      await reloadDesigners(open);
      break;
  }
}

function freeName(taken: Set<string>, base: string) {
  if (!taken.has(base)) return base;
  for (let i = 2; ; i++) if (!taken.has(`${base}${i}`)) return `${base}${i}`;
}

/** Designer tabs on a renamed table: point them at the new name and read it again. */
async function retargetDesigners(open: Tab[], newName: string) {
  const designers = open.filter((t) => t.kind === "design");
  if (designers.length === 0) return;
  const { reloadDesign } = await import("@/stores/design");
  for (const t of designers) {
    if (t.kind !== "design") continue;
    useTabs.getState().patchTab(t.id, { title: newName, table: { ...t.table, name: newName } });
    await reloadDesign(t.id);
  }
}

async function reloadDesigners(open: Tab[]) {
  const designers = open.filter((t) => t.kind === "design");
  if (designers.length === 0) return;
  const { reloadDesign } = await import("@/stores/design");
  for (const t of designers) await reloadDesign(t.id);
}
