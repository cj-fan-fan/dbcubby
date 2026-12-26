// 打开项目文件夹 (1.11.0): reads the folder in the background and lists the databases it
// uses; checked ones become connections. Loaded the first time a project is opened.
import { AlertTriangle, CheckCircle2, FolderOpen, KeyRound, Loader2, MessagesSquare, RefreshCw, Stethoscope } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Segmented } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { toDbError } from "@/lib/api";
import { ENVIRONMENTS, KIND_INFO } from "@/lib/colors";
import { providerNotes } from "@/components/project/hints";
import {
  autoConnName,
  type FoundView,
  type Problem,
  type ProjectScan,
  projectApi,
  PROVIDER_NAMES,
  type PathKind,
  type Reason,
  UNSUPPORTED_NAMES,
} from "@/lib/project";
import { envName, updateFromProject } from "@/lib/projectUpdate";
import type { ConnectionConfig, Environment } from "@/lib/types";
import { basename, cn, formatMs } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

function place(file: string, line: number | null) {
  return line != null ? tr("project.lineOf", { file, line }) : file;
}

function reasonText(r: Reason): string {
  switch (r.signal) {
    case "fileName":
      return tr("project.reasonFileName", { value: r.value });
    case "varName":
      return tr("project.reasonVarName", { value: r.value });
    case "section":
      return tr("project.reasonSection", { value: r.value });
    case "localHost":
      return tr("project.reasonLocalHost", { value: r.value });
    case "sqliteInProject":
      return tr("project.reasonSqlite");
    case "remoteHost":
      return tr("project.reasonRemoteHost", { value: r.value });
    case "serviceName":
      return tr("project.reasonServiceName", { value: r.value });
    case "devNameRemoteHost":
      return tr("project.reasonDevNameRemoteHost", { value: r.value });
    case "testNameRemoteHost":
      return tr("project.reasonTestNameRemoteHost", { value: r.value });
    default:
      return tr("project.reasonUnclear");
  }
}

export function problemText(p: Problem): string {
  const name = p.name ?? "";
  switch (p.code) {
    case "unreadableValue":
      return tr("project.problemUnreadableValue");
    case "varNotSet":
      return tr("project.problemVarNotSet", { name });
    case "varNotAllowed":
      return tr("project.problemVarNotAllowed", { name });
    case "refersToOtherVars":
      return tr("project.problemRefersToOtherVars", { name });
    case "unterminatedQuote":
      return tr("project.problemUnterminatedQuote");
    case "notConnectionString":
      return tr("project.problemNotConnectionString");
    case "unknownType":
      return tr("project.problemUnknownType");
    case "supabaseProjectOnly":
      return tr("project.problemSupabaseProjectOnly");
    case "missingHost":
      return tr("project.problemMissingHost");
    case "fileMissing":
      return tr("project.problemFileMissing", { name });
    case "internalOnly":
      return tr("project.problemInternalOnly", { name });
    case "valueTooLong":
      return tr("project.problemValueTooLong", { name });
    case "fileTooComplex":
      return tr("project.problemFileTooComplex");
    case "fileTimedOut":
      return tr("project.problemFileTimedOut");
    case "varNotSetForEnv":
      return tr("project.problemVarNotSetForEnv", { name });
    default:
      return tr("project.problemUnreadableValue");
  }
}

/** One line of what the item points at: `user@host:port/db` or the SQLite file. */
function address(f: FoundView): string {
  if (f.filePath) return f.filePath;
  const host = f.host ? `${f.host}${f.port ? `:${f.port}` : ""}` : "";
  const user = f.user ? `${f.user}@` : "";
  const db = f.database ? `/${f.database}` : "";
  return `${user}${host}${db}`;
}

/** A draft profile (no password) for "complete in the connection dialog". */
function draftOf(f: FoundView, name: string, env: Environment): ConnectionConfig {
  const kind = f.kind ?? "postgres";
  return {
    id: "",
    name,
    kind,
    color: null,
    environment: env,
    host: kind === "sqlite" ? null : f.host,
    port: f.port,
    user: f.user,
    database: f.database,
    sslMode: kind === "sqlite" ? null : (f.sslMode ?? (kind === "postgres" || kind === "mysql" ? "prefer" : "disable")),
    savePassword: kind !== "sqlite",
    showSystemDatabases: false,
    filePath: f.filePath,
    uri: null,
    authSource: null,
    keySeparator: null,
    ssh: null,
    tls: null,
    connectTimeoutSecs: null,
    transactionPool: f.transactionPool && f.notes.includes("pgBouncerFlag") ? true : null,
  };
}

type Choice = { checked: boolean; name: string; env: Environment };

export default function ProjectDialog() {
  const project = useUi((s) => s.project);
  const close = useUi((s) => s.closeProject);
  return (
    <Dialog open={project !== null} onOpenChange={(o) => !o && close()}>
      {project && <ProjectGate key={project.key} path={project.path} onDone={close} />}
    </Dialog>
  );
}

/** A new SQLite connection to a dropped database file. */
function sqliteDraft(path: string): ConnectionConfig {
  const file = basename(path);
  return {
    id: "",
    name: file.replace(/\.(db|sqlite3?|db3)$/i, "") || file,
    kind: "sqlite",
    color: null,
    environment: "dev",
    host: null,
    port: null,
    user: null,
    database: null,
    sslMode: null,
    savePassword: false,
    showSystemDatabases: false,
    filePath: path,
    uri: null,
    authSource: null,
    keySeparator: null,
    ssh: null,
    tls: null,
    connectTimeoutSecs: null,
    transactionPool: null,
  };
}

/**
 * Looks at the path first: `/` and the home folder are refused, Documents / Downloads /
 * Desktop are scanned only after a confirm, and a SQLite file (by its header) opens a new
 * connection to it instead (1.11.0).
 */
function ProjectGate({ path, onDone }: { path: string; onDone: () => void }) {
  const [kind, setKind] = useState<PathKind | null>(null);
  const [confirmed, setConfirmed] = useState(false);
  useEffect(() => {
    let live = true;
    projectApi.pathKind(path).then(
      (k) => {
        if (!live) return;
        if (k === "sqlite") {
          onDone();
          useUi.getState().openPrefilledConnection({ config: sqliteDraft(path), password: null, source: "file" });
        } else setKind(k);
      },
      () => live && setKind("folder"),
    );
    return () => {
      live = false;
    };
  }, [path, onDone]);
  // "other" goes to the scan, which says what is wrong (not a folder, not there).
  if (kind === "folder" || kind === "other" || (kind === "personal" && confirmed)) return <ProjectBody path={path} onDone={onDone} />;
  const name = path.split(/[\\/]/).filter(Boolean).pop() ?? path;
  return (
    <DialogContent className="max-w-[480px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader className="flex-row items-center gap-2">
        <FolderOpen className="size-4 text-muted-foreground" />
        <DialogTitle>{tr("project.title", { name })}</DialogTitle>
        <DialogDescription className="sr-only">{tr("project.readOnlyNote")}</DialogDescription>
      </DialogHeader>
      <div className="-mt-2 truncate px-5 text-[11.5px] leading-4 text-muted-foreground" title={path}>
        {path}
      </div>
      <div className="px-5 py-3 text-[13px]">
        {kind === null && <Loader2 className="size-4 animate-spin text-muted-foreground" />}
        {kind === "tooBroad" && <div className="text-destructive">{tr("project.tooBroad")}</div>}
        {kind === "personal" && <div>{tr("project.personalFolder", { name })}</div>}
      </div>
      <DialogFooter>
        <Button variant="secondary" onClick={onDone}>
          {tr("tabs.cancel")}
        </Button>
        {kind === "personal" && <Button onClick={() => setConfirmed(true)}>{tr("project.scanAnyway")}</Button>}
      </DialogFooter>
    </DialogContent>
  );
}

function ProjectBody({ path, onDone }: { path: string; onDone: () => void }) {
  const [scan, setScan] = useState<ProjectScan | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [choices, setChoices] = useState<Record<string, Choice>>({});
  const [busy, setBusy] = useState(false);
  const [updated, setUpdated] = useState<Set<string>>(new Set());
  const scanId = useRef(crypto.randomUUID());
  // A retry (a file that timed out while the machine was busy) scans again.
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    let live = true;
    if (attempt > 0) {
      scanId.current = crypto.randomUUID();
      setScan(null);
      setError(null);
    }
    const id = scanId.current;
    projectApi.scan(id, path).then(
      (r) => {
        if (!live) return;
        setScan(r);
        const next: Record<string, Choice> = {};
        const auto = (f: FoundView) => autoConnName(r.name, f.environment, f.kind ? KIND_INFO[f.kind].name : "");
        const count = new Map<string, number>();
        for (const f of r.found) if (f.status === "ready") count.set(auto(f), (count.get(auto(f)) ?? 0) + 1);
        for (const f of r.found) {
          // Two items that would get the same name: tell them apart by database (or host).
          const extra = (count.get(auto(f)) ?? 0) > 1 ? (f.database ?? f.host ?? (f.filePath ? basename(f.filePath) : null)) : null;
          next[f.id] = {
            checked: f.status === "ready" && !f.existing && !f.change,
            name: extra ? `${auto(f)} · ${extra}` : auto(f),
            env: f.environment,
          };
        }
        setChoices(next);
      },
      (e) => live && setError(toDbError(e).message),
    );
    return () => {
      live = false;
      // Cancels a running scan; drops the passwords of a finished one.
      void projectApi.cancel(id);
      void projectApi.forget(id);
    };
  }, [path, attempt]);

  const checked = useMemo(
    () => (scan?.found ?? []).filter((f) => choices[f.id]?.checked && f.status === "ready" && !f.existing && !f.change),
    [scan, choices],
  );
  const set = (id: string, p: Partial<Choice>) => setChoices((c) => ({ ...c, [id]: { ...c[id], ...p } }));

  const create = async () => {
    if (!scan || checked.length === 0) return;
    setBusy(true);
    setError(null);
    try {
      const made = await projectApi.create(
        scan.scanId,
        checked.map((f) => ({ id: f.id, name: choices[f.id].name.trim() || autoConnName(scan.name, choices[f.id].env, KIND_INFO[f.kind!].name), environment: choices[f.id].env })),
      );
      const c = useConnections.getState();
      await c.reloadConfigs();
      onDone();
      if (made[0]) c.setSelected(`c\u001f${made[0].id}`);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  const update = async (f: FoundView) => {
    if (!scan || !f.change) return;
    try {
      if (await updateFromProject(scan.scanId, f)) setUpdated((s) => new Set(s).add(f.id));
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const complete = (f: FoundView) => {
    const c = choices[f.id];
    onDone();
    useUi.getState().openPrefilledConnection({ config: draftOf(f, c?.name ?? "", c?.env ?? "prod"), password: null, source: "project" });
  };

  return (
    <DialogContent className="flex max-h-[calc(100vh-24px)] max-w-[720px] flex-col" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader className="flex-row items-center gap-2">
        <FolderOpen className="size-4 text-muted-foreground" />
        <DialogTitle>{tr("project.title", { name: scan?.name ?? path.split(/[\\/]/).filter(Boolean).pop() ?? path })}</DialogTitle>
        <DialogDescription className="sr-only">{tr("project.readOnlyNote")}</DialogDescription>
      </DialogHeader>
      <div className="-mt-2 shrink-0 truncate px-5 pb-1 text-[11.5px] leading-4 text-muted-foreground" title={path}>
        {path}
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto px-5 py-3">
        {!scan && !error && (
          <div className="flex items-center gap-2 py-6 text-[13px] text-muted-foreground">
            <Loader2 className="size-4 animate-spin" />
            {tr("project.scanning")}
          </div>
        )}
        {error && !scan && <div className="py-4 text-[13px] text-destructive">{tr("project.scanFailed", { message: error })}</div>}
        {scan && scan.found.length === 0 && (
          <div className="py-4 text-[13px]">
            <div className="font-medium">{tr("project.nothingFound")}</div>
            <div className="mt-1 text-muted-foreground">{tr("project.nothingFoundHint")}</div>
          </div>
        )}
        {scan && scan.found.length > 0 && (
          <ul className="flex flex-col gap-2">
            {scan.found.map((f) => (
              <FoundRow
                key={f.id}
                f={f}
                choice={choices[f.id]}
                set={(p) => set(f.id, p)}
                updated={updated.has(f.id)}
                onUpdate={() => void update(f)}
                onComplete={() => complete(f)}
                onRetry={() => setAttempt((a) => a + 1)}
              />
            ))}
          </ul>
        )}
        {scan && scan.skipped.length > 0 && (
          <details className="mt-3 text-[12px] text-muted-foreground">
            <summary className="cursor-default">{tr("project.skipped", { count: scan.skipped.length })}</summary>
            <ul className="mt-1 ml-4 list-disc">
              {scan.skipped.map((s) => (
                <li key={s.file}>
                  {s.file} · {s.reason === "tooLarge" ? tr("project.skippedTooLarge") : tr("project.skippedLink")}
                </li>
              ))}
            </ul>
          </details>
        )}
      </div>

      {scan && error && <div className="px-5 pb-2 text-xs text-destructive">{error}</div>}
      <div className="px-5 pb-1 text-[11.5px] text-muted-foreground">{tr("project.readOnlyNote")}</div>
      <DialogFooter>
        <span className="mr-auto self-center text-[11.5px] text-faint-foreground">
          {scan &&
            [
              tr("project.stats", { files: scan.stats.filesRead, ms: formatMs(scan.stats.elapsedMs) }),
              scan.remembered ? tr("project.remembered") : "",
              scan.stats.truncated ? tr("project.truncated") : "",
            ]
              .filter(Boolean)
              .join(" · ")}
        </span>
        <Button variant="secondary" onClick={onDone}>
          {tr("tabs.cancel")}
        </Button>
        <Button onClick={() => void create()} disabled={!scan || checked.length === 0 || busy}>
          {busy && <Loader2 className="animate-spin" />}
          {tr("project.createCount", { count: checked.length })}
        </Button>
      </DialogFooter>
    </DialogContent>
  );
}

export function FoundRow({
  f,
  choice,
  set,
  updated,
  onUpdate,
  onComplete,
  onRetry,
}: {
  f: FoundView;
  choice: Choice | undefined;
  set: (p: Partial<Choice>) => void;
  updated: boolean;
  onUpdate: () => void;
  onComplete: () => void;
  onRetry?: () => void;
}) {
  const ready = f.status === "ready" && !f.existing && !f.change;
  const env = choice?.env ?? f.environment;
  const src = f.sources[0];
  const notes = providerNotes(f);
  const ignored = f.params.filter((p) => p.effect !== "used").map((p) => p.name);
  const reasons = f.reasons.filter((r) => r.pointsTo === env || r.signal === "unclear");
  return (
    <li
      className={cn(
        "rounded-lg border px-3 py-2.5 text-[12.5px]",
        env === "prod" && ready ? "border-prod/40" : "border-border",
        !ready && "bg-muted/40",
      )}
    >
      <div className="flex items-center gap-2">
        <input
          type="checkbox"
          aria-label={choice?.name}
          className="accent-primary"
          disabled={!ready}
          checked={ready && !!choice?.checked}
          onChange={(e) => set({ checked: e.target.checked })}
        />
        {f.kind ? <DbIcon kind={f.kind} className="size-4" /> : <AlertTriangle className="size-4 text-warning" />}
        {ready ? (
          <Input className="h-7 flex-1" value={choice?.name ?? ""} onChange={(e) => set({ name: e.target.value })} />
        ) : (
          <span className="flex-1 truncate font-medium">{f.kind ? KIND_INFO[f.kind].name : f.unsupported ? (UNSUPPORTED_NAMES[f.unsupported] ?? f.unsupported) : f.sourceKey}</span>
        )}
        {ready && (
          <Segmented<Environment>
            small
            value={env}
            danger="prod"
            onChange={(v) => {
              // The automatic name says the environment: keep it in step (" · Production · " → " · Development · ").
              const name = choice?.name ?? "";
              const from = ` · ${envName(env)} · `;
              set({ env: v, name: name.includes(from) ? name.replace(from, ` · ${envName(v)} · `) : name });
            }}
            options={ENVIRONMENTS.map((e) => ({ value: e.key, label: e.name }))}
          />
        )}
        {f.existing && (
          <span className="flex shrink-0 items-center gap-1 rounded bg-success/10 px-1.5 py-0.5 text-[11px] text-success" title={tr("project.existingAs", { name: f.existing.name })}>
            <CheckCircle2 className="size-3" />
            {tr("project.statusExisting")}
          </span>
        )}
        {f.status === "template" && <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[11px] text-muted-foreground">{tr("project.statusTemplate")}</span>}
        {f.status === "unresolved" && <span className="shrink-0 rounded bg-warning/10 px-1.5 py-0.5 text-[11px] text-warning">{tr("project.statusUnresolved")}</span>}
        {f.status === "unsupported" && <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[11px] text-muted-foreground">{tr("project.statusUnsupported")}</span>}
      </div>

      <div className="mt-1.5 ml-6 flex flex-col gap-0.5 text-muted-foreground">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5">
          {address(f) && <span className="selectable font-mono text-[11.5px] text-foreground/85">{address(f)}</span>}
          {f.kind && f.kind !== "sqlite" && f.status === "ready" && (
            <span className="flex items-center gap-1">
              <KeyRound className="size-3" />
              {f.hasPassword ? tr("project.passwordFound") : tr("project.noPassword")}
            </span>
          )}
          {f.sslMode && f.status === "ready" && <span>SSL {f.sslMode}</span>}
          {f.provider && <span className="rounded bg-muted px-1 text-[11px]">{PROVIDER_NAMES[f.provider.provider]}</span>}
        </div>
        {src && (
          <div>
            {place(src.file, src.line)}
            {src.key ? ` · ${src.key}` : ""}
            {f.sources.length > 1 && ` · ${f.sources.slice(1).map((s) => s.file).join(", ")}`}
          </div>
        )}
        {ready && reasons.length > 0 && (
          <div className={cn(env === "prod" && "text-prod")}>
            {tr("project.whyEnv", { env: envName(env), reasons: reasons.map(reasonText).join(tr("project.reasonSep")) })}
          </div>
        )}
        {ready && env === "prod" && <div className="text-[11.5px]">{tr("project.prodProtections")}</div>}
        {f.existing && (
          <div className="flex items-center gap-2">
            <span>{tr("project.existingAs", { name: f.existing.name })}</span>
            <Button
              size="sm"
              variant="secondary"
              className="ml-auto h-6 shrink-0"
              onClick={() => {
                const id = f.existing?.id;
                useUi.getState().closeProject();
                if (id) useTabs.getState().openHealth(id);
              }}
            >
              <Stethoscope />
              {tr("health.button")}
            </Button>
            {f.kind !== "redis" && (
              <Button
                size="sm"
                variant="secondary"
                className="h-6 shrink-0"
                onClick={() => {
                  const id = f.existing?.id;
                  useUi.getState().closeProject();
                  if (id) useTabs.getState().openQa(id);
                }}
              >
                <MessagesSquare />
                {tr("qa.button")}
              </Button>
            )}
          </div>
        )}
        {f.status === "template" && <div>{tr("project.templateNote")}</div>}
        {f.unsupported && <div>{tr("project.unsupportedKind", { name: UNSUPPORTED_NAMES[f.unsupported] ?? f.unsupported })}</div>}
        {f.problems.map((p, i) => (
          <div key={i} className="flex items-center gap-2 text-warning">
            <span>{tr("project.problemAt", { place: place(p.file, p.line), text: problemText(p) })}</span>
            {p.code === "fileTimedOut" && onRetry && (
              <Button size="sm" variant="secondary" className="ml-auto h-6 shrink-0" onClick={onRetry}>
                {tr("common.retry")}
              </Button>
            )}
          </div>
        ))}
        {notes.map((n) => (
          <div key={n} className="text-[11.5px]">
            {n}
          </div>
        ))}
        {ignored.length > 0 && <div className="text-[11.5px]">{tr("project.paramsIgnored", { names: ignored.join(", ") })}</div>}
        {f.change && !updated && (
          <div className="mt-1 flex items-center gap-2 text-warning">
            <RefreshCw className="size-3" />
            {f.change.addressChanged && f.change.passwordChanged
              ? tr("project.changeBoth", { name: f.change.connName })
              : f.change.addressChanged
                ? tr("project.changeAddress", { name: f.change.connName })
                : f.change.passwordChanged
                  ? tr("project.changePassword", { name: f.change.connName })
                  : tr("project.changeEnvironment", { name: f.change.connName, from: envName(f.change.environmentFrom), to: envName(f.change.environmentTo ?? f.change.environmentFrom) })}
            <Button size="sm" variant="secondary" className="ml-auto h-6" onClick={onUpdate}>
              {tr("project.updateConnection")}
            </Button>
          </div>
        )}
        {f.change && updated && <div className="text-success">{tr("project.updated")}</div>}
        {f.status === "unresolved" && f.kind && (
          <div className="mt-1">
            <Button size="sm" variant="secondary" className="h-6" onClick={onComplete}>
              {tr("project.completeInDialog")}
            </Button>
          </div>
        )}
      </div>
    </li>
  );
}
