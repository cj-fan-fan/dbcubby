import { BookUser, ChevronDown, Plus, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { api } from "@/lib/api";
import type { AgentStatus, ConnectionConfig, SshAuth, SshConfig, SshConfigHosts, SshHop, SshHostEntry } from "@/lib/types";
import { cn } from "@/lib/utils";
import { WINDOWS } from "@/lib/platform";

import { FileField, Hint, Row, Segmented, tildePath, Toggle } from "./formBits";
import { tr } from "@/i18n";

export interface Secret {
  value: string;
  touched: boolean;
}

export const NO_SECRET: Secret = { value: "", touched: false };

export function defaultSsh(): SshConfig {
  return { enabled: false, host: "", port: 22, user: "", auth: "password", keyFile: null, jumps: [], alias: null };
}

const AUTH_OPTIONS: { value: SshAuth; label: string }[] = [
  { value: "password", get label() { return tr("conn.password"); } },
  { value: "key", get label() { return tr("conn.privateKey"); } },
  { value: "agent", label: "ssh-agent" },
];

const KEY_FILTERS = [
  { get name() { return tr("conn.privateKey"); }, extensions: ["*"] },
  { name: "PEM", extensions: ["pem", "key"] },
];

function hopText(h: { host: string; port?: number | null; user?: string | null }) {
  return `${h.user ? `${h.user}@` : ""}${h.host || "?"}${h.port && h.port !== 22 ? `:${h.port}` : ""}`;
}

/** `~/.ssh/config` entry → hop fields. No identity file: the agent (what ssh would try). */
function hopFrom(e: { host: string; port: number; user: string | null; identityFile: string | null }): SshHop {
  return {
    host: e.host,
    port: e.port,
    user: e.user ?? "",
    auth: e.identityFile ? "key" : "agent",
    keyFile: e.identityFile,
  };
}

export function SshTab({
  cfg,
  editing,
  setSsh,
  secret,
  setSecret,
  jumpSecrets,
  setJumpSecrets,
}: {
  cfg: ConnectionConfig;
  /** Editing a saved profile (secrets may be stored). */
  editing: boolean;
  setSsh: (patch: Partial<SshConfig>) => void;
  secret: Secret;
  setSecret: (s: Secret) => void;
  jumpSecrets: Secret[];
  setJumpSecrets: (s: Secret[]) => void;
}) {
  const ssh = cfg.ssh ?? defaultSsh();
  const jumps = ssh.jumps ?? [];
  const usesAgent = ssh.auth === "agent" || jumps.some((j) => j.auth === "agent");
  const agentHost = ssh.auth === "agent" ? ssh.host : (jumps.find((j) => j.auth === "agent")?.host ?? "");
  const agent = useAgentStatus(usesAgent && ssh.enabled, ssh.alias || agentHost);
  const topo = cfg.kind === "redis" ? cfg.redis : null;
  const target = topo
    ? `${topo.nodes[0] ?? (topo.mode === "cluster" ? tr("conn.clusterNodes") : tr("conn.sentinels"))}${topo.nodes.length > 1 ? tr("conn.others") : ""}`
    : cfg.uri
      ? null
      : `${cfg.host || "localhost"}${cfg.port ? `:${cfg.port}` : ""}`;
  const srv = cfg.kind === "mongodb" && /^mongodb\+srv:\/\//i.test(cfg.uri?.trim() ?? "");

  const applyEntry = (e: SshHostEntry) => {
    setSsh({
      alias: e.alias,
      ...hopFrom(e),
      jumps: e.jumps.map(hopFrom),
      keepaliveSecs: e.keepaliveSecs ?? ssh.keepaliveSecs ?? null,
    });
    // Different servers: secrets typed for the old ones do not apply.
    setSecret({ value: "", touched: true });
    setJumpSecrets(e.jumps.map(() => ({ value: "", touched: true })));
  };

  const setJump = (i: number, patch: Partial<SshHop>) =>
    setSsh({ jumps: jumps.map((j, k) => (k === i ? { ...j, ...patch } : j)), alias: null });
  const addJump = () => {
    setSsh({ jumps: [...jumps, { host: "", port: 22, user: ssh.user, auth: ssh.auth === "password" ? "password" : ssh.auth, keyFile: ssh.keyFile ?? null }], alias: null });
    setJumpSecrets([...jumpSecrets, { value: "", touched: true }]);
  };
  const removeJump = (i: number) => {
    setSsh({ jumps: jumps.filter((_, k) => k !== i), alias: null });
    // Stored secrets are kept by position: the ones after the removed hop must be re-entered.
    setJumpSecrets(jumps.filter((_, k) => k !== i).map((_, k) => (k < i ? (jumpSecrets[k] ?? NO_SECRET) : { value: "", touched: true })));
  };

  return (
    <div className="grid grid-cols-[92px_1fr] items-center gap-x-3 gap-y-2.5">
      <Row label={tr("conn.sshTunnel")}>
        <div className="flex items-center gap-2.5">
          <Toggle checked={ssh.enabled} onChange={(enabled) => setSsh({ enabled })} label={tr("conn.sshTunnel")} />
          <span className="text-xs text-muted-foreground">
            {ssh.enabled ? tr("conn.connectDatabaseThroughSSHServer") : tr("conn.offConnectDatabaseDirectly")}
          </span>
        </div>
      </Row>

      {ssh.enabled && topo && (
        <>
          <span />
          <Hint>
            {tr("conn.eachNodeForwardedThroughSSH", { mode: topo.mode === "cluster" ? tr("conn.clusterMode") : tr("conn.sentinelMode") })}</Hint>
        </>
      )}

      {ssh.enabled && (
        <>
          <Row label={tr("conn.from")}>
            <AliasPicker current={ssh.alias ?? null} onPick={applyEntry} />
          </Row>

          <Row label={tr("conn.sshHost")}>
            <div className="flex gap-2">
              <Input
                value={ssh.host}
                placeholder="bastion.example.com"
                onChange={(e) => setSsh({ host: e.target.value.trim(), alias: null })}
              />
              <span className="shrink-0 self-center text-xs font-medium text-muted-foreground">{tr("conn.port")}</span>
              <Input
                className="w-16"
                inputMode="numeric"
                value={ssh.port ?? ""}
                placeholder="22"
                onChange={(e) => {
                  const n = Number.parseInt(e.target.value, 10);
                  setSsh({ port: Number.isFinite(n) ? Math.min(65535, Math.max(0, n)) : null, alias: null });
                }}
              />
            </div>
          </Row>

          <Row label={tr("conn.username")}>
            <Input
              value={ssh.user}
              placeholder={tr("conn.emptyCurrentMacOSUsername")}
              onChange={(e) => setSsh({ user: e.target.value.trim(), alias: null })}
            />
          </Row>

          <HopAuthRows
            hop={ssh}
            editing={editing}
            onChange={(p) => {
              if (p.auth && p.auth !== ssh.auth) setSecret({ value: "", touched: true });
              setSsh({ ...p, alias: null });
            }}
            secret={secret}
            setSecret={setSecret}
            agent={agent}
          />

          <Row label={tr("conn.jumpHosts")} top>
            <div className="flex flex-col gap-2">
              {jumps.map((j, i) => (
                <div key={i} className="rounded-md border border-border bg-muted/40 px-2.5 pt-2 pb-2.5">
                  <div className="mb-1.5 flex items-center justify-between text-xs">
                    <span className="font-medium text-muted-foreground">
                      {tr("conn.jumpHost", { index: i + 1, firstNote: i === 0 ? tr("conn.macConnectsFirst") : "" })}
                    </span>
                    <button
                      type="button"
                      title={tr("conn.removeJumpHost")}
                      onClick={() => removeJump(i)}
                      className="rounded p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground"
                    >
                      <X className="size-3.5" />
                    </button>
                  </div>
                  <div className="grid grid-cols-[64px_1fr] items-center gap-x-2 gap-y-2">
                    <span className="text-right text-xs font-medium text-muted-foreground">{tr("conn.host")}</span>
                    <div className="flex gap-2">
                      <Input value={j.host} placeholder="jump.example.com" onChange={(e) => setJump(i, { host: e.target.value.trim() })} />
                      <Input
                        className="w-16"
                        inputMode="numeric"
                        value={j.port ?? ""}
                        placeholder="22"
                        onChange={(e) => {
                          const n = Number.parseInt(e.target.value, 10);
                          setJump(i, { port: Number.isFinite(n) ? Math.min(65535, Math.max(0, n)) : null });
                        }}
                      />
                    </div>
                    <span className="text-right text-xs font-medium text-muted-foreground">{tr("conn.username")}</span>
                    <Input value={j.user} placeholder={tr("conn.emptyCurrentMacOSUsername")} onChange={(e) => setJump(i, { user: e.target.value.trim() })} />
                    <HopAuthRows
                      compact
                      hop={j}
                      editing={editing}
                      onChange={(p) => {
                        if (p.auth && p.auth !== j.auth) {
                          setJumpSecrets(jumps.map((_, k) => (k === i ? { value: "", touched: true } : (jumpSecrets[k] ?? NO_SECRET))));
                        }
                        setJump(i, p);
                      }}
                      secret={jumpSecrets[i] ?? NO_SECRET}
                      setSecret={(s) => setJumpSecrets(jumps.map((_, k) => (k === i ? s : (jumpSecrets[k] ?? NO_SECRET))))}
                      agent={agent}
                    />
                  </div>
                </div>
              ))}
              <Button type="button" variant="secondary" className="w-fit" onClick={addJump}>
                <Plus />
                {tr("conn.addJumpHost")}</Button>
            </div>
          </Row>

          <Row label={tr("conn.route")} top>
            <div className="selectable pt-0.5 font-mono text-[11.5px] leading-relaxed text-muted-foreground">
              {/* Wrap between hops, never inside one. */}
              {[tr("conn.mac"), ...[...jumps, ssh].map(hopText), target ?? tr("conn.hostConnectionString")].map((part, i) => (
                <span key={i} className="inline-block break-all">
                  {i > 0 && <span className="px-1">→</span>}
                  {part}
                </span>
              ))}
            </div>
          </Row>

          {cfg.kind === "mongodb" && (
            <>
              <span />
              {srv ? (
                <Hint tone="danger">
                  {tr("conn.mongodbSrv")}</Hint>
              ) : (
                <Hint>{tr("conn.throughSSHTunnelConnectionGoes")}</Hint>
              )}
            </>
          )}
        </>
      )}
    </div>
  );
}

function HopAuthRows({
  hop,
  onChange,
  secret,
  setSecret,
  agent,
  editing,
  compact,
}: {
  hop: SshHop;
  onChange: (p: Partial<SshHop>) => void;
  secret: Secret;
  setSecret: (s: Secret) => void;
  agent: AgentStatus | null;
  editing: boolean;
  compact?: boolean;
}) {
  const label = (text: string) => (
    <span className={cn("text-right font-medium text-muted-foreground", compact ? "text-[11.5px]" : "text-xs")}>{text}</span>
  );
  const keepHint = editing && !secret.touched;
  return (
    <>
      {label(tr("conn.authentication"))}
      <Segmented<SshAuth> value={hop.auth} onChange={(auth) => onChange({ auth })} options={AUTH_OPTIONS} />
      {hop.auth === "password" && (
        <>
          {label(tr("conn.password"))}
          <Input
            type="password"
            value={secret.value}
            placeholder={keepHint ? tr("conn.leaveEmptyKeepSavedOne") : tr("conn.sshLoginPassword")}
            onChange={(e) => setSecret({ value: e.target.value, touched: true })}
          />
        </>
      )}
      {hop.auth === "key" && (
        <>
          {label(tr("conn.privateKeyFile"))}
          <FileField
            value={hop.keyFile}
            onChange={(keyFile) => onChange({ keyFile })}
            placeholder={WINDOWS ? "%USERPROFILE%\\.ssh\\id_ed25519" : "~/.ssh/id_ed25519"}
            title={tr("conn.chooseSSHPrivateKey")}
            filters={KEY_FILTERS}
            defaultPath="~/.ssh"
          />
          {label(tr("conn.passphrase"))}
          <Input
            type="password"
            value={secret.value}
            placeholder={keepHint ? tr("conn.leaveEmpty") : tr("conn.leaveEmptyIfKeyHas")}
            onChange={(e) => setSecret({ value: e.target.value, touched: true })}
          />
        </>
      )}
      {hop.auth === "agent" && (
        <>
          <span />
          <AgentLine status={agent} />
        </>
      )}
    </>
  );
}

function AgentLine({ status }: { status: AgentStatus | null }) {
  if (!status) return <span className="text-xs text-muted-foreground">{tr("conn.checkingSshAgent")}</span>;
  if (status.available) {
    const src = status.source === "launchctl" || status.source === "windows_pipe" ? tr("conn.launchd") : status.source === "ssh_config" ? tr("conn.identityAgentSshConfig") : "";
    return (
      <span className="flex items-center gap-1.5 text-xs text-success" title={status.socket ?? undefined}>
        <span className="size-1.5 shrink-0 rounded-full bg-success" />
        {status.message}
        {src}
      </span>
    );
  }
  return (
    <Hint tone="warning">
      {status.message}
      {status.hint && <span className="block text-muted-foreground">{status.hint}</span>}
    </Hint>
  );
}

function useAgentStatus(active: boolean, host: string): AgentStatus | null {
  const [status, setStatus] = useState<AgentStatus | null>(null);
  useEffect(() => {
    if (!active) return;
    let alive = true;
    const t = setTimeout(() => {
      api
        .sshAgentStatus(host || null)
        .then((s) => alive && setStatus(s))
        .catch(() => alive && setStatus(null));
    }, 250);
    return () => {
      alive = false;
      clearTimeout(t);
    };
  }, [active, host]);
  return active ? status : null;
}

/** Picks a `Host` alias of ~/.ssh/config (read only) and fills the fields from it. */
function AliasPicker({ current, onPick }: { current: string | null; onPick: (e: SshHostEntry) => void }) {
  const [open, setOpen] = useState(false);
  const [data, setData] = useState<SshConfigHosts | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    api
      .sshConfigHosts()
      .then(setData)
      .catch((e) => setFailed(String(e?.message ?? e)));
  }, []);

  useEffect(() => {
    if (!open) return;
    const close = (e: MouseEvent) => {
      if (!box.current?.contains(e.target as Node)) setOpen(false);
    };
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        setOpen(false);
      }
    };
    document.addEventListener("mousedown", close);
    document.addEventListener("keydown", esc, true);
    return () => {
      document.removeEventListener("mousedown", close);
      document.removeEventListener("keydown", esc, true);
    };
  }, [open]);

  const hosts = data?.hosts ?? [];
  const shortPath = data ? tildePath(data.path) : WINDOWS ? ".ssh\\config" : "~/.ssh/config";

  return (
    <div ref={box} className="relative flex items-center gap-2">
      <Button type="button" variant="secondary" onClick={() => setOpen((o) => !o)} disabled={!data || hosts.length === 0}>
        <BookUser />
        {current ? tr("conn.alias", { current }) : tr("conn.chooseSshConfig")}
        <ChevronDown className="opacity-60" />
      </Button>
      <span className="truncate text-xs text-muted-foreground">
        {failed
          ? tr("conn.couldntRead", { failed })
          : !data
            ? tr("conn.readingMenu")
            : !data.exists
              ? tr("conn.notFound", { shortPath })
              : hosts.length === 0
                ? tr("conn.noUsableAliases", { shortPath })
                : tr("conn.aliasesReadOnlyNeverChanged", { hostsCount: hosts.length })}
      </span>
      {open && (
        <div className="absolute top-8 left-0 z-50 max-h-64 w-[420px] overflow-y-auto rounded-lg border border-border bg-popover p-1 shadow-lg">
          {hosts.map((h) => (
            <button
              type="button"
              key={h.alias}
              onClick={() => {
                onPick(h);
                setOpen(false);
              }}
              className={cn(
                "flex w-full flex-col items-start rounded-md px-2 py-1.5 text-left hover:bg-hover",
                current === h.alias && "bg-selection",
              )}
            >
              <span className="text-[13px] font-medium">{h.alias}</span>
              <span className="w-full truncate font-mono text-[11px] text-muted-foreground">
                {hopText(h)}
                {h.jumps.length > 0 && tr("conn.via", { jumps: h.jumps.map((j) => j.name).join(" → ") })}
                {h.identityFile && ` · ${h.identityFile.replace(/^\/Users\/[^/]+/, "~")}`}
              </span>
              {h.proxyCommand && (
                <span className="text-[11px] text-warning">{tr("conn.usesProxyCommandDBClientDoesnt")}</span>
              )}
            </button>
          ))}
          <div className="border-t border-border px-2 pt-1.5 pb-1 text-[11px] text-faint-foreground">{tr("conn.readOnly", { shortPath })}</div>
        </div>
      )}
    </div>
  );
}
