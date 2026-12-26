// Database dump to a .sql file: structure, data or both; all tables or some.
import { Database, Loader2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { Hint, Row, Segmented, Toggle } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api } from "@/lib/api";
import { type DumpContent, fileStamp, safeFileName, transferApi } from "@/lib/transfer";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { type DumpTarget, useTransfers } from "@/stores/transfers";
import { tr } from "@/i18n";

export function DumpDialog() {
  const target = useTransfers((s) => s.dumpTarget);
  const close = () => useTransfers.getState().openDump(null);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target && <DumpBody key={JSON.stringify(target)} target={target} onClose={close} />}
    </Dialog>
  );
}

const COVERED: Record<string, string> = {
  get mysql() { return tr("transfer.tablesSHOWCREATETABLEData"); },
  get postgres() { return tr("transfer.tablesColumnsTypesDefaultsAuto"); },
  get sqlite() { return tr("transfer.everyObjectSqliteMasterTables"); },
};

function DumpBody({ target, onClose }: { target: DumpTarget; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === target.connId));
  const kind = cfg?.kind ?? "sqlite";
  const [content, setContent] = useState<DumpContent>("both");
  const [all, setAll] = useState(true);
  const [tables, setTables] = useState<string[] | null>(null);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [filter, setFilter] = useState("");
  const [dropExisting, setDropExisting] = useState(false);
  const [rowsPerInsert, setRowsPerInsert] = useState(100);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    api.listTables(target.connId, target.database, target.schema).then(
      (list) => {
        const names = list.filter((t) => t.kind === "table").map((t) => t.name);
        setTables(names);
        setChecked(new Set(names));
      },
      (e) => setError((e as { message?: string }).message ?? String(e)),
    );
  }, [target]);
  const shown = useMemo(
    () => (tables ?? []).filter((t) => t.toLowerCase().includes(filter.trim().toLowerCase())),
    [tables, filter],
  );
  const where = target.schema && kind === "postgres" ? `${target.database} · schema ${target.schema}` : target.database;
  // PostgreSQL dumps one schema (the menu item of a schema says "Dump Schema…" too).
  const title = tr(kind === "postgres" ? "transfer.dumpSchema" : "transfer.dumpDatabase");

  const submit = async () => {
    const name = kind === "postgres" && target.schema && target.schema !== "public" ? `${target.database}-${target.schema}` : target.database;
    const path = await saveDialog({
      title,
      defaultPath: `${safeFileName(name)}-${fileStamp()}.sql`,
      filters: [{ name: "SQL", extensions: ["sql"] }],
    });
    if (!path) return;
    const request = {
      database: target.database,
      schema: kind === "postgres" ? (target.schema ?? "public") : null,
      tables: all ? null : [...checked],
      content,
      path,
      dropExisting,
      rowsPerInsert,
    };
    void useTransfers
      .getState()
      .start({ kind: "dump", title: tr("transfer.dump", { where }), connId: target.connId, path }, () =>
        transferApi.dumpStart(target.connId, request),
      );
    onClose();
  };

  return (
    <DialogContent className="max-w-[560px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{title}</DialogTitle>
        <DialogDescription>
          {tr("transfer.sqlFileImportRunSQL", { name: cfg?.name, where })}</DialogDescription>
      </DialogHeader>
      <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-3 px-5 pb-4 text-[13px]">
        <Row label={tr("transfer.content")}>
          <Segmented
            value={content}
            onChange={setContent}
            options={[
              { value: "both", label: tr("transfer.structureData") },
              { value: "structure", label: tr("transfer.structureOnly") },
              { value: "data", label: tr("transfer.dataOnly") },
            ]}
          />
        </Row>
        <Row label={tr("transfer.scope")} top>
          <div className="flex flex-col gap-1.5">
            <Segmented
              value={all ? "all" : "some"}
              onChange={(v) => setAll(v === "all")}
              options={[
                { value: "all", label: kind === "postgres" ? tr("transfer.wholeSchema") : tr("transfer.wholeDatabase") },
                { value: "some", label: tr("transfer.selectedTables") },
              ]}
            />
            {all ? (
              <span className="text-xs text-muted-foreground">
                {tables ? tr("transfer.tables", { tablesCount: tables.length }) : tr("transfer.readingTables")}
                {content !== "data" && tr("transfer.plusViewsFunctionsTriggersMore")}
              </span>
            ) : (
              <>
                <div className="flex items-center gap-2">
                  <Input value={filter} onChange={(e) => setFilter(e.target.value)} placeholder={tr("transfer.filterTableNames")} className="h-6 text-xs" />
                  <button type="button" className="shrink-0 text-xs text-primary hover:underline" onClick={() => setChecked(new Set(tables ?? []))}>
                    {tr("conn.selectAll")}</button>
                  <button type="button" className="shrink-0 text-xs text-primary hover:underline" onClick={() => setChecked(new Set())}>
                    {tr("conn.selectNone")}</button>
                </div>
                <div className="h-32 overflow-auto rounded-md border border-border bg-input py-1">
                  {tables === null ? (
                    <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
                      <Loader2 className="mr-1.5 size-3.5 animate-spin" />
                      {tr("transfer.readingTables")}</div>
                  ) : (
                    shown.map((t) => (
                      <label key={t} className="flex h-6 items-center gap-2 px-2 text-[12.5px] hover:bg-hover">
                        <input
                          type="checkbox"
                          className="accent-primary"
                          checked={checked.has(t)}
                          onChange={(e) => {
                            const next = new Set(checked);
                            if (e.target.checked) next.add(t);
                            else next.delete(t);
                            setChecked(next);
                          }}
                        />
                        <span className="truncate font-mono text-[12px]">{t}</span>
                      </label>
                    ))
                  )}
                </div>
                <span className="text-xs text-muted-foreground">
                  {tr("transfer.tablesSelectedViewsStoredProcedures", { size: checked.size })}</span>
              </>
            )}
          </div>
        </Row>
        {content !== "data" && (
          <Row label={tr("design.options")}>
            <label className="flex items-center gap-2">
              <Toggle checked={dropExisting} onChange={setDropExisting} />
              {tr("transfer.dropIFEXISTSBeforeEach")}</label>
          </Row>
        )}
        {content !== "structure" && (
          <Row label={tr("transfer.eachINSERTHas")}>
            <div className="flex items-center gap-2">
              <Input
                type="number"
                min={1}
                max={10000}
                value={rowsPerInsert}
                onChange={(e) => setRowsPerInsert(Math.max(1, Math.min(10000, Number(e.target.value) || 1)))}
                className="h-6 w-20 text-right text-xs tabular-nums"
              />
              <span className="text-xs text-muted-foreground">{tr("transfer.rowsTablesOrderedForeignKeys")}</span>
            </div>
          </Row>
        )}
        <Row label={tr("transfer.objectsExported")} top>
          <Hint>{COVERED[kind] ?? ""}</Hint>
        </Row>
        <Row label="">
          <Hint tone="warning">
            {tr("transfer.doesntReplaceFineMigratingBacking", { tool: kind === "postgres" ? "pg_dump" : kind === "mysql" ? "mysqldump" : "sqlite3 .dump" })}</Hint>
        </Row>
        {error && (
          <Row label="">
            <span className="text-xs text-destructive">{error}</span>
          </Row>
        )}
      </div>
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button disabled={!all && checked.size === 0} onClick={() => void submit()}>
          <Database />
          {tr("transfer.dumpMenu")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}
