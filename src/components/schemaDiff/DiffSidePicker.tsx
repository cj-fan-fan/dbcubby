// One side of a structure comparison: a live database (the shared picker), a saved structure
// snapshot, or a `.sql` file with the connection whose server runs it in a throwaway
// database (never a production one; SQLite runs in memory). The connection list's last
// options switch to a snapshot or a file; "在线库" switches back.
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FileCode2, X } from "lucide-react";

import { Button } from "@/components/ui/button";
import { isDesignable } from "@/lib/designable";
import { fileName, type Side } from "@/lib/schemaDiff";
import { formatTime, groupSnapshots, rowName, type SnapshotMeta, snapshotSide } from "@/lib/schemaSnapshot";
import type { ConnectionConfig, DbKind } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";

import { selectClass, SidePicker } from "./shared";
import { tr } from "@/i18n";

/** Runner value for SQLite: in memory, no connection. */
const MEMORY = "__memory";

/** The kind of database a side is (a file: its runner's; in memory: SQLite). */
export function sideKind(side: Side | null, configs: ConnectionConfig[], snapshots: SnapshotMeta[]): DbKind | undefined {
  if (!side) return undefined;
  if (side.snapshot) return snapshots.find((m) => m.id === side.snapshot)?.kind;
  if (side.sqlFile) return side.sqlFile.runner === null ? "sqlite" : configs.find((c) => c.id === side.sqlFile!.runner)?.kind;
  return configs.find((c) => c.id === side.connId)?.kind;
}

/** Whether the side has everything it needs to be read. */
export function sideReady(side: Side | null): boolean {
  if (!side) return false;
  if (side.snapshot) return true;
  if (side.sqlFile) return !!side.sqlFile.path && side.sqlFile.runner !== "";
  return !!side.connId && !!side.database;
}

/** The connection that should run a `.sql` file compared with `other`: the other side's when allowed. */
export function defaultRunner(other: Side | null, configs: ConnectionConfig[], snapshots: SnapshotMeta[]): string | null {
  const kind = sideKind(other, configs, snapshots);
  if (kind === "sqlite") return null;
  const usable = (id: string | undefined) => {
    const c = configs.find((x) => x.id === id);
    return c && c.environment !== "prod" && isDesignable(c.kind) && c.kind !== "sqlite" ? c.id : undefined;
  };
  const near = other?.sqlFile ? other.sqlFile.runner ?? undefined : other?.connId;
  const first = configs.find((c) => c.environment !== "prod" && c.kind !== "sqlite" && isDesignable(c.kind) && (!kind || c.kind === kind));
  return usable(near) ?? first?.id ?? (kind ? "" : null);
}

export function DiffSidePicker({
  label,
  value,
  onChange,
  other,
  snapshots,
}: {
  label: string;
  value: Side | null;
  onChange: (s: Side | null) => void;
  other: Side | null;
  snapshots: SnapshotMeta[];
}) {
  const configs = useConnections((s) => s.configs);

  const pickFile = async (runner: string | null) => {
    const path = await openDialog({ title: tr("schemaDiff.chooseSqlFile", { label }), multiple: false, directory: false, filters: [{ name: "SQL", extensions: ["sql"] }] });
    if (typeof path !== "string") return;
    onChange({ connId: "", database: fileName(path), schema: null, snapshot: null, sqlFile: { path, runner } });
  };

  const switchTo = (mode: string) => {
    if (mode === "__snapshot") {
      const near = snapshots.find((m) => m.connId === (other?.connId ?? value?.connId)) ?? snapshots[0];
      onChange(near ? snapshotSide(near) : { connId: "", database: "", schema: null, snapshot: "", sqlFile: null });
    } else if (mode === "__file") {
      void pickFile(defaultRunner(other, configs, snapshots));
    } else {
      onChange(null);
    }
  };

  if (value?.snapshot !== undefined && value?.snapshot !== null) {
    const groups = groupSnapshots(snapshots, (id, f) => configs.find((c) => c.id === id)?.name ?? f);
    return (
      <div className="flex min-w-0 items-center gap-1.5">
        <span className="shrink-0 text-xs font-medium text-muted-foreground">{label}</span>
        <select
          className={cn(selectClass, "w-[300px]")}
          value={value.snapshot}
          aria-label={tr("schemaDiff.snapshot", { label })}
          onChange={(e) => {
            if (e.target.value === "__live") return onChange(null);
            const m = snapshots.find((x) => x.id === e.target.value);
            if (m) onChange(snapshotSide(m));
          }}
        >
          <option value="">{snapshots.length ? tr("schemaDiff.chooseSnapshot") : tr("schemaDiff.noSchemaSnapshotsYet")}</option>
          {groups.map((g) => (
            <optgroup key={g.key} label={`${g.connName} · ${g.place}`}>
              {g.items.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.name && rowName(m) === m.name ? tr("schemaDiff.nameWithCreatedAt", { name: m.name, createdAt: formatTime(m.createdAt) }) : rowName(m)}
                  {m.auto ? tr("schemaDiff.auto") : ""}
                </option>
              ))}
            </optgroup>
          ))}
          <option value="__live">{tr("schemaDiff.useLiveDatabase")}</option>
        </select>
        <span className="rounded bg-primary/10 px-1.5 py-px text-[10.5px] font-medium text-primary">{tr("schemaDiff.snapshotLabel")}</span>
      </div>
    );
  }

  if (value?.sqlFile) {
    const f = value.sqlFile;
    const runnerValue = f.runner === null ? MEMORY : f.runner;
    // Only runners of the other side's kind: another kind could not be compared anyway.
    const want = sideKind(other, configs, snapshots);
    const servers = configs.filter((c) => isDesignable(c.kind) && c.kind !== "sqlite" && (!want || c.kind === want || c.id === f.runner));
    const memory = !want || want === "sqlite" || f.runner === null;
    return (
      <div className="flex min-w-0 items-center gap-1.5">
        <span className="shrink-0 text-xs font-medium text-muted-foreground">{label}</span>
        <Button variant="secondary" size="sm" className="h-7 max-w-[170px] justify-start font-normal" title={f.path} onClick={() => void pickFile(f.runner)}>
          <FileCode2 />
          <span className="truncate">{fileName(f.path)}</span>
        </Button>
        <select
          className={cn(selectClass, "w-[150px]", f.runner === "" && "border-warning")}
          value={runnerValue}
          aria-label={tr("schemaDiff.connectionUsedRunFile", { label })}
          title={tr("schemaDiff.createsTemporaryDatabaseConnectionsS")}
          onChange={(e) => onChange({ ...value, sqlFile: { ...f, runner: e.target.value === MEMORY ? null : e.target.value } })}
        >
          <option value="" disabled>
            {tr("schemaDiff.connectionRun")}</option>
          {memory && <option value={MEMORY}>{tr("schemaDiff.sQLiteMemory")}</option>}
          {servers.map((c) => (
            <option key={c.id} value={c.id} disabled={c.environment === "prod"}>
              {c.environment === "prod" ? tr("schemaDiff.productionCantUsed", { name: c.name }) : tr("schemaDiff.on", { name: c.name })}
            </option>
          ))}
        </select>
        <Button variant="ghost" size="icon-sm" title={tr("schemaDiff.useLive")} aria-label={tr("schemaDiff.labelUse", { label })} onClick={() => onChange(null)}>
          <X />
        </Button>
      </div>
    );
  }

  return (
    <SidePicker
      label={label}
      value={value}
      onChange={onChange}
      extra={[
        { value: "__snapshot", label: tr("schemaDiff.schemaSnapshot") },
        { value: "__file", label: tr("schemaDiff.sqlFile") },
      ]}
      onExtra={switchTo}
    />
  );
}
