// Redis key export and import (loaded the first time one of them opens).
//
// The file is JSON Lines: a header line, then one key per line with its type, remaining time
// to live and value (readable JSON) or DUMP payload (base64). See src-tauri/src/transfer/redis.rs.
import { seenOf } from "@/lib/place";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FileInput, FolderOpen, Loader2 } from "lucide-react";
import { useState } from "react";

import { Hint, Notice, Row, Segmented } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { toDbError } from "@/lib/api";
import { bytesText } from "@/lib/redis";
import { fileStamp, safeFileName, transferApi } from "@/lib/transfer";
import type { RedisDumpMode, RedisFileInfo } from "@/lib/types";
import { basename, formatBytes, formatCount } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { type RedisExportTarget, type RedisImportTarget, useTransfers } from "@/stores/transfers";
import { locale, tr } from "@/i18n";

// The last choices, for the next time (this run of the app only).
const last = { mode: "json" as RedisDumpMode, conflict: "skip" as "skip" | "replace" };

const MODES: { value: RedisDumpMode; label: string; title: string }[] = [
  { value: "json", get label() { return tr("redis.jsonReadable"); }, get title() { return tr("redis.typeTTLValueWrittenJSON"); } },
  { value: "dump", get label() { return tr("redis.dumpExact"); }, get title() { return tr("redis.savedDUMPFastestMostExact"); } },
];

function connLabel(connId: string, db: number) {
  const cfg = useConnections.getState().getConfig(connId);
  const cluster = cfg?.redis?.mode === "cluster";
  return { name: cfg?.name ?? "", where: cluster ? tr("redis.cluster", { name: cfg?.name }) : `${cfg?.name} · db${db}`, prod: cfg?.environment === "prod" };
}

function refreshTree(connId: string, db: number) {
  const c = useConnections.getState();
  void c.refresh(connId, `db${db}`);
  void c.refreshRedisCounts(connId);
}

// ---- Export ------------------------------------------------------------------------------

export function RedisExportDialog() {
  const target = useTransfers((s) => s.redisExportTarget);
  const close = () => useTransfers.getState().openRedisExport(null);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target && <ExportBody key={JSON.stringify(target)} target={target} onClose={close} />}
    </Dialog>
  );
}

function ExportBody({ target, onClose }: { target: RedisExportTarget; onClose: () => void }) {
  const hasKeys = target.keys.length > 0;
  const [scope, setScope] = useState<"keys" | "pattern">(hasKeys ? "keys" : "pattern");
  const [pattern, setPattern] = useState(target.pattern ?? "*");
  const [mode, setMode] = useState<RedisDumpMode>(last.mode);
  const { name, where } = connLabel(target.connId, target.db);
  const shown = target.keys.slice(0, 3).map((k) => bytesText(k));

  const submit = async () => {
    const what = scope === "keys" ? (target.keys.length === 1 ? bytesText(target.keys[0]) : tr("redis.keys", { keysCount: target.keys.length })) : pattern.trim() || "*";
    const base = scope === "keys" && target.keys.length === 1 ? bytesText(target.keys[0]) : `${name}-keys`;
    const path = await saveDialog({
      title: tr("redis.exportKeys"),
      defaultPath: `${safeFileName(base)}-${fileStamp()}.jsonl`,
      filters: [{ name: tr("redis.redisExportJSONLines"), extensions: ["jsonl"] }],
    });
    if (!path) return;
    last.mode = mode;
    const request = {
      db: target.db,
      keys: scope === "keys" ? target.keys : [],
      pattern: scope === "pattern" ? pattern.trim() || null : null,
      mode,
      path,
    };
    void useTransfers.getState().start(
      { kind: "export", title: tr("redis.export", { what, format: mode === "json" ? "JSON" : "DUMP" }), connId: target.connId, path, keys: true },
      () => transferApi.redisExportStart(target.connId, request),
    );
    onClose();
  };

  return (
    <DialogContent className="max-w-[540px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{tr("redis.exportKeys")}</DialogTitle>
        <DialogDescription className="truncate">{where}</DialogDescription>
      </DialogHeader>
      <form
        className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-3 px-5 pb-4 text-[13px]"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        {hasKeys && (
          <Row label={tr("transfer.scope")}>
            <Segmented
              value={scope}
              onChange={setScope}
              options={[
                { value: "keys", label: target.keys.length === 1 ? tr("redis.key") : tr("redis.selectedKeys", { keysCount: target.keys.length }) },
                { value: "pattern", label: tr("redis.matchingKeys") },
              ]}
            />
          </Row>
        )}
        {scope === "keys" ? (
          <Row label="key">
            <span className="block truncate font-mono text-xs" title={target.keys.map((k) => bytesText(k)).join("\n")}>
              {shown.join(tr("common.listSep"))}
              {target.keys.length > shown.length ? tr("redis.total", { keysCount: target.keys.length }) : ""}
            </span>
          </Row>
        ) : (
          <>
            <Row label={tr("redis.match")}>
              <Input
                autoFocus
                className="font-mono text-xs"
                value={pattern}
                placeholder="*"
                onChange={(e) => setPattern(e.target.value)}
              />
            </Row>
            <span />
            <Hint>
              {tr("redis.scanPatternAnyCharactersOne", { clusterScansEveryPrimary: useConnections.getState().getConfig(target.connId)?.redis?.mode === "cluster" ? tr("redis.clusterScansEveryPrimary") : tr("redis.database") })}</Hint>
          </>
        )}
        <Row label={tr("transfer.format")}>
          <Segmented value={mode} onChange={setMode} options={MODES} />
        </Row>
        <span />
        <Hint>
          {mode === "json"
            ? tr("redis.oneKeyPerLineType")
            : tr("redis.oneKey")}
        </Hint>
        <button type="submit" hidden />
      </form>
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={() => void submit()} disabled={scope === "pattern" && pattern.includes("\n")}>
          {tr("sidebar.export")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}

// ---- Import ------------------------------------------------------------------------------

export function RedisImportDialog() {
  const target = useTransfers((s) => s.redisImportTarget);
  const close = () => useTransfers.getState().openRedisImport(null);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target && <ImportBody key={JSON.stringify(target)} target={target} onClose={close} />}
    </Dialog>
  );
}

function ImportBody({ target, onClose }: { target: RedisImportTarget; onClose: () => void }) {
  const [path, setPath] = useState<string | null>(null);
  const [info, setInfo] = useState<RedisFileInfo | null>(null);
  const [reading, setReading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [conflict, setConflict] = useState(last.conflict);
  const { where, prod } = connLabel(target.connId, target.db);

  const choose = async () => {
    const picked = await openDialog({
      multiple: false,
      directory: false,
      title: tr("redis.chooseRedisExportFileImport"),
      filters: [
        { name: tr("redis.redisExportJSONLines"), extensions: ["jsonl", "json", "ndjson"] },
        { name: tr("conn.allFiles"), extensions: ["*"] },
      ],
    });
    if (typeof picked !== "string") return;
    setPath(picked);
    setInfo(null);
    setError(null);
    setReading(true);
    try {
      setInfo(await transferApi.redisImportInspect(picked));
    } catch (e) {
      const err = toDbError(e);
      setError(err.hint ? tr("users.messageThenHint", { message: err.message, hint: err.hint }) : err.message);
    } finally {
      setReading(false);
    }
  };

  const submit = async () => {
    if (!path || !info) return;
    if (conflict === "replace" && prod) {
      const ok = await confirmAction({
        title: tr("redis.overwriteKeysProductionDatabase"),
        message: tr("redis.anyKeysFileAlreadyExist", { keys: formatCount(info.keys) }),
        confirmLabel: tr("redis.overwriteImport"),
        tone: "prod",
      });
      if (!ok) return;
    }
    last.conflict = conflict;
    const db = target.db;
    void useTransfers.getState().start(
      { kind: "import", title: tr("redis.importKeys", { path: basename(path), keys: formatCount(info.keys) }), connId: target.connId, path, keys: true, cancelNote: tr("redis.keysAlreadyImportedStayDatabase") },
      () => transferApi.redisImportStart(target.connId, seenOf(target.from), { db, path, conflict }),
      () => refreshTree(target.connId, db),
    );
    onClose();
  };

  const exported = info?.exportedAtMs ? new Date(info.exportedAtMs).toLocaleString(locale(), { hour12: false }) : null;

  return (
    <DialogContent className="max-w-[540px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{tr("redis.importKeysTitle")}</DialogTitle>
        <DialogDescription className="truncate">{tr("redis.importInto", { where })}</DialogDescription>
      </DialogHeader>
      <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-3 px-5 pb-4 text-[13px]">
        <Row label={tr("transfer.file")}>
          <div className="flex min-w-0 items-center gap-2">
            <span className="min-w-0 flex-1 truncate font-mono text-xs" title={path ?? undefined}>
              {path ? basename(path) : <span className="text-faint-foreground">{tr("redis.noFileChosenYet")}</span>}
            </span>
            <Button type="button" variant="secondary" onClick={() => void choose()}>
              <FolderOpen />
              {tr("conn.choose")}</Button>
          </div>
        </Row>
        {(reading || info || error) && (
          <>
            <span />
            {reading ? (
              <span className="flex items-center gap-1.5 text-xs text-muted-foreground">
                <Loader2 className="size-3.5 animate-spin" />
                {tr("transfer.readingFile")}</span>
            ) : error ? (
              <Notice tone="error" text={error} />
            ) : info ? (
              <div className="flex flex-col gap-0.5 rounded-md bg-muted px-2.5 py-1.5 text-xs text-muted-foreground">
                <span>
                  {tr("redis.keysModetext", { keys: formatCount(info.keys), format: info.mode === "json" ? "JSON" : "DUMP", bytes: formatBytes(info.bytes) })}
                </span>
                {(info.source || exported) && (
                  <span className="truncate">
                    {tr("redis.from", { source: info.source ?? tr("redis.unknownWord"), db: info.db != null ? ` · db${info.db}` : "", exported: exported ? ` · ${exported}` : "" })}
                  </span>
                )}
              </div>
            ) : null}
          </>
        )}
        <Row label={tr("redis.existingKeys")}>
          <Segmented
            value={conflict}
            onChange={setConflict}
            danger="replace"
            options={[
              { value: "skip", label: tr("conn.skip"), title: tr("redis.keepCurrentValueKeyIsnt") },
              { value: "replace", label: tr("conn.overwrite"), title: tr("redis.replaceExistingKeyEntirelyFiles") },
            ]}
          />
        </Row>
        <span />
        <Hint tone={conflict === "replace" ? "warning" : "muted"}>
          {conflict === "replace"
            ? tr("redis.keysSameNameReplacedEntirely")
            : tr("redis.keysSameNameStayUnchanged")}
        </Hint>
        <span />
        <Hint>
          {tr("redis.eachKeyGetsTTLHad", { modeNote: info?.mode === "dump"
            ? tr("redis.dumpFilesOnlyImportInto")
            : tr("redis.streamConsumerGroupsConsumersPending") })}
        </Hint>
      </div>
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={() => void submit()} disabled={!info || reading} variant={conflict === "replace" && prod ? "destructive" : "default"}>
          <FileInput />
          {tr("transfer.import")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}
