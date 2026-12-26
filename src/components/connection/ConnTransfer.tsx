// 导出连接 / 导入连接 (.dbconn). The file format and the encryption are in the backend
// (src-tauri/src/store/connfile.rs); this is the choosing, the passphrase and the preview.
import { AlertTriangle, Check, FileLock2, FileText, Loader2, Lock, Spline, Waypoints } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Hint, Segmented, Toggle, tildePath } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api, toDbError } from "@/lib/api";
import { KIND_INFO } from "@/lib/colors";
import {
  CONN_FILE_CODES,
  CONN_FILE_FILTERS,
  connTarget,
  defaultChoices,
  defaultExportName,
  exportGroups,
  exportedAtText,
  finalName,
  groupState,
  importCounts,
  PASSPHRASE_MIN,
  passphraseProblem,
  passphraseProblemKind,
  reportLines,
  toggleGroup,
  type CheckState,
} from "@/lib/connfile";
import { transferApi } from "@/lib/transfer";
import type { ConnExportSummary, Environment, ImportChoice, ImportPreview, ImportPreviewItem, ImportReport } from "@/lib/types";
import { basename, cn } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { confirmDropSessions, useConnections } from "@/stores/connections";
import { useUi } from "@/stores/ui";
import { tr, trx } from "@/i18n";

export default function ConnTransfer() {
  return (
    <>
      <ExportDialog />
      <ImportDialog />
    </>
  );
}

const fileName = basename;

// ---- Export -------------------------------------------------------------------------------

function ExportDialog() {
  const open = useUi((s) => s.connExport);
  const close = () => useUi.getState().closeConnExport();
  return (
    <Dialog open={!!open} onOpenChange={(o) => !o && close()}>
      {open && <ExportBody preselect={open.preselect} onClose={close} />}
    </Dialog>
  );
}

function Checkbox({ state, onChange, label }: { state: CheckState; onChange: () => void; label?: string }) {
  const ref = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (ref.current) ref.current.indeterminate = state === "some";
  }, [state]);
  return (
    <input
      ref={ref}
      type="checkbox"
      aria-label={label}
      className="accent-primary"
      checked={state === "all"}
      onChange={onChange}
    />
  );
}

function EnvBadge({ env }: { env: Environment }) {
  if (env === "prod")
    return <span className="rounded-[3px] bg-prod px-1 text-[9.5px] leading-[14px] font-semibold text-white">PROD</span>;
  if (env === "test")
    return (
      <span className="rounded-[3px] border border-warning/60 px-1 text-[9.5px] leading-[12px] font-semibold text-warning">
        TEST
      </span>
    );
  return null;
}

function ExportBody({ preselect, onClose }: { preselect: string[] | null; onClose: () => void }) {
  const configs = useConnections((s) => s.configs);
  const appInfo = useConnections((s) => s.appInfo);
  const groups = useMemo(() => exportGroups(configs), [configs]);
  const [selected, setSelected] = useState<Set<string>>(
    () => new Set(preselect ?? configs.map((c) => c.id)),
  );
  const [withPasswords, setWithPasswords] = useState(true);
  const [withVirtual, setWithVirtual] = useState(true);
  const [withNotes, setWithNotes] = useState(true);
  const [pass1, setPass1] = useState("");
  const [pass2, setPass2] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<ConnExportSummary | null>(null);

  const problem = withPasswords ? passphraseProblem(pass1, pass2) : null;
  const problemKind = withPasswords ? passphraseProblemKind(pass1, pass2) : null;
  const chosen = configs.filter((c) => selected.has(c.id));
  const port = (kind: string) => appInfo?.drivers.find((d) => d.kind === kind)?.defaultPort ?? null;

  const submit = async () => {
    if (chosen.length === 0 || problem) return;
    setError(null);
    const single = chosen.length === 1 ? chosen[0].name : null;
    const path = await saveDialog({
      title: tr("conn.exportConnections"),
      defaultPath: defaultExportName(appInfo?.name ?? "DBCubby", single),
      filters: CONN_FILE_FILTERS,
    });
    if (!path) return;
    setBusy(true);
    try {
      const summary = await api.connExport(
        chosen.map((c) => c.id),
        withPasswords ? pass1 : null,
        path,
        withVirtual,
        withNotes,
      );
      setPass1("");
      setPass2("");
      setDone(summary);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  if (done) {
    return (
      <DialogContent className="max-w-[480px]">
        <DialogHeader>
          <DialogTitle>{tr("conn.exported")}</DialogTitle>
          <DialogDescription>{tr("conn.openFileAnotherMacFile")}</DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-2 px-5 pb-4 text-[13px]">
          <div className="flex items-start gap-2 rounded-md bg-success/10 px-3 py-2 text-success">
            <Check className="mt-0.5 size-4 shrink-0" />
            <div className="min-w-0">
              <div>
                {tr("conn.connections", { connections: done.connections, passwordsPassphrases: done.encrypted ? tr("conn.passwordsPassphrases", { secrets: done.secrets }) : tr("conn.noPasswords"), hostKeys: done.hostKeys > 0 && tr("conn.sshHostKeys", { hostKeys: done.hostKeys }), virtualRelations: done.virtualRelations > 0 && tr("conn.virtualRelations", { virtualRelations: done.virtualRelations }), notes: !!done.notes && tr("conn.databaseNotes", { notes: done.notes }) })}
              </div>
              <div className="selectable mt-0.5 font-mono text-xs break-all text-foreground/80">{tildePath(done.path)}</div>
            </div>
          </div>
          {done.encrypted ? (
            <Hint>{tr("conn.fileEncryptedImportingAsksPassphrase")}</Hint>
          ) : (
            <Hint tone="warning">{tr("conn.fileIsntEncryptedAnyoneWho")}</Hint>
          )}
        </div>
        <DialogFooter>
          <Button variant="secondary" onClick={() => void transferApi.revealInFinder(done.path).catch(() => {})}>
            {tr("conn.showFinder")}</Button>
          <Button onClick={onClose}>{tr("tabs.done")}</Button>
        </DialogFooter>
      </DialogContent>
    );
  }

  return (
    <DialogContent className="max-w-[580px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{tr("conn.exportConnections")}</DialogTitle>
        <DialogDescription>
          {tr("conn.savedDbconnFileImportAnother")}
          {/* 1.15.0: notes/<id>.display.json and novice.json stay on this Mac. */}
          <span className="mt-0.5 block" data-testid="export-novice-note">{tr("conn.exportNoviceNotIncluded")}</span>
        </DialogDescription>
      </DialogHeader>
      <div className="flex flex-col gap-3 px-5 pb-4 text-[13px]">
        <div className="flex flex-col gap-1.5">
          <div className="flex items-center gap-3 text-xs">
            <span className="text-muted-foreground">
              {tr("conn.connectionsSelected", { chosenCount: chosen.length, configsCount: configs.length })}</span>
            <span className="flex-1" />
            <button type="button" className="text-primary hover:underline" onClick={() => setSelected(new Set(configs.map((c) => c.id)))}>
              {tr("conn.selectAll")}</button>
            <button type="button" className="text-primary hover:underline" onClick={() => setSelected(new Set())}>
              {tr("conn.selectNone")}</button>
          </div>
          <div className="max-h-[264px] min-h-[96px] overflow-auto rounded-md border border-border bg-input py-1" role="group" aria-label={tr("conn.connectionsExport")}>
            {configs.length === 0 && (
              <div className="flex h-20 items-center justify-center text-xs text-muted-foreground">{tr("conn.noSavedConnectionsYet")}</div>
            )}
            {groups.map((g) => (
              <div key={g.key}>
                <label className="flex h-6 items-center gap-2 px-2 text-xs font-medium text-muted-foreground hover:bg-hover">
                  <Checkbox
                    state={groupState(g.ids, selected)}
                    onChange={() => setSelected(toggleGroup(g.ids, selected))}
                    label={tr("conn.nameEnvironment", { name: g.name })}
                  />
                  {g.name}
                  <span className="font-normal tabular-nums opacity-70">{g.ids.length}</span>
                </label>
                {g.ids.map((id) => {
                  const cfg = configs.find((c) => c.id === id)!;
                  return (
                    <label key={id} className="flex h-6 items-center gap-2 pr-2 pl-6 hover:bg-hover">
                      <input
                        type="checkbox"
                        className="accent-primary"
                        checked={selected.has(id)}
                        onChange={(e) => {
                          const next = new Set(selected);
                          if (e.target.checked) next.add(id);
                          else next.delete(id);
                          setSelected(next);
                        }}
                      />
                      <DbIcon kind={cfg.kind} className="size-3.5" />
                      <span className="shrink-0 truncate text-[12.5px]" style={{ maxWidth: "45%" }}>
                        {cfg.name}
                      </span>
                      <span className="min-w-0 flex-1 truncate font-mono text-[11px] text-muted-foreground" title={connTarget(cfg, port(cfg.kind))}>
                        {tildePath(connTarget(cfg, port(cfg.kind)))}
                      </span>
                      {cfg.ssh?.enabled && <Waypoints className="size-3 shrink-0 text-muted-foreground" aria-label={tr("conn.throughSSHTunnel")} />}
                    </label>
                  );
                })}
              </div>
            ))}
          </div>
        </div>

        <label className="flex items-center gap-2">
          <Toggle checked={withPasswords} onChange={setWithPasswords} />
          {tr("conn.includePasswords")}<span className="text-xs text-muted-foreground">{tr("conn.databasePasswordsSSHPasswordsPrivate")}</span>
        </label>

        {withPasswords ? (
          <div className="flex flex-col gap-2 rounded-md border border-border px-3 py-2.5">
            <div className="grid grid-cols-2 gap-2">
              <Input
                type="password"
                autoFocus
                value={pass1}
                onChange={(e) => setPass1(e.target.value)}
                placeholder={tr("conn.exportPassphraseLeastCharacters", { PASSPHRASE_MIN })}
                aria-label={tr("conn.exportPassphrase")}
              />
              <Input
                type="password"
                value={pass2}
                onChange={(e) => setPass2(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && void submit()}
                placeholder={tr("conn.enterAgain")}
                aria-label={tr("conn.enterPassphraseAgain")}
              />
            </div>
            {problem && (pass1 || pass2) ? (
              <Hint tone={pass2 && problemKind !== "short" ? "danger" : "muted"}>{problem}</Hint>
            ) : (
              <Hint>
                {tr("conn.wholeFileEncryptedPassphraseImportin")}</Hint>
            )}
            <Hint>{tr("conn.onlySavedPasswordsExportedOnes")}</Hint>
          </div>
        ) : (
          <Hint tone="warning">
            {tr("conn.fileIsntEncryptedHasNo")}</Hint>
        )}
        <label className="flex items-center gap-2">
          <Toggle checked={withVirtual} onChange={setWithVirtual} />
          {tr("conn.includeVirtualRelations")}<span className="text-xs text-muted-foreground">{tr("conn.relationsNotesAddedHandER")}</span>
        </label>
        <label className="flex items-center gap-2">
          <Toggle checked={withNotes} onChange={setWithNotes} />
          {tr("conn.includeDatabaseNotes")}<span className="text-xs text-muted-foreground">{tr("conn.tableColumnNotesTermsExample")}</span>
        </label>
        <Hint>{tr("conn.privateKeysCertificatesSQLiteDatabas")}</Hint>
        {error && <span className="selectable text-xs text-destructive">{error}</span>}
      </div>
      <DialogFooter>
        <Button variant="ghost" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={() => void submit()} disabled={busy || chosen.length === 0 || !!problem}>
          {busy && <Loader2 className="animate-spin" />}
          {busy ? tr("conn.encrypting") : chosen.length === 1 ? tr("conn.export1Connection") : tr("conn.exportChosencount", { chosenCount: chosen.length })}
        </Button>
      </DialogFooter>
    </DialogContent>
  );
}

// ---- Import -------------------------------------------------------------------------------

type ImportStep =
  | { step: "opening" }
  | { step: "passphrase"; error: { message: string; hint?: string } | null; busy: boolean }
  | { step: "preview"; preview: ImportPreview; applying: boolean; error: string | null }
  | { step: "done"; report: ImportReport }
  | { step: "failed"; message: string; hint?: string };

function ImportDialog() {
  const open = useUi((s) => s.connImport);
  const close = () => useUi.getState().closeConnImport();
  return (
    <Dialog open={!!open} onOpenChange={(o) => !o && close()}>
      {open && <ImportBody key={open.key} path={open.path} onClose={close} />}
    </Dialog>
  );
}

function ImportBody({ path, onClose }: { path: string; onClose: () => void }) {
  const [state, setState] = useState<ImportStep>({ step: "opening" });
  const [passphrase, setPassphrase] = useState("");
  const [choices, setChoices] = useState<Record<number, ImportChoice>>({});
  // The file read but not imported: let the backend drop it when the dialog goes away.
  const pendingToken = useRef<string | null>(null);
  useEffect(
    () => () => {
      if (pendingToken.current) void api.connImportCancel(pendingToken.current).catch(() => {});
    },
    [],
  );

  const openFile = async (pass: string | null) => {
    try {
      const preview = await api.connImportOpen(path, pass);
      setPassphrase("");
      pendingToken.current = preview.token;
      setChoices(defaultChoices(preview.items));
      setState({ step: "preview", preview, applying: false, error: null });
    } catch (e) {
      const err = toDbError(e);
      if (err.code === CONN_FILE_CODES.needPassphrase) setState({ step: "passphrase", error: null, busy: false });
      else if (err.code === CONN_FILE_CODES.badPassphrase)
        setState({ step: "passphrase", error: { message: err.message, hint: err.hint }, busy: false });
      else setState({ step: "failed", message: err.message, hint: err.hint });
    }
  };
  useEffect(() => {
    void openFile(null);
  }, [path]);

  if (state.step === "opening") {
    return (
      <DialogContent className="max-w-[420px]" aria-describedby={undefined}>
        <DialogHeader>
          <DialogTitle>{tr("conn.importConnections")}</DialogTitle>
        </DialogHeader>
        <div className="flex items-center gap-2 px-5 pb-5 text-[13px] text-muted-foreground">
          <Loader2 className="size-4 animate-spin" />
          {tr("conn.reading", { path: fileName(path) })}</div>
      </DialogContent>
    );
  }

  if (state.step === "failed") {
    return (
      <DialogContent className="max-w-[460px]">
        <DialogHeader>
          <DialogTitle>{tr("conn.cantImport")}</DialogTitle>
          <DialogDescription className="font-mono break-all">{fileName(path)}</DialogDescription>
        </DialogHeader>
        <div className="px-5 pb-4">
          <div className="selectable flex items-start gap-2 rounded-md bg-destructive/10 px-3 py-2 text-[13px] text-destructive">
            <AlertTriangle className="mt-0.5 size-4 shrink-0" />
            <span className="min-w-0">{state.message}</span>
          </div>
          <p className="mt-2 text-xs text-muted-foreground">{state.hint ?? tr("conn.nothingWasImported")}</p>
        </div>
        <DialogFooter>
          <Button onClick={onClose}>{tr("common.close")}</Button>
        </DialogFooter>
      </DialogContent>
    );
  }

  if (state.step === "passphrase") {
    const submit = async () => {
      if (!passphrase || state.busy) return;
      setState({ step: "passphrase", error: null, busy: true });
      await openFile(passphrase);
    };
    return (
      <DialogContent className="max-w-[440px]">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-1.5">
            <Lock className="size-4 text-muted-foreground" />
            {tr("conn.enterExportPassphrase")}</DialogTitle>
          <DialogDescription>
            {trx("conn.encryptedEnterPassphraseSetWhen", { path: <span className="font-mono">{fileName(path)}</span> })}</DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-2 px-5 pb-4">
          <Input
            type="password"
            autoFocus
            value={passphrase}
            onChange={(e) => setPassphrase(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && void submit()}
            placeholder={tr("conn.passphrase")}
            aria-label={tr("conn.exportPassphrase")}
            aria-invalid={!!state.error}
          />
          {state.error ? (
            <>
              <Hint tone="danger">{state.error.message}</Hint>
              {state.error.hint && <span className="pl-[18px] text-xs text-muted-foreground">{state.error.hint}</span>}
            </>
          ) : (
            <Hint>{tr("conn.passphraseOnlyUsedDecryptFile")}</Hint>
          )}
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={onClose}>
            {tr("tabs.cancel")}</Button>
          <Button onClick={() => void submit()} disabled={!passphrase || state.busy}>
            {state.busy && <Loader2 className="animate-spin" />}
            {state.busy ? tr("conn.decrypting") : tr("sidebar.open")}
          </Button>
        </DialogFooter>
      </DialogContent>
    );
  }

  if (state.step === "done") return <ImportDone report={state.report} onClose={onClose} />;

  const { preview } = state;
  // What needs a look first: new connections and real conflicts; unchanged copies of local ones last.
  const rows = [...preview.items].sort((x, y) => Number(!!x.conflict?.identical) - Number(!!y.conflict?.identical));
  const counts = importCounts(preview.items, choices);
  const conflicts = preview.items.filter((i) => i.conflict);
  const setAll = (choice: ImportChoice) =>
    setChoices(Object.fromEntries(conflicts.map((i) => [i.index, choice])));

  const apply = async () => {
    // Overwriting a connection that is open drops its sessions: ask as for any other change.
    const conn = useConnections.getState();
    const replaced = conflicts
      .filter((i) => choices[i.index] === "overwrite")
      .map((i) => i.conflict!.existingId)
      .filter((id) => conn.status[id]?.state === "connected");
    for (const id of replaced) if (!(await confirmDropSessions(id, tr("conn.importOverwriteConnection")))) return;
    setState({ ...state, applying: true, error: null });
    try {
      const report = await api.connImportApply(
        preview.token,
        Object.entries(choices).map(([index, choice]) => ({ index: Number(index), choice })),
      );
      pendingToken.current = null;
      for (const id of replaced) await conn.disconnect(id, { force: true });
      await useConnections.getState().reloadConfigs();
      setState({ step: "done", report });
    } catch (e) {
      setState({ ...state, applying: false, error: toDbError(e).message });
    }
  };

  return (
    <DialogContent className="max-w-[640px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{tr("conn.importConnections")}</DialogTitle>
        <DialogDescription className="flex flex-wrap items-center gap-x-1.5">
          {preview.encrypted ? <FileLock2 className="size-3.5" /> : <FileText className="size-3.5" />}
          <span className="font-mono">{fileName(path)}</span>
          <span>·</span>
          <span>{preview.encrypted ? tr("conn.encrypted") : tr("conn.notEncrypted")}</span>
          {preview.exportedAt && (
            <>
              <span>·</span>
              <span>{tr("conn.exportedExportedat", { exportedAt: exportedAtText(preview.exportedAt) })}</span>
            </>
          )}
          {preview.exportedBy && (
            <>
              <span>·</span>
              <span>{preview.exportedBy}</span>
            </>
          )}
        </DialogDescription>
      </DialogHeader>
      <div className="flex flex-col gap-2.5 px-5 pb-4 text-[13px]">
        {conflicts.length > 1 && (
          <div className="flex items-center gap-2 text-xs">
            <span className="text-muted-foreground">{tr("conn.connectionsHaveSameNameDuplicate", { conflictsCount: conflicts.length })}</span>
            <Segmented
              small
              value={conflicts.every((i) => choices[i.index] === choices[conflicts[0].index]) ? (choices[conflicts[0].index] ?? "skip") : ("" as ImportChoice)}
              onChange={setAll}
              options={CHOICE_OPTIONS}
            />
          </div>
        )}
        <div className="max-h-[300px] overflow-auto rounded-md border border-border bg-input" role="list" aria-label={tr("conn.connectionsFile")}>
          {rows.map((item) => (
            <PreviewRow
              key={item.index}
              item={item}
              choice={choices[item.index]}
              onChoice={(c) => setChoices({ ...choices, [item.index]: c })}
            />
          ))}
        </div>
        {!preview.encrypted && <Hint>{tr("conn.fileIsn")}</Hint>}
        {preview.hostKeys > 0 && <Hint>{tr("conn.fileHasSSHHostKeys", { hostKeys: preview.hostKeys })}</Hint>}
        {state.error && <Hint tone="danger">{tr("conn.errorNothing", { error: state.error })}</Hint>}
      </div>
      <DialogFooter className="justify-between">
        <span className="text-xs text-muted-foreground">
          {[
            counts.add && tr("conn.new", { add: counts.add }),
            counts.overwrite && tr("conn.overwritten", { overwrite: counts.overwrite }),
            counts.keepBoth && tr("conn.keptCopies", { keepBoth: counts.keepBoth }),
            counts.skip && tr("conn.skipped", { skip: counts.skip }),
          ]
            .filter(Boolean)
            .join(" · ")}
        </span>
        <div className="flex gap-2">
          <Button variant="ghost" onClick={onClose}>
            {tr("tabs.cancel")}</Button>
          <Button onClick={() => void apply()} disabled={state.applying || counts.total === 0}>
            {state.applying && <Loader2 className="animate-spin" />}
            {counts.total === 0 ? tr("conn.nothingImport") : tr("conn.importTotal", { total: counts.total })}
          </Button>
        </div>
      </DialogFooter>
    </DialogContent>
  );
}

const CHOICE_OPTIONS: { value: ImportChoice; label: string; title: string }[] = [
  { value: "skip", get label() { return tr("conn.skip"); }, get title() { return tr("conn.keepOneMacDontImport"); } },
  { value: "overwrite", get label() { return tr("conn.overwrite"); }, get title() { return tr("conn.replaceOneMacFilesSettings"); } },
  { value: "keepBoth", get label() { return tr("conn.keepBoth"); }, get title() { return tr("conn.importAnotherConnection"); } },
];

function conflictText(item: ImportPreviewItem): string {
  const c = item.conflict!;
  if (c.identical) return c.sameId ? tr("conn.connectionAlreadyMacSameSettings") : tr("conn.sameSettings", { existingName: c.existingName });
  return c.sameId
    ? c.existingName === item.name
      ? tr("conn.connectionAlreadyMacDifferentSetting")
      : tr("conn.connectionAlreadyMac", { existingName: c.existingName })
    : tr("conn.connectionNameAlreadyMac");
}

function PreviewRow({
  item,
  choice,
  onChoice,
}: {
  item: ImportPreviewItem;
  choice: ImportChoice | undefined;
  onChoice: (c: ImportChoice) => void;
}) {
  const skipped = item.conflict && (choice ?? "skip") === "skip";
  const name = finalName(item, choice);
  return (
    <div role="listitem" className="flex flex-col gap-1 border-b border-border px-2.5 py-1.5 last:border-b-0">
      <div className={cn("flex items-center gap-2", skipped && "opacity-55")}>
        <DbIcon kind={item.kind} className="size-3.5" />
        <span className="shrink-0 truncate font-medium" style={{ maxWidth: "40%" }} title={KIND_INFO[item.kind].name}>
          {name}
        </span>
        <EnvBadge env={item.environment} />
        <span className="min-w-0 flex-1 truncate font-mono text-[11px] text-muted-foreground" title={item.target}>
          {item.target}
        </span>
        {item.viaSsh && (
          <span className="flex shrink-0 items-center text-muted-foreground" title={tr("conn.throughSsh", { viaSsh: item.viaSsh })}>
            <Waypoints className="size-3" />
          </span>
        )}
        {item.secrets > 0 && (
          <span className="shrink-0 text-[11px] text-muted-foreground" title={tr("conn.fileHasConnectionsPasswordsPassphras")}>
            <Lock className="mr-0.5 inline size-3 align-[-2px]" />
            {item.secrets}
          </span>
        )}
        {item.virtualRelations > 0 && (
          <span className="shrink-0 text-[11px] text-muted-foreground" title={tr("conn.fileHasConnectionsVirtualRelations")}>
            <Spline className="mr-0.5 inline size-3 align-[-2px]" />
            {item.virtualRelations}
          </span>
        )}
      </div>
      {item.conflict && (
        <div className="flex items-center gap-2 pl-5.5 text-xs">
          <span className="min-w-0 flex-1 truncate text-warning">{conflictText(item)}</span>
          {choice === "keepBoth" && name !== item.name && (
            <span className="shrink-0 text-muted-foreground">{tr("conn.imported", { name })}</span>
          )}
          <Segmented small value={choice ?? "skip"} onChange={onChoice} options={CHOICE_OPTIONS} />
        </div>
      )}
      {!skipped &&
        item.missing.map((m) => (
          <div key={`${m.what}${m.path}`} className="flex items-start gap-1 pl-5.5 text-xs text-warning">
            <AlertTriangle className="mt-px size-3 shrink-0" />
            <span className="min-w-0 break-all">
              {trx("conn.doesntExistMac", { what: m.what, display: <span className="font-mono">{m.display}</span> })}
            </span>
          </div>
        ))}
    </div>
  );
}

function ImportDone({ report, onClose }: { report: ImportReport; onClose: () => void }) {
  const lines = reportLines(report);
  return (
    <DialogContent className="max-w-[500px]">
      <DialogHeader>
        <DialogTitle>{tr("conn.importComplete")}</DialogTitle>
        <DialogDescription>{tr("conn.connectionsWereAddedListLeft")}</DialogDescription>
      </DialogHeader>
      <div className="flex flex-col gap-2 px-5 pb-4 text-[13px]">
        <div className="flex items-start gap-2 rounded-md bg-success/10 px-3 py-2 text-success">
          <Check className="mt-0.5 size-4 shrink-0" />
          <div className="selectable flex min-w-0 flex-col gap-0.5">
            {lines.length ? lines.map((l) => <span key={l}>{l}</span>) : <span>{tr("conn.noConnectionsWereImported")}</span>}
          </div>
        </div>
        {report.incomplete?.map((l) => (
          <Hint key={l} tone="warning">
            {l}
          </Hint>
        ))}
        {report.notesError && <Hint tone="warning">{tr("conn.connectionsWereImportedButTheir", { notesError: report.notesError })}</Hint>}
        {report.withMissingFiles.length > 0 && (
          <Hint tone="warning">
            {tr("conn.filesUsePrivateKeysCertificates", { withMissingFiles: report.withMissingFiles.join(tr("common.listSep")) })}</Hint>
        )}
        {report.hostKeysConflicting.length > 0 && (
          <Hint tone="warning">
            {tr("conn.macTrustsDifferentKeyThese", { hostKeysConflicting: report.hostKeysConflicting.join(tr("common.listSep")) })}</Hint>
        )}
      </div>
      <DialogFooter>
        <Button onClick={onClose}>{tr("tabs.done")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}
