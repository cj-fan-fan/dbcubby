// Dialogs of the users page: the statements to run (passwords as ***; production asks for the
// database name), the per-statement / per-node result, what dropping a user or role does, a
// new user / role, and the generated password shown once.
import { writeSecret, writeText } from "@/lib/clipboard";
import { AlertTriangle, Check, CircleAlert, CircleCheck, CircleDashed, Copy, FileCode2, KeyRound, Trash2, Undo2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { create } from "zustand";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { ProdBadge } from "@/components/ui/toolbar";
import { toDbError } from "@/lib/api";
import type { DbKind } from "@/lib/types";
import { WINDOWS } from "@/lib/platform";
import type { DropCheck, PlanView, PrincipalKey, StepResult } from "@/lib/users";
import { changeCountText, keyId } from "@/lib/users";
import { cn } from "@/lib/utils";
import { tr, trx } from "@/i18n";

type Pending<T, R> = (T & { resolve: (r: R) => void }) | null;

function useCopy(write = (text: string) => writeText(text).catch(() => navigator.clipboard?.writeText(text))) {
  const [copied, setCopied] = useState(false);
  const [copyError, setCopyError] = useState<string | null>(null);
  const copy = (text: string) =>
    void write(text).then(
      () => {
        setCopyError(null);
        setCopied(true);
        window.setTimeout(() => setCopied(false), 1500);
      },
      (e) => setCopyError(toDbError(e).message),
    );
  return { copied, copy, copyError };
}

function Notes({ notes, warnings }: { notes: string[]; warnings: string[] }) {
  if (!notes.length && !warnings.length) return null;
  const all = [...notes.map((text) => ({ text, warn: false })), ...warnings.map((text) => ({ text, warn: true }))];
  return (
    <div className="space-y-1">
      {all.map(({ text: n, warn }, i) => (
        <div key={i} className={cn("flex gap-1.5 rounded-md px-2.5 py-1.5 text-[12px] leading-snug", warn ? "bg-warning/12" : "bg-muted")}>
          <CircleAlert className="mt-px size-3.5 shrink-0 text-warning" />
          <span>{n}</span>
        </div>
      ))}
    </div>
  );
}

// ---- Plan ---------------------------------------------------------------------------------

interface PlanRequest {
  plan: PlanView;
  connName: string;
  prod: boolean;
  /** Production: this must be typed to run. */
  typeToConfirm: string | null;
  typeLabel: string;
  /** 预览 SQL: no run button. */
  previewOnly: boolean;
  /** The changes, then lines that only explain them (`note`), which aren't counted. */
  summary: { text: string; drop: boolean; note?: boolean }[];
  /** Ticks (a bulk tick is one per cell); shown next to the change count when they differ. */
  edits: number;
  /** Statements the user may add, unticked by default (with why they are offered). */
  optional?: { text: string; note: string }[];
  /** Told which optional statements were ticked, just before resolving `true`. */
  onOptional?: (picked: number[]) => void;
}

const usePlan = create<{ current: Pending<PlanRequest, boolean> }>(() => ({ current: null }));

/** The statements of the pending changes; resolves `true` when the user runs them. */
export function showPlan(req: PlanRequest): Promise<boolean> {
  return new Promise((resolve) => {
    usePlan.getState().current?.resolve(false);
    usePlan.setState({ current: { ...req, resolve } });
  });
}

function PlanHost() {
  const current = usePlan((s) => s.current);
  const [typed, setTyped] = useState("");
  const [picked, setPicked] = useState<number[]>([]);
  const { copied, copy } = useCopy();
  const cancelRef = useRef<HTMLButtonElement>(null);
  const typedRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    setTyped("");
    setPicked([]);
    if (current) requestAnimationFrame(() => (current.typeToConfirm && !current.previewOnly ? typedRef : cancelRef).current?.focus());
  }, [current]);
  if (!current) return null;
  const { plan, prod } = current;
  const finish = (ok: boolean) => {
    if (ok) current.onOptional?.(picked);
    current.resolve(ok);
    usePlan.setState({ current: null });
  };
  const blocked = plan.errors.length > 0 || plan.statements.length === 0 || (!!current.typeToConfirm && typed !== current.typeToConfirm);
  const script = plan.statements.map((s) => s.text).join("\n");
  const risky = plan.dangerous || prod;
  return (
    <Dialog open onOpenChange={(o) => !o && finish(false)}>
      <DialogContent className="flex max-h-[84vh] max-w-[800px] flex-col" hideClose onOpenAutoFocus={(e) => e.preventDefault()} onInteractOutside={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            {risky && !current.previewOnly ? <AlertTriangle className="size-4 text-destructive" /> : <FileCode2 className="size-4 text-muted-foreground" />}
            {current.previewOnly ? tr("palette.previewSQL") : tr("users.applyUserPrivilegeChanges")}
            {prod && <ProdBadge />}
          </DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
            {tr("users.statementsPasswordsShowArentWritten", { connName: current.connName, summaryCount: changeCountText(current.summary.filter((c) => !c.note).length, current.edits), statementsCount: plan.statements.length })}</DialogDescription>
        </DialogHeader>
        <div className="mx-5 mb-2 space-y-2">
          {plan.errors.map((e, i) => (
            <div key={i} className="flex gap-1.5 rounded-md border border-destructive/40 bg-destructive/8 px-2.5 py-1.5 text-[12px] text-destructive">
              <AlertTriangle className="mt-px size-3.5 shrink-0" />
              <span>{e}</span>
            </div>
          ))}
          <Notes notes={plan.notes} warnings={plan.warnings} />
          <ul className="flex max-h-24 flex-wrap gap-1 overflow-auto text-[11.5px]">
            {current.summary.map((c, i) => (
              <li key={i} className={cn("rounded-md border px-1.5 py-px", c.drop ? "border-destructive/40 bg-destructive/8 text-destructive" : "border-border text-muted-foreground")}>
                {c.text}
              </li>
            ))}
          </ul>
        </div>
        <div className="selectable mx-5 mb-3 min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted font-mono text-[11.5px] leading-[18px]">
          {plan.statements.length === 0 && <div className="px-2.5 py-2 font-sans text-muted-foreground">{tr("users.noStatementsRun")}</div>}
          {plan.statements.map((s, i) => (
            <div key={i} className={cn("flex gap-2 border-b border-border/60 px-2.5 py-1 last:border-b-0", s.danger && "bg-destructive/8")}>
              <span className="w-5 shrink-0 text-right text-faint-foreground select-none">{i + 1}</span>
              <div className="min-w-0 flex-1">
                <div className={cn("break-all whitespace-pre-wrap", s.danger && "text-destructive")}>{s.text}</div>
                {(s.danger || s.database) && (
                  <div className="mt-0.5 flex flex-wrap gap-1.5 font-sans text-[10.5px]">
                    {s.danger && (
                      <span className="inline-flex items-center gap-1 rounded-[3px] bg-destructive/15 px-1 text-destructive">
                        <AlertTriangle className="size-3" />
                        {s.danger}
                      </span>
                    )}
                    {s.database && <span className="rounded-[3px] bg-muted-foreground/12 px-1 text-muted-foreground">{tr("users.runsDatabase", { database: s.database })}</span>}
                  </div>
                )}
              </div>
            </div>
          ))}
        </div>
        {!!current.optional?.length && (
          <div className="mx-5 mb-3 flex max-h-40 flex-col gap-1 overflow-auto rounded-md border border-border px-2.5 py-1.5 text-[12px]">
            <div className="text-[11.5px] text-muted-foreground">{tr("users.optionalStatementsOffDefaultChecked")}</div>
            {current.optional.map((o, i) => (
              <label key={i} className="flex items-start gap-2">
                <input
                  type="checkbox"
                  className="mt-0.5 accent-primary"
                  checked={picked.includes(i)}
                  disabled={current.previewOnly}
                  onChange={(e) => setPicked(e.target.checked ? [...picked, i] : picked.filter((x) => x !== i))}
                />
                <span className="min-w-0">
                  <span className="block font-mono text-[11.5px] break-all">{o.text}</span>
                  <span className={cn("block text-[11px]", picked.includes(i) ? "text-muted-foreground" : "text-warning")}>{o.note}</span>
                </span>
              </label>
            ))}
          </div>
        )}
        {current.typeToConfirm && !current.previewOnly && (
          <form
            className="mx-5 mb-3 flex flex-col gap-1.5"
            onSubmit={(e) => {
              e.preventDefault();
              if (!blocked) finish(true);
            }}
          >
            <label className="text-xs text-destructive">
              {trx("users.productionTypeConfirm", { typeLabel: current.typeLabel, typeToConfirm: <span className="selectable font-mono font-medium">{current.typeToConfirm}</span> })}</label>
            <Input ref={typedRef} value={typed} spellCheck={false} autoComplete="off" className="font-mono text-xs" onChange={(e) => setTyped(e.target.value)} />
          </form>
        )}
        <DialogFooter>
          <Button variant="ghost" className="mr-auto" onClick={() => copy(script)} disabled={!script}>
            {copied ? <Check className="text-success" /> : <Copy />}
            {copied ? tr("tabs.copied") : tr("common.copy")}
          </Button>
          <Button ref={cancelRef} variant="secondary" onClick={() => finish(false)}>
            {current.previewOnly ? tr("common.close") : tr("tabs.cancel")}
          </Button>
          {!current.previewOnly && (
            <Button variant={risky ? "destructive" : "default"} disabled={blocked} onClick={() => finish(true)}>
              {tr("common.run")}</Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// ---- Result -----------------------------------------------------------------------------------

interface ResultRequest {
  title: string;
  message: string;
  ok: boolean;
  steps: StepResult[];
}

const useResult = create<{ current: Pending<ResultRequest, void> }>(() => ({ current: null }));

export function showResult(req: ResultRequest): Promise<void> {
  return new Promise((resolve) => {
    useResult.getState().current?.resolve();
    useResult.setState({ current: { ...req, resolve } });
  });
}

const STATUS = {
  done: { icon: CircleCheck, get label() { return tr("users.done"); }, cls: "text-success" },
  rolledBack: { icon: Undo2, get label() { return tr("layout.rolledBack"); }, cls: "text-muted-foreground" },
  failed: { icon: AlertTriangle, get label() { return tr("users.failed"); }, cls: "text-destructive" },
  notRun: { icon: CircleDashed, get label() { return tr("conn.notRun"); }, cls: "text-faint-foreground" },
} as const;

function ResultHost() {
  const current = useResult((s) => s.current);
  const { copied, copy } = useCopy();
  if (!current) return null;
  const finish = () => {
    current.resolve();
    useResult.setState({ current: null });
  };
  const notRun = current.steps.filter((s) => s.status !== "done");
  return (
    <Dialog open onOpenChange={(o) => !o && finish()}>
      <DialogContent className="flex max-h-[82vh] max-w-[800px] flex-col" hideClose>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            {current.ok ? <CircleCheck className="size-4 text-success" /> : <AlertTriangle className="size-4 text-destructive" />}
            {current.title}
          </DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed whitespace-pre-line text-foreground/80">{current.message}</DialogDescription>
        </DialogHeader>
        <div className="selectable mx-5 mb-3 min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted font-mono text-[11.5px] leading-[18px]">
          {current.steps.map((s, i) => {
            const st = STATUS[s.status];
            return (
              <div key={i} className="border-b border-border/60 px-2.5 py-1 last:border-b-0">
                <div className="flex gap-2">
                  <span className={cn("flex w-14 shrink-0 items-center gap-1 font-sans text-[10.5px]", st.cls)}>
                    <st.icon className="size-3" />
                    {st.label}
                  </span>
                  {(s.node || s.database) && <span className="w-36 shrink-0 truncate font-sans text-[11px] text-muted-foreground">{s.node ?? s.database}</span>}
                  <span className={cn("min-w-0 flex-1 break-all whitespace-pre-wrap", s.status === "notRun" && "text-muted-foreground")}>{s.text}</span>
                  <span className="shrink-0 font-sans text-[10.5px] text-faint-foreground">{s.status === "done" || s.status === "failed" ? `${s.elapsedMs.toFixed(0)} ms` : ""}</span>
                </div>
                {s.error && (
                  <div className="mt-0.5 ml-16 font-sans text-[12px]">
                    <div className="text-destructive">{s.error.message}</div>
                    {s.error.hint && <div className="text-muted-foreground">{s.error.hint}</div>}
                  </div>
                )}
              </div>
            );
          })}
        </div>
        <DialogFooter>
          {!current.ok && notRun.length > 0 && (
            <Button variant="ghost" className="mr-auto" onClick={() => copy(notRun.map((s) => s.text).join("\n"))}>
              {copied ? <Check className="text-success" /> : <Copy />}
              {copied ? tr("tabs.copied") : tr("users.copyStatementsDidntRun")}
            </Button>
          )}
          <Button onClick={finish} autoFocus>
            {tr("common.close")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// ---- Drop ---------------------------------------------------------------------------------

export interface DropChoice {
  reassignTo: string | null;
  dropOwned: boolean;
}

interface DropRequest {
  kind: DbKind;
  target: PrincipalKey;
  word: string;
  check: DropCheck;
  /** Roles the objects can go to (PostgreSQL). */
  heirs: string[];
  currentUser: string | null;
}

const useDrop = create<{ current: Pending<DropRequest, DropChoice | null> }>(() => ({ current: null }));

/** What dropping does; resolves the choice (PostgreSQL: who gets the objects), `null` = cancel. */
export function showDrop(req: DropRequest): Promise<DropChoice | null> {
  return new Promise((resolve) => {
    useDrop.getState().current?.resolve(null);
    useDrop.setState({ current: { ...req, resolve } });
  });
}

function DropHost() {
  const current = useDrop((s) => s.current);
  const [reassign, setReassign] = useState(true);
  const [heir, setHeir] = useState("");
  const [dropOwned, setDropOwned] = useState(true);
  const cancelRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (!current) return;
    setReassign(current.check.ownsObjects);
    setHeir(current.currentUser && current.heirs.includes(current.currentUser) ? current.currentUser : (current.heirs[0] ?? ""));
    setDropOwned(current.kind === "postgres");
    requestAnimationFrame(() => cancelRef.current?.focus());
  }, [current]);
  if (!current) return null;
  const finish = (r: DropChoice | null) => {
    current.resolve(r);
    useDrop.setState({ current: null });
  };
  const pg = current.kind === "postgres";
  const blocked = current.check.isCurrent || (pg && current.check.ownsObjects && !dropOwned && !(reassign && heir));
  return (
    <Dialog open onOpenChange={(o) => !o && finish(null)}>
      <DialogContent className="max-w-[560px]" hideClose onOpenAutoFocus={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Trash2 className="size-4 text-destructive" />
            {tr("users.delete", { space: /^[A-Za-z]/.test(current.word) ? " " : "", word: current.word, target: keyId(current.target) })}
          </DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">{tr("users.cantUndoneConfirmingAddsPending")}</DialogDescription>
        </DialogHeader>
        <div className="mx-5 mb-3 space-y-2 text-[12.5px]">
          {current.check.isCurrent && (
            <div className="rounded-md border border-destructive/40 bg-destructive/8 px-2.5 py-1.5 text-destructive">{tr("users.accountCurrentConnectionUsesCant")}</div>
          )}
          <ul className="list-disc space-y-1 pl-5">
            {current.check.facts.map((f, i) => (
              <li key={i}>{f}</li>
            ))}
            {current.check.sessions > 0 && <li className="text-warning">{tr("users.sessionsConnectedAccountNowDeleting", { sessions: current.check.sessions })}</li>}
          </ul>
          {current.check.notices.map((n, i) => (
            <div key={i} className="rounded-md bg-warning/10 px-2.5 py-1.5 text-warning">
              {tr("users.messageThenHint", { message: n.message, hint: n.hint })}
            </div>
          ))}
          {pg && (
            <div className="space-y-1.5 rounded-md border border-border px-2.5 py-2">
              <label className="flex items-center gap-2">
                <input type="checkbox" checked={reassign} onChange={(e) => setReassign(e.target.checked)} />
                {tr("users.firstHandObjectsOwns")}<select className="h-6 rounded border border-input-border bg-input px-1 text-[12px]" value={heir} disabled={!reassign} onChange={(e) => setHeir(e.target.value)}>
                  {current.heirs.map((h) => (
                    <option key={h} value={h}>
                      {h}
                    </option>
                  ))}
                </select>
                <span className="text-muted-foreground">{tr("users.reassignOWNED")}</span>
              </label>
              <label className="flex items-start gap-2">
                <input type="checkbox" className="mt-0.5" checked={dropOwned} onChange={(e) => setDropOwned(e.target.checked)} />
                <span>
                  {tr("users.thenRevokeAllPrivilegesDrop")}{current.check.ownedDatabases.length > 0 && <span className="block text-muted-foreground">{tr("users.runsOnceEachTheseDatabases", { ownedDatabases: current.check.ownedDatabases.join(tr("common.listSep")) })}</span>}
                </span>
              </label>
              {current.check.ownsObjects && !dropOwned && !(reassign && heir) && (
                <div className="text-destructive">{tr("users.stillOwnsObjectsHandThem")}</div>
              )}
            </div>
          )}
        </div>
        <DialogFooter>
          <Button ref={cancelRef} variant="secondary" onClick={() => finish(null)}>
            {tr("tabs.cancel")}</Button>
          <Button variant="destructive" disabled={blocked} onClick={() => finish({ reassignTo: pg && reassign && heir ? heir : null, dropOwned: pg && dropOwned })}>
            {tr("users.addPending")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// ---- New user / role ------------------------------------------------------------------------

export interface NewPrincipal {
  key: PrincipalKey;
  role: boolean;
}

interface NewRequest {
  kind: DbKind;
  role: boolean;
  databases: string[];
  defaultDb: string | null;
  taken: Set<string>;
}

const useNew = create<{ current: Pending<NewRequest, NewPrincipal | null> }>(() => ({ current: null }));

export function askNewPrincipal(req: NewRequest): Promise<NewPrincipal | null> {
  return new Promise((resolve) => {
    useNew.getState().current?.resolve(null);
    useNew.setState({ current: { ...req, resolve } });
  });
}

function NewHost() {
  const current = useNew((s) => s.current);
  const [name, setName] = useState("");
  const [host, setHost] = useState("%");
  const [db, setDb] = useState("admin");
  const nameRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (!current) return;
    setName("");
    setHost("%");
    setDb(current.defaultDb ?? "admin");
    requestAnimationFrame(() => nameRef.current?.focus());
  }, [current]);
  if (!current) return null;
  const finish = (r: NewPrincipal | null) => {
    current.resolve(r);
    useNew.setState({ current: null });
  };
  const key: PrincipalKey =
    current.kind === "mysql" ? { name: name.trim(), host: host.trim() } : current.kind === "mongodb" ? { name: name.trim(), db } : { name: name.trim() };
  const taken = current.taken.has(keyId(key));
  const bad = !name.trim() || taken || (current.kind === "redis" && /\s/.test(name.trim()));
  const word = current.kind === "redis" ? tr("users.aclUser") : current.role ? tr("users.role") : tr("users.userWord");
  return (
    <Dialog open onOpenChange={(o) => !o && finish(null)}>
      <DialogContent className="max-w-[420px]" hideClose onOpenAutoFocus={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle>{tr("users.newWord", { word: /^[A-Za-z]/.test(word) ? ` ${word}` : word })}</DialogTitle>
          <DialogDescription className="text-[12.5px] text-foreground/80">{tr("users.addedPendingChangesFirstSet")}</DialogDescription>
        </DialogHeader>
        <form
          className="mx-5 mb-3 space-y-2 text-[12.5px]"
          onSubmit={(e) => {
            e.preventDefault();
            if (!bad) finish({ key, role: current.role });
          }}
        >
          <label className="flex items-center gap-2">
            <span className="w-14 shrink-0 text-muted-foreground">{tr("library.name")}</span>
            <Input ref={nameRef} value={name} onChange={(e) => setName(e.target.value)} className="font-mono" />
          </label>
          {current.kind === "mysql" && (
            <label className="flex items-center gap-2">
              <span className="w-14 shrink-0 text-muted-foreground">{tr("conn.host")}</span>
              <Input value={host} onChange={(e) => setHost(e.target.value)} className="font-mono" placeholder="%" />
            </label>
          )}
          {current.kind === "mongodb" && (
            <label className="flex items-center gap-2">
              <span className="w-14 shrink-0 text-muted-foreground">{tr("users.database")}</span>
              <select className="h-7 flex-1 rounded-md border border-input-border bg-input px-1.5" value={db} onChange={(e) => setDb(e.target.value)}>
                {[...new Set(["admin", ...current.databases])].map((d) => (
                  <option key={d}>{d}</option>
                ))}
              </select>
            </label>
          )}
          {taken && <div className="text-destructive">{tr("users.keyAlready", { key: keyId(key) })}</div>}
          {current.kind === "mongodb" && <div className="text-muted-foreground">{current.role ? tr("users.mongoDBRoleBelongsOneDatabase") : tr("users.mongoDBUserBelongsOneDatabase")}</div>}
          <button type="submit" className="hidden" />
        </form>
        <DialogFooter>
          <Button variant="secondary" onClick={() => finish(null)}>
            {tr("tabs.cancel")}</Button>
          <Button disabled={bad} onClick={() => finish({ key, role: current.role })}>
            {tr("users.create")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// ---- Generated password, shown once ----------------------------------------------------------

const useReveal = create<{ current: Pending<{ who: string; password: string }, void> }>(() => ({ current: null }));

/** Shows a generated password once (copyable). It is not kept anywhere after this closes. */
export function revealPassword(who: string, password: string): Promise<void> {
  return new Promise((resolve) => {
    useReveal.getState().current?.resolve();
    useReveal.setState({ current: { who, password, resolve } });
  });
}

function RevealHost() {
  const current = useReveal((s) => s.current);
  const { copied, copy, copyError } = useCopy(writeSecret);
  if (!current) return null;
  const finish = () => {
    current.resolve();
    useReveal.setState({ current: null });
  };
  return (
    <Dialog open onOpenChange={(o) => !o && finish()}>
      <DialogContent className="max-w-[460px]" hideClose onInteractOutside={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <KeyRound className="size-4 text-primary" />
            {tr("users.newPasswordWho", { who: current.who })}</DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
            {tr("users.shownOnlyOnceAfterClose")}</DialogDescription>
        </DialogHeader>
        <div
          className="selectable mx-5 mb-3 rounded-md border border-border bg-muted px-3 py-2 font-mono text-[14px] tracking-wide break-all"
          onCopy={
            WINDOWS
              ? (e) => {
                  e.preventDefault();
                  copy(String(window.getSelection()));
                }
              : undefined
          }
        >
          {current.password}
        </div>
        {copyError && <div className="mx-5 mb-3 text-[12px] text-destructive">{copyError}</div>}
        <DialogFooter>
          <Button variant="secondary" onClick={() => copy(current.password)}>
            {copied ? <Check className="text-success" /> : <Copy />}
            {copied ? tr("tabs.copied") : tr("common.copy")}
          </Button>
          <Button onClick={finish}>{tr("users.iveSaved")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function UsersDialogs() {
  return (
    <>
      <PlanHost />
      <ResultHost />
      <DropHost />
      <NewHost />
      <RevealHost />
    </>
  );
}
