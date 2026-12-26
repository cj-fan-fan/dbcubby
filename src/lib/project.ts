// Project folders and pasted connection strings (1.11.0): types and commands of
// src-tauri/src/commands/project.rs. Passwords found in a project never come here: an item
// only says `hasPassword`, and creating its connection is done by id in the backend.
import { invoke } from "@/lib/invoke";

import type { ConnectionConfig, DbError, DbKind, Environment, SslMode } from "@/lib/types";
import { tr } from "@/i18n";

export type Provider = "supabase" | "neon" | "planetScale" | "railway" | "render" | "upstash" | "atlas" | "cockroach";
export type Endpoint = "direct" | "sessionPooler" | "transactionPooler" | "publicProxy" | "internal";

export interface ProviderInfo {
  provider: Provider;
  endpoint: Endpoint;
  tls: "verifyFull" | "requireOnly" | null;
  ipv6Only: boolean;
}

export type Framework = "env" | "prisma" | "drizzle" | "supabase" | "knex" | "django" | "rails" | "sqlite";

export interface SourceRef {
  framework: Framework;
  file: string;
  line: number | null;
  key: string | null;
}

export type FoundStatus = "ready" | "template" | "unresolved" | "unsupported";
export type ProblemCode =
  | "unreadableValue"
  | "varNotSet"
  | "varNotAllowed"
  | "refersToOtherVars"
  | "unterminatedQuote"
  | "notConnectionString"
  | "unknownType"
  | "supabaseProjectOnly"
  | "missingHost"
  | "fileMissing"
  | "internalOnly"
  | "valueTooLong"
  | "fileTooComplex"
  | "fileTimedOut"
  | "varNotSetForEnv";

export interface Problem {
  code: ProblemCode;
  file: string;
  line: number | null;
  name: string | null;
}

export type Signal =
  | "fileName"
  | "varName"
  | "section"
  | "localHost"
  | "sqliteInProject"
  | "remoteHost"
  | "serviceName"
  | "devNameRemoteHost"
  | "testNameRemoteHost"
  | "unclear";

export interface Reason {
  signal: Signal;
  value: string;
  pointsTo: Environment;
}

export type ParamEffect = "used" | "ignored" | "unknown";
export interface ParamNote {
  name: string;
  value: string | null;
  effect: ParamEffect;
}

export type ParseNote =
  | "extraHostsIgnored"
  | "pgBouncerFlag"
  | "prismaSchema"
  | "relativePath"
  | "cockroach"
  | "placeholderPassword"
  | "unixSocket"
  | "jdbc"
  | "driverSuffix";

export interface FoundView {
  id: string;
  sourceKey: string;
  kind: DbKind | null;
  sources: SourceRef[];
  host: string | null;
  port: number | null;
  user: string | null;
  database: string | null;
  filePath: string | null;
  hasPassword: boolean;
  sslMode: SslMode | null;
  provider: ProviderInfo | null;
  transactionPool: boolean;
  environment: Environment;
  reasons: Reason[];
  status: FoundStatus;
  problems: Problem[];
  params: ParamNote[];
  notes: ParseNote[];
  unsupported: string | null;
  cockroach: boolean;
  masked: string | null;
  existing: { id: string; name: string } | null;
  change: {
    connId: string;
    connName: string;
    addressChanged: boolean;
    passwordChanged: boolean;
    environmentFrom: Environment;
    /** This scan judges stricter: the update upgrades unless the owner keeps the old one. */
    environmentTo: Environment | null;
    /** The owner changed the environment by hand since the scan last judged it. */
    manualEnvironment: boolean;
  } | null;
}

export interface ProjectScan {
  scanId: string;
  root: string;
  name: string;
  found: FoundView[];
  skipped: { file: string; reason: "tooLarge" | "linkOutsideProject" }[];
  stats: { entries: number; filesRead: number; elapsedMs: number; truncated: boolean };
  remembered: boolean;
}

export interface ProjectRecord {
  path: string;
  name: string;
  links: { connId: string; sourceKey: string }[];
  openedAt: number;
}

export interface Hints {
  provider: ProviderInfo | null;
  recommendedSsl: SslMode | null;
  transactionPool: boolean;
  transactionPoolAuto: boolean;
  wakes: boolean;
}

export interface ParsedView {
  kind: DbKind;
  host: string | null;
  port: number | null;
  extraHosts: string[];
  user: string | null;
  hasPassword: boolean;
  database: string | null;
  sslMode: SslMode | null;
  filePath: string | null;
  uri: string | null;
  params: ParamNote[];
  notes: ParseNote[];
  masked: string;
}

export interface Pasted {
  config: ConnectionConfig | null;
  password: string | null;
  parsed: ParsedView | null;
  hints: Hints | null;
  failure: "notRecognized" | "unsupported" | "malformed" | "unencodedChars" | null;
  scheme: string | null;
}

export type DiagnosisCategory =
  | "auth"
  | "poolerTenant"
  | "hostNotFound"
  | "supabasePaused"
  | "refused"
  | "timeout"
  | "ipv6Unreachable"
  | "sslRequired"
  | "sslOrAllowList"
  | "databaseNotFound"
  | "tooManyConnections"
  | "internalHost";

export type AllowListPlace =
  | "supabaseNetworkRestrictions"
  | "neonIpAllow"
  | "planetScalePassword"
  | "renderAccessControl"
  | "upstashAllowlist"
  | "atlasNetworkAccess";

export interface Diagnosis {
  category: DiagnosisCategory;
  kind: DbKind;
  provider: Provider | null;
  endpoint: Endpoint | null;
  host: string | null;
  port: number | null;
  local: boolean;
  suggestion: string | null;
  allowList: AllowListPlace | null;
  /** sslOrAllowList: SSL is the likelier cause (the provider requires it), told first. */
  sslFirst: boolean;
  docs: string | null;
  timeoutSecs: number;
  technical: string;
}

export const projectApi = {
  scan: (scanId: string, path: string) => invoke<ProjectScan>("project_scan", { scanId, path }),
  cancel: (scanId: string) => invoke<void>("project_scan_cancel", { scanId }),
  forget: (scanId: string) => invoke<void>("project_scan_forget", { scanId }),
  pathKind: (path: string) => invoke<PathKind>("project_path_kind", { path }),
  create: (scanId: string, items: { id: string; name: string; environment: Environment }[]) =>
    invoke<ConnectionConfig[]>("project_create", { scanId, items }),
  update: (scanId: string, items: string[], connIds: string[], keepEnvironment: string[]) =>
    invoke<ConnectionConfig[]>("project_update", { scanId, items, connIds, keepEnvironment }),
  list: () => invoke<ProjectRecord[]>("project_list"),
  remove: (path: string) => invoke<void>("project_remove", { path }),
  parse: (text: string) => invoke<Pasted>("parse_connection_string", { text }),
  hints: (kind: DbKind, host: string | null, port: number | null, sslMode: SslMode | null, transactionPool: boolean | null) =>
    invoke<Hints>("connection_hints", { kind, host, port, sslMode, transactionPool }),
  diagnose: (error: DbError, target: { id?: string; config?: ConnectionConfig; password?: string | null }) =>
    invoke<Diagnosis | null>("diagnose_connection_error", {
      id: target.id ?? null,
      config: target.config ?? null,
      password: target.password ?? null,
      error: { message: error.message, detail: error.detail ?? null, code: error.code ?? null },
    }),
};

/** Display names (brands are not translated). */
export const PROVIDER_NAMES: Record<Provider, string> = {
  supabase: "Supabase",
  neon: "Neon",
  planetScale: "PlanetScale",
  railway: "Railway",
  render: "Render",
  upstash: "Upstash",
  atlas: "MongoDB Atlas",
  cockroach: "CockroachDB",
};

/** 「my-app · 开发 · PostgreSQL」 */
export function autoConnName(project: string, env: Environment, kindName: string): string {
  const envName = env === "prod" ? tr("project.envProd") : env === "test" ? tr("project.envTest") : tr("project.envDev");
  return `${project} · ${envName} · ${kindName}`;
}

/** Text that looks like a connection string (for the paste listener; the backend decides). */
/**
 * 新手界面 (1.15.0): what is wrong with a string whose type is recognized but
 * that isn't a usable connection string — the port isn't a number, or there is no host — so the
 * note says that instead of "this doesn't look like a connection string". `null`: nothing
 * specific to say (the type isn't recognized, or the string looks fine).
 */
export function pasteProblem(text: string): { kind: "port"; port: string } | { kind: "host" } | null {
  const t = text.trim();
  if (!knownScheme(t)) return null;
  const authority = t.slice(t.indexOf("://") + 3).split(/[/?#]/)[0] ?? "";
  // An @ later in the string but not in the part read as the host: a password with an
  // unencoded / ? or #. What looks like a port may be part of the password: never shown (the
  // backend's own answer is used instead).
  if (!authority.includes("@") && t.includes("@")) return null;
  const hosts = authority.slice(authority.lastIndexOf("@") + 1);
  if (hosts === "") return /[?&]host=[^&]/i.test(t) ? null : { kind: "host" };
  for (const h of hosts.split(",")) {
    if (h === "" || h.startsWith(":")) return { kind: "host" };
    // host:port (a bracketed IPv6 address keeps its own colons).
    const port = h.startsWith("[") ? h.slice(h.indexOf("]") + 1).replace(/^:/, "") : h.includes(":") ? h.slice(h.lastIndexOf(":") + 1) : "";
    if (port !== "" && !/^\d+$/.test(port)) {
      // No @: `postgres://user:pass` is likelier a user and a password with the host missing,
      // and a password is never shown. Only localhost or an IP address surely has a bad port.
      const host = h.slice(0, h.lastIndexOf(":"));
      if (!authority.includes("@") && !hosts.includes(",") && !/^(localhost|\[.*|[\d.]+)$/i.test(host)) return host.includes(".") ? null : { kind: "host" };
      return { kind: "port", port: port.slice(0, 20) };
    }
  }
  return null;
}

/** A connection string of a type DBCubby connects to (`postgres://`, `redis://`…). */
export function knownScheme(text: string): boolean {
  return /^(jdbc:)?(postgres|postgresql|mysql|mariadb|mongodb|mongodb\+srv|redis|rediss|valkey|valkeys|cockroachdb)(\+[a-z0-9]+)?:\/\//i.test(text.trim());
}

export function looksLikeConnectionString(text: string): boolean {
  const t = text.trim();
  if (!t || t.length > 4096 || t.includes("\n")) return false;
  if (/^(jdbc:)?[a-z][a-z0-9+.-]*:\/\//i.test(t)) {
    if (/^(jdbc:)?(sqlite|file):/i.test(t)) return true;
    if (!/^(jdbc:)?(postgres|postgresql|mysql|mariadb|mongodb|mongodb\+srv|redis|rediss|valkey|valkeys|cockroachdb)(\+[a-z0-9]+)?:\/\//i.test(t)) return false;
    // A host is needed: every one in a list non-empty (`mongodb://,` is not a string).
    const authority = t.slice(t.indexOf("://") + 3).split(/[/?#]/)[0];
    const hosts = authority.slice(authority.lastIndexOf("@") + 1);
    // `postgresql:///db?host=/var/run/postgresql`: the socket is in the query.
    if (hosts === "") return /[?&]host=[^&]/i.test(t);
    return hosts.split(",").every((h) => /^(\[[0-9a-f:.]+\]|[^:\s[\]]+)(:\d*)?$/i.test(h));
  }
  if (/^(sqlite|file):/i.test(t)) return true;
  // libpq key=value
  return /(^|\s)host=\S+/.test(t) && /(^|\s)(dbname|user|port)=\S+/.test(t);
}

/** What a dropped or chosen path is (1.11.0). */
export type PathKind = "folder" | "tooBroad" | "personal" | "sqlite" | "other";

/** Display names of the types the backend reports as unsupported. */
export const UNSUPPORTED_NAMES: Record<string, string> = {
  sqlserver: "SQL Server",
  mssql: "SQL Server",
  libsql: "Turso / libSQL",
  oracle: "Oracle",
  firebase: "Firebase",
  d1: "Cloudflare D1",
  clickhouse: "ClickHouse",
  cassandra: "Cassandra",
};

/** A Neon address (mirrors `providers::wakes_on_connect`): the compute may be waking up. */
export function wakesOnConnect(kind: string, host: string | null | undefined): boolean {
  const h = (host ?? "").trim().toLowerCase().replace(/\.$/, "");
  return kind === "postgres" && /(^|\.)neon\.(tech|build)$/.test(h);
}
