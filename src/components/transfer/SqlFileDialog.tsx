// Runs a .sql file statement by statement (DELIMITER aware), in the background.
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FileCode2, FolderOpen, Play } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { askEncoding } from "@/components/transfer/encodingQuestion";
import { ENCODINGS } from "@/components/transfer/encodings";
import { Hint, Row, Segmented } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmProdWrite } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { ProdBadge } from "@/components/ui/toolbar";
import { seenOf } from "@/lib/place";
import { transferApi } from "@/lib/transfer";
import { basename } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { type SqlFileTarget, useTransfers } from "@/stores/transfers";
import { tr } from "@/i18n";

export function SqlFileDialog() {
  const target = useTransfers((s) => s.sqlFileTarget);
  const close = () => useTransfers.getState().openSqlFile(null);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target && <SqlFileBody key={JSON.stringify(target)} target={target} onClose={close} />}
    </Dialog>
  );
}

async function pickSqlFile(): Promise<string | null> {
  const p = await openDialog({
    title: tr("transfer.runSQLFile"),
    multiple: false,
    directory: false,
    filters: [
      { name: "SQL", extensions: ["sql", "txt"] },
      { name: tr("conn.allFiles"), extensions: ["*"] },
    ],
  });
  return typeof p === "string" ? p : null;
}

function SqlFileBody({ target, onClose }: { target: SqlFileTarget; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === target.connId));
  const databases = useConnections((s) => s.databases[target.connId]);
  const kind = cfg?.kind ?? "sqlite";
  const [path, setPath] = useState<string | null>(target.file ?? null);
  const [database, setDatabase] = useState(target.database ?? cfg?.database ?? databases?.[0] ?? "");
  const [onError, setOnError] = useState<"ask" | "skip">(target.onError ?? "ask");
  // "" = automatic: the whole file is read before the first statement runs.
  const [encoding, setEncoding] = useState("");

  const choose = async () => {
    const p = await pickSqlFile();
    if (!p) return false;
    setPath(p);
    setEncoding("");
    return true;
  };

  // The file first: the dialog opens with the system picker; cancelling it closes the dialog.
  // Once only (StrictMode runs mount effects twice in development).
  const asked = useRef(false);
  useEffect(() => {
    if (asked.current || target.file) return;
    asked.current = true;
    void choose().then((ok) => !ok && onClose());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const run = async () => {
    if (!path) return;
    const db = kind === "sqlite" ? null : database || null;
    const where = [cfg?.name, db].filter(Boolean).join(" · ");
    if (!(await confirmProdWrite(cfg?.environment === "prod", tr("transfer.run", { where, path: basename(path) }), path))) return;
    const start = (encoding: string | null) =>
      void useTransfers.getState().start(
        { kind: "sqlFile", title: tr("transfer.runPath", { path: basename(path) }), connId: target.connId, path },
        () => transferApi.sqlFileStart(target.connId, seenOf(target.from, kind === "sqlite" || !!db), db, { path, encoding, skipErrors: onError === "skip" }),
        (d) =>
          askEncoding(
            d,
            basename(path),
            () => start("gb18030"),
            () => useTransfers.getState().openSqlFile({ ...target, database: database || null, file: path, onError }),
          ),
      );
    start(encoding || null);
    onClose();
  };

  if (!path) return null;
  return (
    <DialogContent className="max-w-[520px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{tr("transfer.runSQLFile")}</DialogTitle>
        <DialogDescription>{tr("transfer.runsFilesStatementsOneOne")}</DialogDescription>
      </DialogHeader>
      <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-3 px-5 pb-4 text-[13px]">
        <Row label={tr("transfer.file")}>
          <div className="flex min-w-0 items-center gap-2">
            <FileCode2 className="size-4 shrink-0 text-muted-foreground" />
            <span className="min-w-0 truncate font-mono text-xs" title={path}>
              {basename(path)}
            </span>
            <Button variant="ghost" size="sm" className="ml-auto" onClick={() => void choose()}>
              <FolderOpen />
              {tr("transfer.change")}</Button>
          </div>
        </Row>
        <Row label={tr("common.connection")}>
          <span className="flex items-center gap-2">
            {cfg?.name}
            {cfg?.environment === "prod" && (
              <ProdBadge />
            )}
          </span>
        </Row>
        {kind !== "sqlite" && (
          <Row label={tr("tabs.database")}>
            <select
              value={database}
              onChange={(e) => setDatabase(e.target.value)}
              className="h-7 w-64 rounded-md border border-input-border bg-input px-2 text-[13px]"
            >
              {!database && <option value="">{tr("transfer.connectionsDefaultDatabase")}</option>}
              {(databases ?? (database ? [database] : [])).map((d) => (
                <option key={d} value={d}>
                  {d}
                </option>
              ))}
            </select>
          </Row>
        )}
        <Row label={tr("transfer.encoding")}>
          <select
            value={encoding}
            onChange={(e) => setEncoding(e.target.value)}
            className="h-7 w-64 rounded-md border border-input-border bg-input px-2 text-[13px]"
          >
            <option value="">{tr("transfer.encodingAuto")}</option>
            {ENCODINGS.map((e) => (
              <option key={e.value} value={e.value}>
                {e.label}
              </option>
            ))}
          </select>
        </Row>
        <Row label={tr("transfer.onErrorLabel")}>
          <Segmented
            value={onError}
            onChange={setOnError}
            options={[
              { value: "ask", label: tr("transfer.askSkipAbort") },
              { value: "skip", label: tr("transfer.skipFailedStatements") },
            ]}
          />
        </Row>
        <Row label="">
          <Hint>
            {tr("transfer.eachStatementCommitsOwnAuto")}</Hint>
        </Row>
      </div>
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={() => void run()}>
          <Play className="fill-current" />
          {tr("common.run")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}
