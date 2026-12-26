import { writeText } from "@/lib/clipboard";
import { Fingerprint, ShieldAlert, X } from "lucide-react";
import { useEffect, useRef } from "react";
import { create } from "zustand";

import { Button } from "@/components/ui/button";
import { HOLD_DIALOG_MS, useClickHold } from "@/hooks/useClickHold";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import type { ChangedHostKey, DbError, UnknownHostKey } from "@/lib/types";
import { useConnections } from "@/stores/connections";
import { useUi } from "@/stores/ui";

import { tildePath } from "./formBits";
import { tr, trx } from "@/i18n";

type Current =
  | { mode: "unknown"; key: UnknownHostKey; resolve: (trust: boolean) => void }
  | { mode: "changed"; key: ChangedHostKey; message: string; hint?: string; resolve: (trust: boolean) => void };

const useHostKey = create<{ current: Current | null }>(() => ({ current: null }));

export const HOST_KEY_UNKNOWN = "SSH_HOST_KEY_UNKNOWN";
export const HOST_KEY_CHANGED = "SSH_HOST_KEY_CHANGED";

function hostLabel(host: string, port: number) {
  return port === 22 ? host : `${host}:${port}`;
}

/**
 * First connection to an SSH server: shows the fingerprint and asks. Resolves `true` when
 * the user trusts it (the caller then sends the token to the backend and retries).
 */
export function confirmHostKey(key: UnknownHostKey): Promise<boolean> {
  return new Promise((resolve) => {
    useHostKey.getState().current?.resolve(false);
    useHostKey.setState({ current: { mode: "unknown", key, resolve } });
  });
}

/** The key differs from the recorded one: a warning only, there is no way to accept it here. */
export function showHostKeyChanged(err: DbError): Promise<void> {
  const key = err.data as unknown as ChangedHostKey | undefined;
  if (!key?.fingerprint) return Promise.resolve();
  return new Promise((resolve) => {
    useHostKey.getState().current?.resolve(false);
    useHostKey.setState({
      current: { mode: "changed", key, message: err.message, hint: err.hint, resolve: () => resolve() },
    });
  });
}

/** Upper bound on fingerprint prompts for one connect (one per hop; guards against a loop). */
export const MAX_HOST_KEY_PROMPTS = 8;

/**
 * Handles the host key errors of a connect / test: asks for an unknown key (and records it
 * through `trust`), warns about a changed one (`onChanged`, else a modal). Returns `true`
 * when the caller should retry.
 */
export async function handleHostKeyError(
  err: DbError,
  trust: (token: string) => Promise<void>,
  onChanged?: (err: DbError) => void,
): Promise<boolean> {
  if (err.code === HOST_KEY_UNKNOWN && err.data) {
    const key = err.data as unknown as UnknownHostKey;
    if (!(await confirmHostKey(key))) return false;
    await trust(key.token);
    return true;
  }
  if (err.code === HOST_KEY_CHANGED) {
    if (onChanged) onChanged(err);
    else await showHostKeyChanged(err);
  }
  return false;
}

/** The connection error is a changed / revoked SSH host key. */
export function isHostKeyChanged(err: DbError | undefined | null): boolean {
  return err?.code === HOST_KEY_CHANGED && !!(err.data as { fingerprint?: string } | undefined)?.fingerprint;
}

/**
 * What changed, why that matters and what to do. There is deliberately no way to accept the
 * new key here: the old entry has to be removed on purpose (settings › 已信任的主机).
 */
function HostKeyChangedBody({ keyInfo, connName }: { keyInfo: ChangedHostKey; connName?: string }) {
  const host = hostLabel(keyInfo.host, keyInfo.port);
  const appFile = keyInfo.appFile ?? !keyInfo.file.includes("/.ssh/");
  return (
    <div className="flex flex-col gap-3 text-[12.5px] leading-relaxed">
      <p className="text-foreground/85">
        {connName ? (
          <>
            {trx("conn.whenConnecting", { connName: <span className="font-medium text-foreground">{connName}</span> })}</>
        ) : null}
        {trx("conn.sshServer", { host: <span className="font-medium text-foreground">{host}</span>, problem: keyInfo.revoked
          ? tr("conn.presentedHostKeyMarkedRevoked")
          : tr("conn.presentedHostKeyDoesntMatch") })}
      </p>
      <div className="grid grid-cols-[76px_1fr] gap-x-3 gap-y-1.5 rounded-md border border-destructive/40 bg-destructive/[0.06] px-3 py-2.5 text-xs">
        <span className="text-muted-foreground">{tr("conn.host")}</span>
        <span className="selectable font-mono break-all">{host}</span>
        {!keyInfo.revoked && (
          <>
            <span className="text-muted-foreground">{tr("conn.keyRecord")}</span>
            <span className="selectable font-mono break-all">
              {keyInfo.keyType} {keyInfo.recordedFingerprint}
            </span>
          </>
        )}
        <span className="text-muted-foreground">{keyInfo.revoked ? tr("conn.revoked") : tr("conn.presentedNow")}</span>
        <span className="selectable font-mono break-all text-destructive">
          {keyInfo.keyType} {keyInfo.fingerprint}
        </span>
        <span className="text-muted-foreground">{tr("conn.recorded")}</span>
        <span className="selectable font-mono break-all">
          {tildePath(keyInfo.file)}:{keyInfo.line}
        </span>
      </div>
      <div>
        <div className="font-medium">{tr("conn.possibleCauses")}</div>
        <ul className="mt-0.5 list-disc pl-5 text-foreground/80">
          {keyInfo.revoked ? (
            <li>{tr("conn.administratorRevokedKeyLeakedRetired")}</li>
          ) : (
            <>
              <li>{tr("conn.serverWasReinstalledAdministratorRep")}</li>
              <li>
                {tr("conn.someoneInterceptingConnectionBetween")}<span className="font-medium text-destructive">{tr("conn.manMiddleAttack")}</span>
                {tr("conn.connectingCouldLeakPasswordsData")}</li>
            </>
          )}
        </ul>
      </div>
      <div>
        <div className="font-medium">{tr("conn.whatDo")}</div>
        <ol className="mt-0.5 list-decimal pl-5 text-foreground/80">
          <li>{tr("conn.firstContactServersAdministratorChec")}</li>
          <li>
            {tr("conn.onceConfirmedDeleteOldRecord")}{appFile ? (
              <>{tr("conn.deleteEntrySettingsTrustedHosts", { host })}</>
            ) : (
              <>
                {trx("conn.recordDBClientDoesntChange", { file: tildePath(keyInfo.file), code: <code className="selectable rounded bg-muted px-1 font-mono text-[11.5px]">
                  ssh-keygen -R {keyInfo.port === 22 ? keyInfo.host : `'[${keyInfo.host}]:${keyInfo.port}'`}
                </code> })}</>
            )}
          </li>
          <li>{tr("conn.ifCantCheckDontConnect")}</li>
        </ol>
      </div>
    </div>
  );
}

/** Main-area warning card for a connection refused because of its SSH host key. */
export function HostKeyAlert() {
  const alert = useUi((s) => s.hostKeyAlert);
  // Hidden (not dismissed) while settings shows the entry; deleting it there dismisses it.
  const settingsOpen = useUi((s) => s.settings !== null);
  const cfg = useConnections((s) => (alert ? s.configs.find((c) => c.id === alert.connId) : undefined));
  const close = () => useUi.getState().setHostKeyAlert(null);
  useEffect(() => {
    if (!alert) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !document.querySelector('[role="dialog"]')) close();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [alert]);
  if (!alert || settingsOpen) return null;
  const keyInfo = alert.error.data as unknown as ChangedHostKey;
  return (
    <div className="absolute inset-0 z-20 flex items-start justify-center overflow-auto bg-background/80 p-6 backdrop-blur-[2px]">
      <div
        role="alertdialog"
        aria-labelledby="hostkey-title"
        className="relative w-full max-w-[600px] rounded-xl border-2 border-destructive/60 bg-popover p-5 shadow-popover"
      >
        <button
          onClick={close}
          title={tr("conn.closeEsc")}
          className="absolute top-3 right-3 flex size-6 items-center justify-center rounded text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <X className="size-4" />
        </button>
        <div id="hostkey-title" className="mb-3 flex items-center gap-2 text-[15px] font-semibold text-destructive">
          <ShieldAlert className="size-5" />
          {keyInfo.revoked ? tr("conn.sshHostKeyRevoked") : tr("conn.sshHostKeyChanged")}
        </div>
        <HostKeyChangedBody keyInfo={keyInfo} connName={cfg?.name} />
        <div className="mt-4 flex items-center justify-end gap-2">
          <Button variant="ghost" onClick={() => void writeText(keyInfo.fingerprint).catch(() => {})}>
            {tr("conn.copyCurrentKey")}</Button>
          <Button
            variant="secondary"
            onClick={() => useUi.getState().openSettings("hosts")}
          >
            {tr("conn.openTrustedHosts")}</Button>
          <Button onClick={close}>{tr("tabs.got")}</Button>
        </div>
      </div>
    </div>
  );
}

export function HostKeyHost() {
  const current = useHostKey((s) => s.current);
  const cancelRef = useRef<HTMLButtonElement>(null);
  // A connection through a jump host asks once per host, the second where the first was.
  const trustHold = useClickHold(current, HOLD_DIALOG_MS);
  const finish = (trust: boolean) => {
    current?.resolve(trust);
    useHostKey.setState({ current: null });
  };

  useEffect(() => {
    if (current) requestAnimationFrame(() => cancelRef.current?.focus());
  }, [current]);

  return (
    <Dialog open={!!current} onOpenChange={(o) => !o && finish(false)}>
      {current?.mode === "unknown" && (
        <DialogContent
          className="max-w-[530px]"
          hideClose
          onOpenAutoFocus={(e) => e.preventDefault()}
          // It can open within milliseconds of a click: the second click of a double-click
          // must not dismiss it unseen. Buttons or Esc only.
          onInteractOutside={(e) => e.preventDefault()}
        >
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <Fingerprint className="size-4 text-primary" />
              {tr("conn.confirmSSHHostKey")}</DialogTitle>
            <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
              {trx("conn.firstConnectionKnownHostsHas", { host: <span className="font-medium text-foreground">{hostLabel(current.key.host, current.key.port)}</span> })}</DialogDescription>
          </DialogHeader>
          <div className="mx-5 mb-3 grid grid-cols-[72px_1fr] gap-x-3 gap-y-1.5 rounded-md border border-border bg-muted px-3 py-2.5 text-xs">
            <span className="text-muted-foreground">{tr("conn.keyType")}</span>
            <span className="selectable font-mono">{current.key.keyType}</span>
            <span className="text-muted-foreground">{tr("conn.fingerprint")}</span>
            <span className="selectable font-mono break-all text-foreground">{current.key.fingerprint}</span>
          </div>
          {current.key.otherKnownTypes.length > 0 && (
            <p className="mx-5 mb-3 text-xs text-warning">
              {tr("conn.noteOtherKeyTypesHost", { otherKnownTypes: current.key.otherKnownTypes.join(tr("common.listSep")) })}</p>
          )}
          <p className="mx-5 mb-4 text-[11.5px] leading-relaxed text-muted-foreground">
            {trx("conn.onceTrustedRecordedDBClients", { appKnownHosts: <span className="selectable font-mono break-all">{tildePath(current.key.appKnownHosts)}</span> })}</p>
          <DialogFooter>
            <Button ref={cancelRef} variant="secondary" onClick={() => finish(false)}>
              {tr("tabs.cancel")}</Button>
            <Button hold={trustHold} onClick={() => finish(true)}>{tr("conn.trustConnect")}</Button>
          </DialogFooter>
        </DialogContent>
      )}
      {current?.mode === "changed" && (
        <DialogContent
          className="max-w-[560px] border-destructive/50"
          hideClose
          onOpenAutoFocus={(e) => e.preventDefault()}
          onInteractOutside={(e) => e.preventDefault()}
        >
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2 text-destructive">
              <ShieldAlert className="size-4" />
              {current.key.revoked ? tr("conn.sshHostKeyRevoked") : tr("conn.sshHostKeyChanged")}
            </DialogTitle>
            <DialogDescription className="sr-only">{current.message}</DialogDescription>
          </DialogHeader>
          <div className="mx-5 mb-4">
            <HostKeyChangedBody keyInfo={current.key} />
          </div>
          <DialogFooter>
            <Button ref={cancelRef} variant="secondary" onClick={() => finish(false)}>
              {tr("tabs.got")}</Button>
          </DialogFooter>
        </DialogContent>
      )}
    </Dialog>
  );
}
