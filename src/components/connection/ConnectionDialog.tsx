import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { AlertTriangle, ChevronLeft, FolderOpen, Loader2, MessagesSquare, Stethoscope, X } from "lucide-react";
import { lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { api, toDbError } from "@/lib/api";
import { ENVIRONMENTS, KIND_INFO, LABEL_COLORS } from "@/lib/colors";
import type {
  ConnectionConfig,
  DbKind,
  DriverInfo,
  Environment,
  MissingFile,
  RedisMode,
  RedisTopology,
  SecretInput,
  SshConfig,
  TestReport,
} from "@/lib/types";
import { mongoUriName, parseMongoUri } from "@/lib/mongoUri";
import { basename, cn } from "@/lib/utils";
import {
  confirmDropSessions,
  hasSystemDatabases,
  markPasswordTyped,
  sameConnection,
  useConnections,
} from "@/stores/connections";
import { defaultCommitMode, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { DbIcon } from "./DbIcon";
import { Hint, Notice, Row, Segmented, SecretField } from "./formBits";
import { handleHostKeyError, MAX_HOST_KEY_PROMPTS } from "./HostKeyDialog";
import { defaultSsh, NO_SECRET, type Secret, SshTab } from "./SshTab";
import { skipsVerification, SslTab, tlsOn } from "./SslTab";
import { TestReportView } from "./TestReportView";
import { providerNotes } from "@/components/project/hints";
import { type Hints, type Pasted, projectApi, PROVIDER_NAMES, UNSUPPORTED_NAMES } from "@/lib/project";
import { Term } from "@/components/novice/Term";
import { joinSentences, tr } from "@/i18n";

const KIND_ORDER: DbKind[] = ["mysql", "postgres", "sqlite", "mongodb", "redis"];

/** Picker tiles: every kind, plus Redis cluster and sentinel. */
const TILES: { kind: DbKind; mode?: RedisMode; name: string }[] = [
  ...KIND_ORDER.map((kind) => ({ kind, name: KIND_INFO[kind].name })),
  { kind: "redis", mode: "cluster", get name() { return tr("conn.redisCluster"); } },
  { kind: "redis", mode: "sentinel", get name() { return tr("conn.redisSentinel"); } },
];

const REDIS_DEFAULT_PORT: Record<RedisMode, number> = { cluster: 6379, sentinel: 26379 };

/** Addresses typed one per line (commas and spaces work too). */
function splitNodes(text: string): string[] {
  return text
    .split(/[\s,]+/)
    .map((x) => x.trim())
    .filter(Boolean);
}

function redisTopology(cfg: ConnectionConfig, mode: RedisMode | null): RedisTopology | null {
  if (!mode) return null;
  const prev = cfg.redis;
  const seed = cfg.host ? [`${cfg.host}${cfg.port ? `:${cfg.port}` : ""}`] : [];
  return {
    mode,
    nodes: prev?.nodes.length ? prev.nodes : mode === "sentinel" ? [] : seed,
    masterName: mode === "sentinel" ? (prev?.masterName ?? null) : null,
  };
}

function blank(kind: DbKind, drivers: DriverInfo[]): ConnectionConfig {
  const d = drivers.find((x) => x.kind === kind);
  return {
    id: "",
    name: "",
    kind,
    color: null,
    environment: "dev",
    host: kind === "sqlite" ? null : "localhost",
    port: d?.defaultPort ?? null,
    user: kind === "postgres" ? "postgres" : kind === "mysql" ? "root" : null,
    database: null,
    sslMode: kind === "postgres" || kind === "mysql" ? "prefer" : kind === "sqlite" ? null : "disable",
    savePassword: true,
    showSystemDatabases: false,
    filePath: null,
    uri: null,
    authSource: null,
    keySeparator: null,
    ssh: null,
    tls: null,
    connectTimeoutSecs: null,
  };
}

/** `mongodb://user@host:port/db?authSource=x` from the host form (no password). */
function buildMongoUri(cfg: ConnectionConfig): string {
  const user = cfg.user ? `${encodeURIComponent(cfg.user)}@` : "";
  const host = `${cfg.host || "localhost"}${cfg.port && cfg.port !== 27017 ? `:${cfg.port}` : ""}`;
  const params: string[] = [];
  if (cfg.authSource) params.push(`authSource=${encodeURIComponent(cfg.authSource)}`);
  if (tlsOn(cfg)) params.push("tls=true");
  return `mongodb://${user}${host}/${cfg.database ?? ""}${params.length ? `?${params.join("&")}` : ""}`;
}

/** The connection string has `user:password@`: the password is moved to the keychain on save. */
function uriHasPassword(uri: string | null | undefined): boolean {
  return !!uri && /^mongodb(\+srv)?:\/\/[^/@]*:[^/@]*@/.test(uri.trim());
}

function autoName(cfg: ConnectionConfig): string {
  if (cfg.kind === "sqlite") return cfg.filePath ? basename(cfg.filePath).replace(/\.(sqlite3?|db3?)$/i, "") : "";
  if (cfg.kind === "mongodb" && cfg.uri != null) return mongoUriName(cfg.uri);
  if (cfg.kind === "redis" && cfg.redis) {
    const first = cfg.redis.nodes[0] ?? "";
    if (cfg.redis.mode === "sentinel") return cfg.redis.masterName ? tr("conn.sentinel", { masterName: cfg.redis.masterName }) : "";
    return first ? tr("conn.cluster", { first }) : "";
  }
  const host = cfg.host || "localhost";
  return cfg.user ? `${cfg.user}@${host}` : host;
}

export function ConnectionDialog() {
  const editId = useUi((s) => s.connectionDialog);
  const close = useUi((s) => s.closeConnectionDialog);
  return (
    <Dialog open={editId !== null} onOpenChange={(o) => !o && close()}>
      {editId !== null && <ConnectionForm key={editId || "new"} editId={editId} onDone={close} />}
    </Dialog>
  );
}

/** Fields that don't change how we connect; editing them keeps the last test result. */
const COSMETIC_FIELDS = new Set<string>([
  "name",
  "color",
  "environment",
  "savePassword",
  "showSystemDatabases",
  "keySeparator",
  "manualCommit",
]);

type TestState =
  | { state: "idle" }
  | { state: "testing"; report?: TestReport }
  | { state: "done"; report: TestReport }
  | { state: "error"; text: string };

type TabKey = "general" | "ssh" | "ssl" | "advanced" | "agent" | "ai" | "backup";

// The "AI agent" tab (1.7.0) loads the first time it opens.
const AgentConnTab = lazy(() => import("@/components/agent/AgentConnTab"));
const BackupPolicyForm = lazy(() => import("@/components/backup/BackupPolicyForm").then((m) => ({ default: m.BackupPolicyForm })));
// The "AI 助手" tab (1.9.0): what may go to the AI helpers.
const AiConnTab = lazy(() => import("@/components/ai/AiConnTab"));

function ConnectionForm({ editId, onDone }: { editId: string; onDone: () => void }) {
  const existing = useConnections((s) => (editId ? s.configs.find((c) => c.id === editId) : undefined));
  const appInfo = useConnections((s) => s.appInfo);
  // Not a selector: `?? []` there is a new array on every read, which loops forever while appInfo is still loading.
  const drivers = appInfo?.drivers ?? [];
  // A pasted connection string or a project item (1.11.0) opens the form filled in.
  const [prefill] = useState(() => (existing ? null : useUi.getState().connectionPrefill));
  const [step, setStep] = useState<"pick" | "form">(existing || prefill ? "form" : "pick");
  const [cfg, setCfg] = useState<ConnectionConfig>(() => {
    if (existing) return existing;
    if (prefill) {
      const c = { ...blank(prefill.config.kind, drivers), ...prefill.config };
      return { ...c, name: c.name || autoName(c) };
    }
    return blank("sqlite", drivers);
  });
  const [nameTouched, setNameTouched] = useState(!!existing || !!prefill?.config.name);
  const [password, setPassword] = useState(prefill?.password ?? "");
  const [passwordTouched, setPasswordTouched] = useState(!!prefill?.password);
  const [pasteNote, setPasteNote] = useState<{ tone: "ok" | "error"; text: string } | null>(() =>
    prefill?.source === "paste"
      ? { tone: "ok", text: tr("project.pasteFilled") }
      : prefill?.source === "file"
        ? { tone: "ok", text: tr("project.sqliteFileFilled") }
        : null,
  );
  const [pasteText, setPasteText] = useState("");
  const [hints, setHints] = useState<Hints | null>(null);
  const [sslRaised, setSslRaised] = useState(false);
  const [test, setTest] = useState<TestState>({ state: "idle" });
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [tab, setTab] = useState<TabKey>(() => (existing && useUi.getState().connectionTab) || "general");
  const [missing, setMissing] = useState<MissingFile[]>([]);
  const [sshSecret, setSshSecretRaw] = useState<Secret>(NO_SECRET);
  const [jumpSecrets, setJumpSecretsRaw] = useState<Secret[]>([]);
  const [tlsPass, setTlsPassRaw] = useState<Secret>(NO_SECRET);
  const [sentinelPass, setSentinelPassRaw] = useState<Secret>(NO_SECRET);
  // The node list as typed (blank lines kept while editing).
  const [nodesText, setNodesText] = useState(() => existing?.redis?.nodes.join("\n") ?? "");
  const filePathInput = useRef<HTMLInputElement>(null);
  const secretChanged = <T,>(set: (v: T) => void) => (v: T) => {
    set(v);
    setTest({ state: "idle" });
    setError(null);
  };
  const setSshSecret = secretChanged(setSshSecretRaw);
  const setJumpSecrets = secretChanged(setJumpSecretsRaw);
  const setTlsPass = secretChanged(setTlsPassRaw);
  const setSentinelPass = secretChanged(setSentinelPassRaw);

  // Long paths: keep the file name (the end) visible unless the user is editing the field.
  useEffect(() => {
    const el = filePathInput.current;
    if (el && document.activeElement !== el) el.scrollLeft = el.scrollWidth;
  }, [cfg.filePath, step]);

  const update = (p: Partial<ConnectionConfig>) => {
    setCfg((c) => {
      const next = { ...c, ...p };
      if (!nameTouched) next.name = autoName(next);
      return next;
    });
    // Name, color and environment don't affect the connection, so keep the test result.
    if (Object.keys(p).some((k) => !COSMETIC_FIELDS.has(k))) setTest({ state: "idle" });
    setError(null);
  };

  const pickKind = (kind: DbKind, mode?: RedisMode) => {
    const next = blank(kind, drivers);
    if (mode) {
      next.redis = { mode, nodes: [], masterName: null };
      next.host = null;
      next.port = null;
      setNodesText("");
    }
    next.name = autoName(next);
    setCfg(next);
    setStep("form");
  };

  /** Fills the form from a pasted connection string (any type; switches the type). */
  const applyPasted = (r: Pasted) => {
    if (!r.config) {
      // The string may hold a password: don't leave it in the box (1.11.0).
      setPasteText("");
      setPasteNote({
        tone: "error",
        text:
          r.failure === "unsupported" && r.scheme
            ? tr("project.pasteUnsupported", { scheme: UNSUPPORTED_NAMES[r.scheme] ?? r.scheme })
            : r.failure === "malformed"
              ? tr("project.pasteMalformed")
              : r.failure === "unencodedChars"
                ? tr("project.pasteUnencoded")
                : tr("project.pasteNotRecognized"),
      });
      return;
    }
    const provider = r.hints?.provider?.provider;
    // A hosted database is treated as production unless the user says otherwise (as in project folders).
    const environment = provider && !existing ? "prod" : cfg.environment;
    const next: ConnectionConfig = { ...blank(r.config.kind, drivers), ...r.config, environment, color: cfg.color };
    // A provider's address is long and opaque (postgres.<ref>@aws-0-…): "Supabase · postgres" reads better.
    const providerName = provider ? `${PROVIDER_NAMES[provider]} · ${next.database || r.parsed?.host || ""}` : null;
    next.name = nameTouched ? cfg.name : (providerName ?? autoName(next));
    setCfg(next);
    setNodesText("");
    setPassword(r.password ?? "");
    setPasswordTouched(r.password != null);
    setTest({ state: "idle" });
    setError(null);
    setStep("form");
    setTab("general");
    setPasteText("");
    const notes: string[] = [tr("project.pasteFilled")];
    if (provider && environment === "prod" && cfg.environment !== "prod") notes.push(tr("project.pasteProviderProd", { provider: PROVIDER_NAMES[provider] }));
    if (r.parsed?.notes.includes("extraHostsIgnored")) notes.push(tr("project.extraHostsIgnored"));
    if (r.parsed?.notes.includes("placeholderPassword")) notes.push(tr("project.placeholderPassword"));
    const ignored = r.parsed?.params.filter((p) => p.effect !== "used").map((p) => p.name) ?? [];
    if (ignored.length) notes.push(tr("project.paramsIgnored", { names: ignored.join(", ") }));
    setPasteNote({ tone: "ok", text: joinSentences(notes) });
  };
  const pasteString = (text: string) => {
    if (!text.trim()) return;
    void projectApi.parse(text).then(applyPasted, (e) => setPasteNote({ tone: "error", text: toDbError(e).message }));
  };

  // Provider hints for the address (1.11.0): TLS level, pooler, IPv6, waking up. Raising TLS
  // to what the provider needs happens when the address changes, never lowering it; an SSL
  // level chosen afterwards stays.
  const hostKey = `${cfg.kind}\u0000${cfg.host ?? ""}\u0000${cfg.port ?? ""}`;
  useEffect(() => {
    if (cfg.kind === "sqlite" || !cfg.host?.trim()) {
      setHints(null);
      return;
    }
    let live = true;
    const timer = setTimeout(() => {
      void projectApi.hints(cfg.kind, cfg.host ?? null, cfg.port ?? null, cfg.sslMode ?? null, cfg.transactionPool ?? null).then((h) => {
        if (!live) return;
        setHints(h);
        if (h.recommendedSsl && !existing) {
          setCfg((c) => ({ ...c, sslMode: h.recommendedSsl }));
          setSslRaised(true);
        }
      }, () => live && setHints(null));
    }, 250);
    return () => {
      live = false;
      clearTimeout(timer);
    };
    // Only the address triggers this (see above).
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostKey]);

  const effective = useMemo(() => {
    const out: ConnectionConfig = { ...cfg, name: cfg.name.trim() || autoName(cfg) || tr("conn.untitledConnection") };
    if (out.kind === "sqlite") {
      out.ssh = null;
      out.tls = null;
    }
    // TLS off: certificate paths do not apply.
    if (out.kind !== "sqlite" && (out.sslMode === "disable" || (!tlsOn(out) && out.kind !== "postgres" && out.kind !== "mysql")))
      out.tls = null;
    return out;
  }, [cfg]);
  // Files this machine does not have (an imported connection): checked again as the paths are edited.
  useEffect(() => {
    if (!existing) return;
    let live = true;
    const timer = setTimeout(() => {
      void api.missingFilesOf(effective).then(
        (list) => live && setMissing(list),
        () => live && setMissing([]),
      );
    }, 250);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [effective, existing]);
  const pwArg = passwordTouched ? password : null;
  const secretArg: SecretInput = {
    ssh: sshSecret.touched ? sshSecret.value : null,
    jumps: (cfg.ssh?.jumps ?? []).map((_, i) => (jumpSecrets[i]?.touched ? jumpSecrets[i].value : null)),
    tlsPassphrase: tlsPass.touched ? tlsPass.value : null,
    sentinel: sentinelPass.touched ? sentinelPass.value : null,
  };

  const runTest = async () => {
    setTest({ state: "testing" });
    try {
      let report = await api.testConnection(effective, pwArg, secretArg);
      // Unknown SSH hosts are confirmed one at a time along the chain (bastion first), retesting after each.
      for (let i = 0; i < MAX_HOST_KEY_PROMPTS && !report.ok && report.error?.code?.startsWith("SSH_HOST_KEY"); i++) {
        setTest({ state: "testing", report });
        if (!(await handleHostKeyError(report.error, api.trustHostKey))) break;
        report = await api.testConnection(effective, pwArg, secretArg);
      }
      setTest({ state: "done", report });
    } catch (e) {
      const err = toDbError(e);
      setTest({ state: "error", text: err.detail ? tr("conn.messageColonDetail", { message: err.message, detail: err.detail }) : err.message });
    }
  };

  const save = async () => {
    setError(null);
    if (effective.environment === "prod" && skipsVerification(effective)) {
      const ok = await confirmAction({
        title: tr("conn.productionConnectionSkipsCertificate"),
        message:
          tr("conn.connectionMarkedProductionButDoesnt"),
        confirmLabel: tr("conn.saveAnyway"),
        tone: "prod",
      });
      if (!ok) {
        setTab("ssl");
        return;
      }
    }
    // Settings that change how to connect drop the open connections (and their transactions).
    const typed =
      pwArg !== null ||
      secretArg.ssh != null ||
      secretArg.tlsPassphrase != null ||
      secretArg.sentinel != null ||
      secretArg.jumps?.some((j) => j != null);
    if (existing && (typed || !sameConnection(existing, effective))) {
      if (!(await confirmDropSessions(existing.id, tr("conn.saveConnectionSettingsReconnectNeede")))) return;
    }
    setSaving(true);
    try {
      const saved = await api.saveConnection(effective, pwArg, secretArg);
      if (pwArg !== null && !saved.savePassword) markPasswordTyped(saved.id);
      const c = useConnections.getState();
      await c.reloadConfigs();
      onDone();
      // Only name / color / environment / tree options changed: keep the open connection.
      const secretsTyped =
        secretArg.ssh != null ||
        secretArg.tlsPassphrase != null ||
        secretArg.sentinel != null ||
        secretArg.jumps?.some((j) => j != null);
      if (existing && pwArg === null && !secretsTyped && sameConnection(existing, saved)) return;
      // The backend dropped old connections; reconnect so the tree reflects the new settings.
      await c.disconnect(saved.id, { force: true });
      c.setSelected(`c\u001f${saved.id}`);
      await c.expandConnection(saved.id);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setSaving(false);
    }
  };

  const chooseFile = async () => {
    const path = await openFileDialog({
      multiple: false,
      directory: false,
      title: tr("conn.chooseSQLiteDatabaseFile"),
      filters: [
        { name: tr("conn.sQLiteDatabase"), extensions: ["sqlite", "sqlite3", "db", "db3", "s3db", "sl3"] },
        { name: tr("conn.allFiles"), extensions: ["*"] },
      ],
    });
    if (typeof path === "string") update({ filePath: path });
  };

  if (step === "pick") {
    return (
      <DialogContent className="max-w-[600px]">
        <DialogHeader>
          <DialogTitle>{tr("tabs.newConnectionTitle")}</DialogTitle>
          <DialogDescription>{tr("conn.chooseDatabaseType")}</DialogDescription>
        </DialogHeader>
        <div className="px-5 pb-2">
          <Input
            value={pasteText}
            aria-label={tr("project.pasteLabel")}
            placeholder={tr("project.pasteOrPick")}
            onChange={(e) => setPasteText(e.target.value)}
            onPaste={(e) => {
              const text = e.clipboardData.getData("text");
              if (text) {
                e.preventDefault();
                pasteString(text);
              }
            }}
            onKeyDown={(e) => e.key === "Enter" && pasteString(pasteText)}
          />
          {pasteNote?.tone === "error" && <div className="mt-1.5 text-xs text-destructive">{pasteNote.text}</div>}
        </div>
        <div className="grid grid-cols-4 gap-2 px-5 pb-5">
          {TILES.map(({ kind, mode, name }) => {
            const d = drivers.find((x) => x.kind === kind);
            const enabled = !!d?.implemented;
            return (
              <button
                key={`${kind}-${mode ?? ""}`}
                disabled={!enabled}
                onClick={() => pickKind(kind, mode)}
                className={cn(
                  "relative flex h-[96px] flex-col items-center justify-center gap-2 rounded-lg border border-border bg-background text-[12.5px] transition-colors",
                  enabled ? "hover:border-primary hover:bg-primary/[0.04] active:bg-primary/[0.08]" : "opacity-50",
                )}
              >
                <span
                  className="relative flex size-10 items-center justify-center rounded-xl"
                  style={{ background: `${KIND_INFO[kind].tint}1a` }}
                >
                  <DbIcon kind={kind} className="size-5" />
                  {mode && (
                    <span className="absolute -right-1.5 -bottom-1 rounded bg-background px-1 text-[9.5px] leading-[14px] font-medium text-muted-foreground ring-1 ring-border">
                      {mode === "cluster" ? tr("conn.clusterMode") : tr("conn.sentinelMode")}
                    </span>
                  )}
                </span>
                <span className="font-medium">{name}</span>
                {!enabled && (
                  <span className="absolute top-1.5 right-1.5 rounded bg-muted px-1 text-[9.5px] text-muted-foreground">
                    {tr("conn.comingSoon")}</span>
                )}
              </button>
            );
          })}
        </div>
      </DialogContent>
    );
  }

  const isSqlite = cfg.kind === "sqlite";
  const mongoUri = cfg.kind === "mongodb" && cfg.uri != null;
  const ssh = cfg.ssh ?? null;
  const sshOn = !isSqlite && !!ssh?.enabled;
  const sshProblem = !sshOn
    ? null
    : [ssh!, ...(ssh!.jumps ?? [])].some((h) => !h.host.trim())
      ? tr("conn.sshTabEnterSSHHost")
      : [ssh!, ...(ssh!.jumps ?? [])].some((h) => h.auth === "key" && !h.keyFile?.trim())
        ? tr("conn.sshTabChoosePrivateKey")
        : mongoUri && /^mongodb\+srv:\/\//i.test(cfg.uri?.trim() ?? "")
          ? tr("conn.mongodbSrvConnectionStringsCant")
          : null;
  const topo = cfg.kind === "redis" ? (cfg.redis ?? null) : null;
  const topoProblem = !topo
    ? null
    : topo.nodes.length === 0
      ? topo.mode === "cluster"
        ? tr("conn.enterLeastOneClusterNode")
        : tr("conn.enterLeastOneSentinelAddress")
      : topo.mode === "sentinel" && !topo.masterName?.trim()
        ? tr("conn.enterMasterName")
        : null;
  const canSave =
    (isSqlite ? !!cfg.filePath : mongoUri ? !!cfg.uri?.trim() : topo ? !topoProblem : !!cfg.host) && !sshProblem;
  const setSsh = (patch: Partial<SshConfig>) => update({ ssh: { ...(cfg.ssh ?? defaultSsh()), ...patch } });
  const sslOn = !isSqlite && (cfg.kind === "postgres" || cfg.kind === "mysql" ? cfg.sslMode !== "disable" : tlsOn(cfg));

  const passwordRow = (label = tr("conn.password")) => (
    <>
      <Label className="text-right">{label}</Label>
      <div className="flex items-center gap-3">
        <Input
          type="password"
          value={password}
          placeholder={
            existing?.savePassword && !passwordTouched
              ? tr("conn.savedKeychain")
              : cfg.kind === "redis"
                ? tr("conn.leaveEmptyIfTheresNo")
                : ""
          }
          onChange={(e) => {
            setPassword(e.target.value);
            setPasswordTouched(true);
            setTest({ state: "idle" });
          }}
        />
        <label className="flex shrink-0 items-center gap-1.5 text-xs text-muted-foreground">
          <input
            type="checkbox"
            checked={cfg.savePassword}
            onChange={(e) => update({ savePassword: e.target.checked })}
            className="accent-primary"
          />
          {tr("conn.saveKeychain")}</label>
      </div>
    </>
  );

  // What the provider of this address needs (1.11.0).
  const addressNotes: string[] = [];
  const pooled = cfg.kind === "postgres" && (cfg.transactionPool ?? hints?.transactionPoolAuto ?? false);
  if (hints?.provider) {
    if (sslRaised && cfg.sslMode && hints.provider.tls)
      addressNotes.push(tr("project.tlsRaised", { provider: PROVIDER_NAMES[hints.provider.provider], mode: cfg.sslMode }));
    addressNotes.push(
      ...providerNotes({ provider: hints.provider, transactionPool: pooled, cockroach: hints.provider.provider === "cockroach" }),
    );
  } else if (pooled) {
    addressNotes.push(tr("project.transactionPool"));
  }

  const hostRow = (
    <>
      <Label className="text-right">{tr("conn.host")}</Label>
      <div className="flex gap-2">
        <Input value={cfg.host ?? ""} placeholder="localhost" onChange={(e) => update({ host: e.target.value })} />
        <Label className="shrink-0 self-center">{tr("conn.port")}</Label>
        <Input
          className="w-20"
          inputMode="numeric"
          value={cfg.port ?? ""}
          onChange={(e) => {
            const n = Number.parseInt(e.target.value, 10);
            update({ port: Number.isFinite(n) ? Math.min(65535, Math.max(0, n)) : null });
          }}
        />
      </div>
      {addressNotes.length > 0 && (
        <>
          <span />
          <div className="flex flex-col gap-1">
            {addressNotes.map((n) => (
              <Hint key={n}>{n}</Hint>
            ))}
          </div>
        </>
      )}
    </>
  );

  // AI agent: saved connections only (its settings are kept by connection id).
  const agentTab: { key: TabKey; label: string }[] = existing
    ? [
        { key: "ai", label: tr("conn.aiAssistant") },
        { key: "agent", label: tr("agent.aiAgentTab") },
        { key: "backup", label: tr("backup.pageTitle") },
      ]
    : [];
  const tabs: { key: TabKey; label: string; on?: boolean; warn?: boolean }[] = isSqlite
    ? agentTab.length
      ? [{ key: "general", label: tr("conn.general") }, ...agentTab]
      : []
    : [
        { key: "general", label: tr("conn.general") },
        { key: "ssh", label: "SSH", on: sshOn, warn: !!sshProblem || missing.some((m) => m.tab === "ssh") },
        { key: "ssl", label: "SSL", on: sslOn, warn: skipsVerification(cfg) || missing.some((m) => m.tab === "ssl") },
        { key: "advanced", label: tr("conn.advanced") },
        ...agentTab,
      ];

  return (
    // Column so the form (the only scrolling part) shrinks when the test report needs room.
    <DialogContent className="flex max-h-[calc(100vh-24px)] max-w-[600px] flex-col" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader className="flex-row items-center gap-2">
        {!existing && (
          <button
            className="-ml-1 rounded-md p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground"
            onClick={() => setStep("pick")}
            title={tr("conn.backDatabaseTypes")}
          >
            <ChevronLeft className="size-4" />
          </button>
        )}
        <DbIcon kind={cfg.kind} />
        <DialogTitle>
          {existing ? tr("conn.editConnection") : tr("tabs.newConnectionTitle")} ·{" "}
          {cfg.kind === "redis" && cfg.redis ? (cfg.redis.mode === "cluster" ? tr("conn.redisCluster") : tr("conn.redisSentinel")) : KIND_INFO[cfg.kind].name}
        </DialogTitle>
        <DialogDescription className="sr-only">{tr("conn.enterConnectionDetails")}</DialogDescription>
      </DialogHeader>

      {tabs.length > 0 && (
        <div role="tablist" className="-mt-1 flex gap-4 border-b border-border px-5">
          {tabs.map((t) => (
            <button
              key={t.key}
              type="button"
              role="tab"
              aria-selected={tab === t.key}
              onClick={() => setTab(t.key)}
              className={cn(
                "relative -mb-px flex items-center gap-1.5 border-b-2 px-0.5 pt-0.5 pb-1.5 text-[12.5px]",
                tab === t.key
                  ? "border-primary font-medium text-foreground"
                  : "border-transparent text-muted-foreground hover:text-foreground",
              )}
            >
              {t.label}
              {t.warn ? (
                <span className="size-1.5 rounded-full bg-destructive" title={tr("conn.needsAttention")} />
              ) : t.on ? (
                <span className="size-1.5 rounded-full bg-success" title={tr("conn.on")} />
              ) : null}
            </button>
          ))}
        </div>
      )}

      {missing.length > 0 && (
        <div role="status" className="mx-5 mt-3 -mb-1 flex flex-col gap-0.5 rounded-md bg-warning/10 px-3 py-2 text-xs text-warning">
          <span className="flex items-center gap-1.5 font-medium">
            <AlertTriangle className="size-3.5 shrink-0" />
            {tr("conn.theseFilesArentMacCopy")}</span>
          {missing.map((m) => (
            <span key={`${m.what}${m.path}`} className="flex items-baseline gap-1.5 pl-5">
              <span className="shrink-0">{m.what}</span>
              <span className="min-w-0 truncate font-mono text-[11px]" title={m.path}>
                {m.display}
              </span>
              {m.tab !== tab && tabs.length > 0 && (
                <button type="button" className="shrink-0 text-primary hover:underline" onClick={() => setTab(m.tab)}>
                  {tr("conn.goTab", { tab: m.tab === "ssh" ? "SSH" : m.tab === "ssl" ? "SSL" : tr("conn.general") })}</button>
              )}
            </span>
          ))}
        </div>
      )}

      <form
        className={cn(
          "max-h-[min(600px,calc(100vh-180px))] min-h-[300px] overflow-y-auto px-5 pt-3.5 pb-4",
          tab === "general" && "grid grid-cols-[92px_1fr] content-start items-center gap-x-3 gap-y-2.5",
        )}
        onSubmit={(e) => {
          e.preventDefault();
          if (canSave && !saving) void save();
        }}
      >
        {tab === "ssh" && !isSqlite && (
          <SshTab
            cfg={cfg}
            editing={!!existing}
            setSsh={setSsh}
            secret={sshSecret}
            setSecret={setSshSecret}
            jumpSecrets={jumpSecrets}
            setJumpSecrets={setJumpSecrets}
          />
        )}
        {tab === "ai" && existing && (
          <Suspense fallback={<Loader2 className="mx-auto mt-6 size-4 animate-spin text-muted-foreground" />}>
            <AiConnTab connId={existing.id} kind={cfg.kind} environment={cfg.environment} />
          </Suspense>
        )}
        {tab === "backup" && existing && (
          <Suspense fallback={<Loader2 className="mx-auto mt-6 size-4 animate-spin text-muted-foreground" />}>
            <BackupPolicyForm connId={existing.id} />
          </Suspense>
        )}
        {tab === "agent" && existing && (
          <Suspense fallback={<Loader2 className="mx-auto mt-6 size-4 animate-spin text-muted-foreground" />}>
            <AgentConnTab connId={existing.id} kind={cfg.kind} environment={cfg.environment} />
          </Suspense>
        )}
        {tab === "ssl" && !isSqlite && (
          <SslTab cfg={cfg} update={update} editing={!!existing} passphrase={tlsPass} setPassphrase={setTlsPass} />
        )}
        {tab === "advanced" && !isSqlite && (
          <div className="grid grid-cols-[92px_1fr] items-center gap-x-3 gap-y-2.5">
            <Row label={tr("conn.connectionTimeout")}>
              <div className="flex items-center gap-2">
                <Input
                  className="w-20"
                  inputMode="numeric"
                  value={cfg.connectTimeoutSecs ?? ""}
                  placeholder="10"
                  onChange={(e) => {
                    const n = Number.parseInt(e.target.value, 10);
                    update({ connectTimeoutSecs: Number.isFinite(n) && n > 0 ? Math.min(300, n) : null });
                  }}
                />
                <span className="text-xs text-muted-foreground">{tr("conn.sAppliesEachSSHHop")}</span>
              </div>
            </Row>
            {cfg.kind === "postgres" && (
              <>
                <Row label={tr("project.transactionPoolLabel")}>
                  <Segmented<"auto" | "on" | "off">
                    value={cfg.transactionPool == null ? "auto" : cfg.transactionPool ? "on" : "off"}
                    onChange={(v) => update({ transactionPool: v === "auto" ? null : v === "on" })}
                    options={[
                      { value: "auto", label: tr("project.transactionPoolAuto") },
                      { value: "on", label: tr("project.transactionPoolOn") },
                      { value: "off", label: tr("project.transactionPoolOff") },
                    ]}
                  />
                </Row>
                <span />
                <Hint>{tr("project.transactionPoolSetting")}</Hint>
              </>
            )}
            <Row label={tr("conn.sshKeepalive")}>
              <div className="flex items-center gap-2">
                <Input
                  className="w-20"
                  inputMode="numeric"
                  disabled={!sshOn}
                  value={cfg.ssh?.keepaliveSecs ?? ""}
                  placeholder="15"
                  onChange={(e) => {
                    const n = Number.parseInt(e.target.value, 10);
                    setSsh({ keepaliveSecs: Number.isFinite(n) && n > 0 ? Math.min(3600, n) : null });
                  }}
                />
                <span className="text-xs text-muted-foreground">
                  {sshOn ? tr("conn.sSendsKeepalivePacketsAfter") : tr("conn.availableSSHTunnel")}
                </span>
              </div>
            </Row>
            {sshOn && (
              <>
                <span />
                <Hint>{tr("conn.afterMacWakesSleepNetwork")}</Hint>
              </>
            )}
          </div>
        )}
        {tab === "general" && (
          <>
        {!existing && (
          <>
            <Label className="text-right">{tr("project.pasteLabel")}</Label>
            <Input
              value={pasteText}
              placeholder={tr("project.pastePlaceholder")}
              onChange={(e) => setPasteText(e.target.value)}
              onPaste={(e) => {
                const text = e.clipboardData.getData("text");
                if (text) {
                  e.preventDefault();
                  pasteString(text);
                }
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  pasteString(pasteText);
                }
              }}
            />
          </>
        )}
        {pasteNote && (
          <>
            <span />
            <Hint tone={pasteNote.tone === "error" ? "danger" : "muted"}>{pasteNote.text}</Hint>
          </>
        )}
        <Label className="text-right">{tr("common.name")}</Label>
        <Input
          value={cfg.name}
          placeholder={autoName(cfg) || tr("conn.connectionName")}
          onChange={(e) => {
            setNameTouched(true);
            setCfg((c) => ({ ...c, name: e.target.value }));
          }}
        />

        <Label className="text-right">{tr("conn.color")}</Label>
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            title={tr("common.none")}
            onClick={() => update({ color: null })}
            className={cn(
              "flex size-[18px] items-center justify-center rounded-full border border-border-strong",
              !cfg.color && "ring-2 ring-primary/60 ring-offset-1 ring-offset-popover",
            )}
          >
            <X className="size-2.5 text-muted-foreground" />
          </button>
          {LABEL_COLORS.map((c) => (
            <button
              type="button"
              key={c.key}
              title={c.name}
              onClick={() => update({ color: c.key })}
              className={cn(
                "size-[18px] rounded-full",
                cfg.color === c.key && "ring-2 ring-primary/60 ring-offset-1 ring-offset-popover",
              )}
              style={{ background: c.hex }}
            />
          ))}
        </div>

        <Label className="text-right">
          <Term id="production">{tr("conn.environment")}</Term>
        </Label>
        <div className="flex items-center gap-3">
          <Segmented<Environment>
            value={cfg.environment}
            onChange={(environment) => update({ environment })}
            options={ENVIRONMENTS.map((e) => ({ value: e.key, label: e.name }))}
            danger="prod"
          />
          {cfg.environment === "prod" && (
            <span className="flex items-center gap-1 text-xs text-prod">
              <AlertTriangle className="size-3.5" />
              {tr("conn.productionTabsStatusBarShow")}</span>
          )}
        </div>

        {(cfg.kind === "mysql" || cfg.kind === "postgres" || cfg.kind === "sqlite") && (
          <>
            <Label className="text-right">{tr("tabs.commitMode")}</Label>
            <div className="flex items-center gap-3">
              <Segmented<"auto" | "manual">
                value={defaultCommitMode(cfg)}
                onChange={(m) =>
                  // Store only a choice that differs from the environment's default.
                  update({ manualCommit: (m === "manual") === (cfg.environment === "prod") ? null : m === "manual" })
                }
                options={[
                  { value: "auto", label: tr("conn.autoCommit"), title: tr("tabs.everyStatementTakesEffectSoon") },
                  { value: "manual", label: tr("conn.manualCommit"), title: tr("tabs.transactionStartsBeforeFirstStatemen") },
                ]}
              />
              <span className="text-xs text-muted-foreground">
                {tr("conn.defaultNewQueryTabsSwitch", { manualCommitDefaultProduction: cfg.manualCommit == null ? tr("conn.manualCommitDefaultProduction") : "" })}</span>
            </div>
          </>
        )}

        <div className="col-span-2 my-1 h-px bg-border" />

        {isSqlite ? (
          <>
            <Label className="text-right">{tr("conn.databaseFile")}</Label>
            <div className="flex gap-2">
              <Input
                ref={filePathInput}
                value={cfg.filePath ?? ""}
                placeholder={tr("conn.sqlitePathPlaceholder")}
                onChange={(e) => update({ filePath: e.target.value })}
                onBlur={(e) => {
                  // WebKit scrolls the field back to the start on blur; show the file name instead.
                  const el = e.currentTarget;
                  requestAnimationFrame(() => (el.scrollLeft = el.scrollWidth));
                }}
                title={cfg.filePath ?? undefined}
                className="font-mono text-xs"
              />
              <Button type="button" variant="secondary" onClick={() => void chooseFile()}>
                <FolderOpen />
                {tr("conn.choose")}</Button>
            </div>
          </>
        ) : cfg.kind === "redis" ? (
          <>
            <Label className="text-right">{tr("conn.mode")}</Label>
            <Segmented<"single" | RedisMode>
              value={topo?.mode ?? "single"}
              onChange={(m) => {
                const mode = m === "single" ? null : m;
                const next = redisTopology(cfg, mode);
                setNodesText(next?.nodes.join("\n") ?? "");
                update(
                  mode
                    ? { redis: next, host: null, port: null }
                    : { redis: null, host: cfg.host || topo?.nodes[0]?.replace(/:\d+$/, "") || "localhost", port: 6379 },
                );
              }}
              options={[
                { value: "single", label: tr("conn.standalone") },
                { value: "cluster", label: tr("conn.clusterOption"), title: tr("conn.connectAnyNodeRestCluster") },
                { value: "sentinel", label: tr("conn.sentinelOption"), title: tr("conn.sentinelsFindCurrentMasterReconnect") },
              ]}
            />

            {topo ? (
              <>
                <Label className="self-start pt-1.5 text-right">{topo.mode === "cluster" ? tr("conn.nodes") : tr("conn.sentinelAddresses")}</Label>
                <div className="flex flex-col gap-1">
                  <textarea
                    value={nodesText}
                    rows={3}
                    spellCheck={false}
                    placeholder={topo.mode === "cluster" ? "10.0.0.1:7000\n10.0.0.2:7000" : "10.0.0.1:26379\n10.0.0.2:26379\n10.0.0.3:26379"}
                    onChange={(e) => {
                      setNodesText(e.target.value);
                      update({ redis: { ...topo, nodes: splitNodes(e.target.value) } });
                    }}
                    className="w-full resize-none rounded-md border border-input-border bg-input px-2 py-1.5 font-mono text-xs text-foreground placeholder:text-faint-foreground focus:border-primary focus:ring-[3px] focus:ring-primary/20"
                  />
                  <span className="text-xs text-muted-foreground">
                    {topo.mode === "cluster"
                      ? tr("conn.oneHostPortPerLine", { cluster: REDIS_DEFAULT_PORT.cluster })
                      : tr("conn.oneHost", { sentinel: REDIS_DEFAULT_PORT.sentinel })}
                  </span>
                </div>
                {topo.mode === "sentinel" && (
                  <>
                    <Label className="text-right">{tr("conn.masterName")}</Label>
                    <Input
                      value={topo.masterName ?? ""}
                      placeholder={tr("conn.mymasterNameAfterSentinelMonitor")}
                      onChange={(e) => update({ redis: { ...topo, masterName: e.target.value || null } })}
                    />
                    <Label className="text-right">{tr("conn.sentinelPassword")}</Label>
                    <SecretField
                      value={sentinelPass.value}
                      touched={sentinelPass.touched}
                      onChange={(v) => setSentinelPass({ value: v, touched: true })}
                      stored={!!existing?.redis && existing.redis.mode === "sentinel"}
                      placeholder={tr("conn.optionalSentinelsOwnRequirepass")}
                    />
                  </>
                )}
                {topo.mode === "sentinel" && <div className="col-span-2 my-0.5 h-px bg-border" />}
              </>
            ) : (
              hostRow
            )}

            <Label className="text-right">{tr("conn.username")}</Label>
            <Input
              value={cfg.user ?? ""}
              placeholder={topo?.mode === "sentinel" ? tr("conn.optionalACLUserDataNodes") : tr("conn.optionalAcl")}
              onChange={(e) => update({ user: e.target.value || null })}
            />

            {passwordRow(topo?.mode === "sentinel" ? tr("conn.dataNodePassword") : tr("conn.password"))}

            {topo?.mode !== "cluster" && (
              <>
                <Label className="text-right">{tr("conn.defaultDatabase")}</Label>
                <div className="flex items-center gap-2">
                  <Input
                    className="w-20"
                    inputMode="numeric"
                    value={cfg.database ?? ""}
                    placeholder="0"
                    onChange={(e) => update({ database: e.target.value.replace(/\D/g, "") || null })}
                  />
                  <span className="text-xs text-muted-foreground">{tr("conn.newConsolesExpandingConnectionOpen")}</span>
                </div>
              </>
            )}

            <Label className="text-right">{tr("conn.separator")}</Label>
            <div className="flex items-center gap-2">
              <Input
                className="w-20 font-mono"
                value={cfg.keySeparator ?? ""}
                placeholder=":"
                onChange={(e) => update({ keySeparator: e.target.value || null })}
              />
              <span className="text-xs text-muted-foreground">{tr("conn.sidebarGroupsKeysIntoFolders")}</span>
            </div>
          </>
        ) : cfg.kind === "mongodb" ? (
          <>
            <Label className="text-right">{tr("conn.method")}</Label>
            <Segmented<"host" | "uri">
              value={mongoUri ? "uri" : "host"}
              onChange={(mode) => {
                if (mode === "uri" && !mongoUri) update({ uri: buildMongoUri(cfg) });
                if (mode === "host" && mongoUri) update({ ...(parseMongoUri(cfg.uri ?? "") ?? {}), uri: null });
              }}
              options={[
                { value: "host", label: tr("conn.hostPort") },
                { value: "uri", label: tr("conn.connectionString") },
              ]}
            />

            {mongoUri ? (
              <>
                <Label className="self-start pt-1.5 text-right">{tr("conn.connectionString")}</Label>
                <div className="flex flex-col gap-1">
                  <textarea
                    value={cfg.uri ?? ""}
                    rows={3}
                    spellCheck={false}
                    placeholder="mongodb://user@host:27017/?authSource=admin"
                    onChange={(e) => update({ uri: e.target.value })}
                    className="w-full resize-none rounded-md border border-input-border bg-input px-2 py-1.5 font-mono text-xs text-foreground placeholder:text-faint-foreground focus:border-primary focus:ring-[3px] focus:ring-primary/20"
                  />
                  <span className={cn("text-xs", uriHasPassword(cfg.uri) ? "text-warning" : "text-muted-foreground")}>
                    {uriHasPassword(cfg.uri)
                      ? tr("conn.connectionStringContainsPasswordTake")
                      : tr("conn.mongodbMongodbSrvSupportedEnter")}
                  </span>
                </div>
                {passwordRow()}
              </>
            ) : (
              <>
                {hostRow}
                <Label className="text-right">{tr("conn.username")}</Label>
                <Input
                  value={cfg.user ?? ""}
                  placeholder={tr("conn.leaveEmptyIfAuthenticationOff")}
                  onChange={(e) => update({ user: e.target.value || null })}
                />
                {passwordRow()}
                <Label className="text-right">{tr("conn.authDatabase")}</Label>
                <Input
                  value={cfg.authSource ?? ""}
                  placeholder="admin"
                  onChange={(e) => update({ authSource: e.target.value || null })}
                />
              </>
            )}

            <Label className="text-right">{tr("conn.defaultDatabasePlaceholder")}</Label>
            <Input
              value={cfg.database ?? ""}
              placeholder={tr("conn.optionalUsedNewQueries")}
              onChange={(e) => update({ database: e.target.value || null })}
            />

            {hasSystemDatabases({ appInfo }, cfg) && (
              <>
                <span />
                <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
                  <input
                    type="checkbox"
                    checked={!!cfg.showSystemDatabases}
                    onChange={(e) => update({ showSystemDatabases: e.target.checked })}
                    className="accent-primary"
                  />
                  {tr("conn.showSystemDatabasesSystemCollections", { systemDatabases: drivers.find((d) => d.kind === cfg.kind)?.systemDatabases.join(tr("common.listSep")) })}</label>
              </>
            )}
          </>
        ) : (
          <>
            {hostRow}

            <Label className="text-right">{tr("conn.username")}</Label>
            <Input value={cfg.user ?? ""} onChange={(e) => update({ user: e.target.value })} />

            {passwordRow()}

            <Label className="text-right">{cfg.kind === "mysql" ? tr("conn.defaultDatabasePlaceholder") : tr("tabs.database")}</Label>
            <Input
              value={cfg.database ?? ""}
              placeholder={cfg.kind === "postgres" ? "postgres" : tr("conn.optionalUsedNewQueries")}
              onChange={(e) => update({ database: e.target.value || null })}
            />

            {hasSystemDatabases({ appInfo }, cfg) && (
              <>
                <span />
                <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
                  <input
                    type="checkbox"
                    checked={!!cfg.showSystemDatabases}
                    onChange={(e) => update({ showSystemDatabases: e.target.checked })}
                    className="accent-primary"
                  />
                  {tr("conn.showSystemDatabasesSidebar", { systemDatabases: drivers.find((d) => d.kind === cfg.kind)?.systemDatabases.join(tr("common.listSep")) })}</label>
              </>
            )}
          </>
        )}
          </>
        )}
        <button type="submit" hidden />
      </form>

      {(test.state !== "idle" || error || (sshProblem && tab !== "ssh")) && (
        <div className="flex flex-col gap-2 px-5 pb-3">
          {error ? (
            <Notice tone="error" text={error} />
          ) : test.state === "testing" ? (
            <>
              <TestReportView report={test.report ?? null} running />
              {hints?.wakes && <Hint>{tr("project.neonWaking")}</Hint>}
            </>
          ) : test.state === "done" ? (
            <TestReportView
              report={test.report}
              running={false}
              target={{ config: effective, password: pwArg }}
              onUseSuggestion={(host) => update({ host })}
            />
          ) : test.state === "error" ? (
            <Notice tone="error" text={test.text} />
          ) : null}
          {sshProblem && tab !== "ssh" && !error && (
            <button type="button" className="w-fit text-left" onClick={() => setTab("ssh")}>
              <Hint tone="warning">{sshProblem}</Hint>
            </button>
          )}
        </div>
      )}

      <DialogFooter>
        {existing && (
          <Button
            variant="ghost"
            onClick={() => {
              onDone();
              useTabs.getState().openHealth(existing.id);
            }}
          >
            <Stethoscope />
            {tr("health.menuItem")}
          </Button>
        )}
        {existing && existing.kind !== "redis" && (
          <Button
            variant="ghost"
            onClick={() => {
              onDone();
              useTabs.getState().openQa(existing.id);
            }}
          >
            <MessagesSquare />
            {tr("qa.menuItem")}
          </Button>
        )}
        <Button
          variant="secondary"
          className="mr-auto"
          onClick={() => void runTest()}
          disabled={!canSave || test.state === "testing"}
        >
          {test.state === "testing" && <Loader2 className="animate-spin" />}
          {tr("conn.testConnection")}</Button>
        <Button variant="secondary" onClick={onDone}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={() => void save()} disabled={!canSave || saving}>
          {saving && <Loader2 className="animate-spin" />}
          {existing ? tr("tabs.save") : tr("conn.saveConnect")}
        </Button>
      </DialogFooter>
    </DialogContent>
  );
}
