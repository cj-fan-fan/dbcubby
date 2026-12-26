// Database health check (1.13.0): the words for each finding — title, what can happen, how
// to fix it, evidence — made from the check code and its structured facts in the UI language.
// The same functions write the "Copy for Your AI" text and the Markdown export. Their input
// has no passwords, keys or sampled values (the backend never sends any); for AI the
// connection's own account name, server addresses and bind settings are left out as well.
import { tr } from "@/i18n";
import { ago } from "@/lib/agentText";
import {
  type CheckResult,
  type Compared,
  type Finding,
  type FixPlan,
  type Reason,
  type Run,
  type Target,
  fact,
  factList,
  factNum,
  factStr,
  levelOf,
} from "@/lib/health";
import type { DbKind } from "@/lib/types";
import { formatCount, formatDuration, formatTime } from "@/lib/utils";

export interface Ctx {
  kind: DbKind | null;
  /** For AI: leave out account names, addresses and bind settings. */
  forAi?: boolean;
  /** Formats a name put into a sentence (Markdown escapes it). */
  name?: (s: string) => string;
}

export interface Described {
  title: string;
  consequence: string[];
  fix: string[];
  evidence: string[];
  where: string;
}

const DB_NAMES: Record<DbKind, string> = { postgres: "PostgreSQL", mysql: "MySQL", sqlite: "SQLite", mongodb: "MongoDB", redis: "Redis" };

/** Sentences side by side: a space between them, none after full-width punctuation
 * (「删掉。这张表」, not 「删掉。 这张表」). */
// Full-width sentence-ending punctuation, as code points so the source stays ASCII.
const FULL_WIDTH_END = new Set([0x3002, 0xff01, 0xff1f, 0xff1b, 0xff1a, 0xff0c, 0x3001, 0xff09, 0x300d, 0x300f]);

export function sentences(parts: string[]): string {
  return parts.reduce(
    (acc, x) => (acc === "" ? x : FULL_WIDTH_END.has(acc.charCodeAt(acc.length - 1)) ? acc + x : `${acc} ${x}`),
    "",
  );
}

export function dbName(kind: DbKind | null): string {
  return kind ? DB_NAMES[kind] : "";
}

function nm(ctx: Ctx, s: string): string {
  return ctx.name ? ctx.name(s) : s;
}

/** `schema.table` (the schema left out when it is public or MySQL's own database). */
export function tableName(t: Target, kind: DbKind | null): string {
  if (!t.table) return t.object ?? "";
  const schema = t.schema && t.schema !== "public" && kind === "postgres" ? `${t.schema}.` : "";
  return `${schema}${t.table}`;
}

/** Checks whose target setting is an account name (left out for AI). */
const ACCOUNT_CHECKS = new Set(["superuser_account", "empty_password_account"]);

export function whereText(t: Target, hideSetting = false): string {
  const parts: string[] = [];
  if (t.file) parts.push(t.line ? `${t.file}:${t.line}` : t.file);
  if (t.table) parts.push([t.schema, t.table, t.column].filter(Boolean).join("."));
  else if (t.object) parts.push([t.schema, t.object].filter(Boolean).join("."));
  if (t.table && t.object) parts.push(t.object);
  if (t.setting && !hideSetting) parts.push(t.line && !t.file ? `${t.setting}:${t.line}` : t.setting);
  return parts.join(" · ");
}

function who(role: string | undefined): string {
  return role === "anon" ? tr("health.whoAnon") : tr("health.whoAuthenticated");
}

function cmd(c: string | undefined): string {
  switch (c) {
    case "SELECT":
      return tr("health.cmdSelect");
    case "INSERT":
      return tr("health.cmdInsert");
    case "UPDATE":
      return tr("health.cmdUpdate");
    case "DELETE":
      return tr("health.cmdDelete");
    default:
      return tr("health.cmdAll");
  }
}

function piiKind(k: string | undefined): string {
  return k === "id_number" ? tr("health.kindIdNumber") : k === "bank_card" ? tr("health.kindBankCard") : tr("health.kindPhone");
}

function reach(r: string | undefined): string | null {
  switch (r) {
    case "public":
      return tr("health.reachPublic");
    case "private":
      return tr("health.reachPrivate");
    case "local":
      return tr("health.reachLocal");
    case "tunnel":
      return tr("health.reachTunnel");
    default:
      return null;
  }
}

const list = (xs: string[]) => xs.join(", ");

/** The four parts of a finding. */
export function describe(f: Finding, ctx: Ctx): Described {
  const kind = ctx.kind;
  const t = f.target;
  const table = nm(ctx, tableName(t, kind));
  const column = nm(ctx, [tableName(t, kind), t.column].filter(Boolean).join("."));
  const ev: string[] = [];
  const out = (title: string, consequence: string[], fix: string[]): Described => ({ title, consequence, fix, evidence: ev, where: whereText(t, !!ctx.forAi && ACCOUNT_CHECKS.has(f.check)) });
  const privileges = () => {
    for (const role of ["anon", "authenticated"]) {
      const p = factList(f, role);
      if (p.length) ev.push(tr("health.ev_privileges", { role, privileges: list(p) }));
    }
  };
  const projectSource = () => {
    const s = factStr(f, "projectSource");
    if (s) ev.push(tr("health.ev_projectSource", { source: nm(ctx, s) }));
  };

  switch (f.check) {
    case "rls_disabled": {
      privileges();
      const ownerRole = factStr(f, "ownerRole");
      const foreign = !!fact(f, "foreign");
      // Owned by an API role with RLS on (FORCE missing) or off as well.
      const ownerOff = !!ownerRole && fact(f, "rlsOn") === false;
      if (foreign) ev.push(tr("health.ev_foreign"));
      else if (ownerRole) ev.push(tr(ownerOff ? "health.ev_ownerRoleOff" : "health.ev_ownerRole", { role: ownerRole }));
      else ev.push(tr("health.ev_rlsOff"));
      // Policies already there, only RLS off.
      const policies = factNum(f, "policies");
      if (policies && !foreign) ev.push(tr("health.ev_policiesRlsOff", { count: policies }));
      const cols = (key: string) => list(factList(f, key).map((c) => nm(ctx, c)));
      if (factList(f, "anonColumns").length) ev.push(tr("health.ev_anonColumns", { columns: cols("anonColumns") }));
      if (factList(f, "anonWriteColumns").length) ev.push(tr("health.ev_anonWriteColumns", { columns: cols("anonWriteColumns") }));
      const emails = factList(f, "emailColumns");
      if (emails.length) ev.push(tr("health.ev_emailColumns", { columns: list(emails.map((e) => nm(ctx, e))) }));
      const owner = factStr(f, "ownerColumn");
      if (owner) ev.push(tr("health.ev_ownerColumn", { column: nm(ctx, owner) }));
      if (fact(f, "authUid") === false) ev.push(tr("health.ev_noAuthUid"));
      if (fact(f, "defaultSchemas")) ev.push(tr("health.ev_defaultSchemas"));
      if (fact(f, "extension")) {
        ev.push(tr("health.ev_extension"));
        return out(tr("health.t_rls_disabled_ext", { table }), [tr("health.c_rls_disabled_ext")], [tr("health.f_rls_disabled_ext")]);
      }
      if (foreign) return out(tr("health.t_rls_disabled_foreign", { table }), [tr("health.c_rls_disabled_foreign")], [tr("health.f_rls_disabled_foreign")]);
      // What the API roles can actually do: read only, write only, or both.
      const anonP = factList(f, "anon");
      const anon = anonP.length > 0;
      const p = anon ? anonP : factList(f, "authenticated");
      const reads = p.includes("SELECT");
      const writes = p.some((x) => x !== "SELECT");
      const mode = reads && writes ? "rw" : reads ? "read" : "write";
      const titles = {
        anon: { rw: "health.t_rls_disabled_anon", read: "health.t_rls_disabled_anon_read", write: "health.t_rls_disabled_anon_write" },
        auth: { rw: "health.t_rls_disabled_auth", read: "health.t_rls_disabled_auth_read", write: "health.t_rls_disabled_auth_write" },
      } as const;
      const consequences = {
        anon: { rw: "health.c_rls_disabled_anon", read: "health.c_rls_disabled_anon_read", write: "health.c_rls_disabled_anon_write" },
        auth: { rw: "health.c_rls_disabled_auth", read: "health.c_rls_disabled_auth_read", write: "health.c_rls_disabled_auth_write" },
      } as const;
      const side = anon ? "anon" : "auth";
      const c = [tr(consequences[side][mode])];
      if (ownerRole) c.push(tr(ownerOff ? "health.c_rls_disabled_owner_off" : "health.c_rls_disabled_owner", { role: ownerRole }));
      const fixText = ownerOff ? "health.f_rls_disabled_owner_off" : ownerRole ? "health.f_rls_disabled_owner" : "health.f_rls_disabled";
      return out(tr(titles[side][mode], { table }), c, [tr(fixText)]);
    }
    case "rls_no_policy":
      privileges();
      ev.push(tr("health.ev_rlsOnNoPolicy"));
      if (fact(f, "forced")) ev.push(tr("health.ev_forced"));
      if (fact(f, "restrictiveOnly")) ev.push(tr("health.ev_restrictiveOnly"));
      else if (fact(f, "otherRolesOnly")) ev.push(tr("health.ev_otherRolesOnly"));
      return out(tr("health.t_rls_no_policy", { table }), [tr("health.c_rls_no_policy")], [tr("health.f_rls_no_policy")]);
    case "rls_policy_always_true": {
      const policy = nm(ctx, t.object ?? "");
      const role = factStr(f, "role");
      const command = cmd(factStr(f, "command"));
      ev.push(tr("health.ev_policy", { policy, command: factStr(f, "command") ?? "ALL", roles: role ?? "" }));
      if (fact(f, "signedIn")) {
        return out(tr("health.t_rls_policy_signed_in", { policy, command, table }), [tr("health.c_rls_policy_signed_in")], [tr("health.f_rls_policy_always_true")]);
      }
      return out(
        tr("health.t_rls_policy_always_true", { policy, who: who(role), command, table }),
        [tr("health.c_rls_policy_always_true", { who: who(role), command })],
        [tr("health.f_rls_policy_always_true")],
      );
    }
    case "rls_policy_public_read": {
      const policy = nm(ctx, t.object ?? "");
      const emails = factList(f, "emailColumns");
      const signedIn = !!fact(f, "signedIn");
      if (emails.length) ev.push(tr(signedIn ? "health.ev_emailColumnsAuth" : "health.ev_emailColumns", { columns: list(emails.map((e) => nm(ctx, e))) }));
      if (signedIn) return out(tr("health.t_rls_policy_signed_in_read", { table, policy }), [tr("health.c_rls_policy_signed_in_read")], [tr("health.f_rls_policy_signed_in_read")]);
      return out(tr("health.t_rls_policy_public_read", { table, policy }), [tr("health.c_rls_policy_public_read")], [tr("health.f_rls_policy_public_read")]);
    }
    case "rls_bypass_view": {
      const view = nm(ctx, tableName({ ...t, table: t.object ?? t.table }, kind));
      const roles = factList(f, "roles");
      const whoCan = who(roles.includes("anon") ? "anon" : "authenticated");
      if (roles.length) ev.push(tr("health.ev_roles", { roles: list(roles) }));
      const names = (key: string) => list(factList(f, key).map((x) => nm(ctx, x)));
      const columns = factList(f, "columns");
      if (columns.length) ev.push(tr("health.ev_viewColumns", { who: whoCan, columns: names("columns") }));
      if (factList(f, "hiddenTables").length) ev.push(tr("health.ev_viewHidden", { tables: names("hiddenTables") }));
      if (factList(f, "noAccessTables").length) ev.push(tr("health.ev_viewNoAccess", { who: whoCan, tables: names("noAccessTables") }));
      if (factList(f, "noAccessColumns").length) ev.push(tr("health.ev_viewNoAccessColumns", { who: whoCan, columns: names("noAccessColumns") }));
      // A whole-row reference hands over every column.
      if (factList(f, "wholeRowTables").length) ev.push(tr("health.ev_viewWholeRow", { tables: names("wholeRowTables") }));
      if (factList(f, "rlsTables").length) ev.push(tr("health.ev_viewTables", { tables: names("rlsTables") }));
      if (factList(f, "openRlsTables").length) ev.push(tr("health.ev_viewOpenTables", { who: whoCan, tables: names("openRlsTables") }));
      const emails = factList(f, "emailColumns");
      if (emails.length) ev.push(tr("health.ev_viewEmailColumns", { columns: list(emails.map((e) => nm(ctx, e))) }));
      if (fact(f, "materialized")) {
        return out(tr("health.t_rls_bypass_view_mat", { view }), [tr("health.c_rls_bypass_view_mat")], [tr("health.f_rls_bypass_view_mat")]);
      }
      const tables = factList(f, "tables").map((x) => nm(ctx, x));
      if (fact(f, "noInvokerOption")) ev.push(tr("health.ev_noInvokerOption"));
      // Only tables the role reads in full anyway — no bypass (yet).
      const bypassed = ["hiddenTables", "noAccessTables", "rlsTables", "noAccessColumns"].some((k) => factList(f, k).length > 0);
      if (!bypassed && factList(f, "openRlsTables").length) {
        return out(tr("health.t_rls_view_open", { view }), [tr("health.c_rls_view_open", { who: whoCan, tables: names("openRlsTables") })], [tr("health.f_rls_bypass_view")]);
      }
      // Only columns handed over, not rows.
      const onlyCols = !["hiddenTables", "noAccessTables", "rlsTables"].some((k) => factList(f, k).length > 0);
      if (onlyCols && factList(f, "noAccessColumns").length) {
        return out(tr("health.t_rls_bypass_view", { view }), [tr(factList(f, "noAccessColumns").length === 1 ? "health.c_rls_bypass_view_col" : "health.c_rls_bypass_view_cols", { who: whoCan, columns: names("noAccessColumns") })], [tr("health.f_rls_bypass_view")]);
      }
      return out(
        tr("health.t_rls_bypass_view", { view }),
        [tr("health.c_rls_bypass_view", { who: whoCan, tables: list(tables) })],
        [tr("health.f_rls_bypass_view")],
      );
    }
    case "rls_bypass_function": {
      const fn = nm(ctx, [t.schema && t.schema !== "public" ? t.schema : null, t.object].filter(Boolean).join("."));
      const roles = factList(f, "roles");
      ev.push(tr("health.ev_roles", { roles: list(roles) }));
      if (fact(f, "noSearchPath")) ev.push(tr("health.ev_noSearchPath"));
      return out(
        roles.includes("anon") ? tr("health.t_rls_bypass_function_anon", { function: fn }) : tr("health.t_rls_bypass_function_auth", { function: fn }),
        [tr("health.c_rls_bypass_function")],
        [tr("health.f_rls_bypass_function")],
      );
    }
    case "service_role_in_frontend": {
      const file = nm(ctx, t.file ?? "");
      const line = t.line ?? 0;
      const keyKind = factStr(f, "kind");
      ev.push(keyKind === "sb_secret" ? tr("health.ev_keySecret") : keyKind === "public_env_name" ? tr("health.ev_keyEnvName") : tr("health.ev_keyJwt"));
      const variable = factStr(f, "variable");
      if (variable) ev.push(tr("health.ev_variable", { variable: nm(ctx, variable) }));
      if (fact(f, "sameProject")) ev.push(tr("health.ev_sameProject"));
      ev.push(tr("health.ev_keyNotShown"));
      const unsure = factStr(f, "side") === "unsure";
      const title =
        keyKind === "public_env_name" && variable
          ? tr("health.t_service_role_env_name", { file, line, variable: nm(ctx, variable) })
          : unsure
            ? tr("health.t_service_role_unsure", { file, line })
            : tr("health.t_service_role_frontend", { file, line });
      return out(title, [tr("health.c_service_role"), unsure ? tr("health.c_service_role_unsure") : ""].filter(Boolean), [tr("health.f_service_role")]);
    }
    case "plaintext_password": {
      const sampled = factNum(f, "sampled") ?? 0;
      const weak = factNum(f, "weak");
      if (weak !== undefined && factNum(f, "plain") === undefined) {
        ev.push(tr("health.ev_sampledWeak", { sampled, weak }));
        if (fact(f, "cut")) ev.push(tr("health.ev_sampleNote"));
        return out(tr("health.t_plaintext_password_weak", { column }), [tr("health.c_plaintext_password_weak")], [tr("health.f_plaintext_password")]);
      }
      ev.push(tr("health.ev_sampledPlain", { sampled, plain: factNum(f, "plain") ?? 0 }));
      if (fact(f, "cut")) ev.push(tr("health.ev_sampleNote"));
      return out(tr("health.t_plaintext_password", { column }), [tr("health.c_plaintext_password")], [tr("health.f_plaintext_password")]);
    }
    case "personal_data": {
      const k = piiKind(factStr(f, "kind"));
      ev.push(tr("health.ev_sampledMatched", { sampled: factNum(f, "sampled") ?? 0, matched: factNum(f, "matched") ?? 0, kind: k }));
      const pub = !!fact(f, "public");
      if (pub) ev.push(tr("health.ev_publicTable"));
      return out(
        tr("health.t_personal_data", { column, kind: k }),
        [tr("health.c_personal_data"), pub ? tr("health.c_personal_data_public", { kind: k }) : ""].filter(Boolean),
        [tr("health.f_personal_data")],
      );
    }
    case "no_password": {
      const r = factStr(f, "reach");
      accessEvidence(f, ctx, ev);
      if (factStr(f, "user") === "default") ev.push(tr("health.ev_redisDefaultOpen"));
      return out(
        tr("health.t_no_password", { db: dbName(kind) }),
        [r === "public" ? tr("health.c_no_password_public") : tr("health.c_no_password_near")],
        [kind === "mongodb" ? tr("health.f_no_password_mongo") : tr("health.f_no_password_redis")],
      );
    }
    case "empty_password_account": {
      const host = factStr(f, "host") ?? "";
      const local = host === "localhost" || host === "127.0.0.1" || host === "::1";
      if (!ctx.forAi) ev.push(tr("health.ev_host", { host: nm(ctx, host) }));
      const account = ctx.forAi ? "" : nm(ctx, t.setting ?? "");
      return out(
        tr("health.t_empty_password_account", { account }).replace(/\s{2,}/g, " "),
        [local ? tr("health.c_empty_password_local") : tr("health.c_empty_password_any")],
        [tr("health.f_empty_password_account")],
      );
    }
    case "trust_auth": {
      const address = factStr(f, "address") ?? "all";
      if (!ctx.forAi) ev.push(tr("health.ev_trustLine", { address: nm(ctx, address), databases: nm(ctx, factStr(f, "databases") ?? ""), users: nm(ctx, factStr(f, "users") ?? "") }));
      return out(
        tr("health.t_trust_auth", { line: t.line ?? 0 }),
        [tr("health.c_trust_auth", { address: ctx.forAi ? "…" : nm(ctx, address) })],
        [tr("health.f_trust_auth")],
      );
    }
    case "default_password": {
      ev.push(tr("health.ev_defaultPassword"));
      accessEvidence(f, ctx, ev);
      return out(
        tr("health.t_default_password"),
        [tr("health.c_default_password"), factStr(f, "reach") === "public" ? tr("health.c_default_password_public") : ""].filter(Boolean),
        [tr("health.f_default_password")],
      );
    }
    case "public_exposed": {
      accessEvidence(f, ctx, ev);
      const noPw = factStr(f, "why") === "no_password";
      return out(noPw ? tr("health.t_public_exposed_no_password") : tr("health.t_public_exposed_no_tls"), [tr("health.c_public_exposed")], [tr("health.f_public_exposed")]);
    }
    case "no_tls": {
      accessEvidence(f, ctx, ev);
      const provider = factStr(f, "provider");
      return out(
        tr("health.t_no_tls"),
        [factStr(f, "reach") === "public" ? tr("health.c_no_tls_public") : tr("health.c_no_tls_private")],
        [tr("health.f_no_tls"), provider === "supabase" ? tr("health.f_no_tls_supabase") : ""].filter(Boolean),
      );
    }
    case "superuser_account": {
      const account = ctx.forAi ? "" : nm(ctx, t.setting ?? "");
      if (fact(f, "superuser")) ev.push(tr("health.ev_superuser"));
      if (fact(f, "bypassrls")) ev.push(tr(fact(f, "superuser") ? "health.ev_bypassrls" : "health.ev_bypassrlsOnly"));
      if (fact(f, "createrole") && !fact(f, "superuser")) ev.push(tr("health.ev_createrole"));
      const powers = factList(f, "privileges");
      if (powers.length && !fact(f, "allPrivileges")) ev.push(tr("health.ev_mysqlPowers", { privileges: list(powers) }));
      if (fact(f, "allPrivileges")) ev.push(tr("health.ev_mysqlAll"));
      if (fact(f, "super")) ev.push(tr("health.ev_mysqlSuper"));
      if (fact(f, "root")) ev.push(tr("health.ev_mysqlRoot"));
      const roles = factList(f, "roles");
      if (roles.length) ev.push(tr("health.ev_mongoRoles", { roles: list(roles) }));
      if (kind === "redis") ev.push(fact(f, "noAcl") ? tr("health.ev_redisNoAcl") : tr("health.ev_redisAll"));
      projectSource();
      const project = !!factStr(f, "projectSource");
      // PostgreSQL: not a superuser, but able to skip RLS or make accounts — say what it can do.
      const pgPower = kind === "postgres" && fact(f, "superuser") === false ? (fact(f, "bypassrls") ? "bypassrls" : fact(f, "createrole") ? "createrole" : null) : null;
      const title = (
        pgPower === "bypassrls"
          ? tr("health.t_superuser_account_bypassrls", { account })
          : pgPower === "createrole"
            ? tr("health.t_superuser_account_createrole", { account })
            : project
              ? tr("health.t_superuser_account_project", { account })
              : tr("health.t_superuser_account", { account })
      ).replace(/\s{2,}/g, " ");
      const first = pgPower === "bypassrls" ? tr("health.c_superuser_account_bypassrls") : pgPower === "createrole" ? tr("health.c_superuser_account_createrole") : tr("health.c_superuser_account");
      return out(
        title,
        [first, fact(f, "supabase") ? tr("health.c_superuser_account_supabase") : ""].filter(Boolean),
        [tr("health.f_superuser_account")],
      );
    }
    case "no_primary_key": {
      const rows = factNum(f, "rows");
      if (rows !== undefined && rows > 0) ev.push(tr("health.ev_rows", { rows: formatCount(rows) }));
      const nu = factList(f, "nullableUnique");
      if (nu.length) ev.push(tr("health.ev_nullableUnique", { names: list(nu.map((x) => nm(ctx, x))) }));
      if (fact(f, "rowid")) ev.push(tr("health.ev_rowid"));
      const id = factStr(f, "idColumn");
      return out(
        tr("health.t_no_primary_key", { table }),
        [tr("health.c_no_primary_key")],
        [id ? tr("health.f_no_primary_key_id", { column: nm(ctx, id) }) : tr("health.f_no_primary_key")],
      );
    }
    case "fk_without_index": {
      const columns = list(factList(f, "columns").map((c) => nm(ctx, c)));
      const ref = factStr(f, "references");
      if (ref) ev.push(tr("health.ev_references", { references: nm(ctx, ref) }));
      const rows = factNum(f, "rows");
      if (rows !== undefined) ev.push(tr("health.ev_rows", { rows: formatCount(rows) }));
      return out(tr("health.t_fk_without_index", { table, columns }), [tr("health.c_fk_without_index")], [tr("health.f_fk_without_index")]);
    }
    case "seq_scan_heavy": {
      const rows = factNum(f, "rows");
      if (rows !== undefined) ev.push(tr("health.ev_rows", { rows: formatCount(rows) }));
      if (factNum(f, "seqScan") !== undefined) {
        ev.push(tr("health.ev_seqScan", { seq: formatCount(factNum(f, "seqScan") ?? 0), idx: formatCount(factNum(f, "idxScan") ?? 0), avg: formatCount(factNum(f, "avgRowsPerScan") ?? 0) }));
      }
      if (factNum(f, "fullScanRows") !== undefined) {
        ev.push(tr("health.ev_fullScan", { full: formatCount(factNum(f, "fullScanRows") ?? 0), index: formatCount(factNum(f, "indexRows") ?? 0) }));
      }
      const since = factNum(f, "statsSince");
      if (since) ev.push(tr("health.ev_statsSince", { when: formatTime(since) }));
      ev.push(tr("health.ev_statsMayBeOff"));
      return out(tr("health.t_seq_scan_heavy", { table }), [tr("health.c_seq_scan_heavy")], [tr("health.f_seq_scan_heavy")]);
    }
    case "sqlite_foreign_keys_off": {
      const orphans = factNum(f, "orphans");
      if (orphans) ev.push(fact(f, "orphansCapped") ? tr("health.ev_orphansMore", { count: formatCount(orphans) }) : tr("health.ev_orphans", { count: orphans }));
      return out(tr("health.t_sqlite_foreign_keys_off", { count: factNum(f, "foreignKeys") ?? 0 }), [tr("health.c_sqlite_foreign_keys_off")], [tr("health.f_sqlite_foreign_keys_off")]);
    }
    case "sqlite_public_dir":
      return out(tr("health.t_sqlite_public_dir", { folder: nm(ctx, factStr(f, "folder") ?? "public") }), [tr("health.c_sqlite_public_dir")], [tr("health.f_sqlite_public_dir")]);
    case "no_local_snapshot": {
      const on = !!fact(f, "snapshotOn");
      const last = factNum(f, "lastSnapshotMs");
      ev.push(on ? tr("health.ev_snapshotEvery", { hours: factNum(f, "intervalHours") ?? 0 }) : tr("health.ev_snapshotOff"));
      ev.push(last ? tr("health.ev_lastSnapshot", { when: formatTime(last) }) : tr("health.ev_noSnapshot"));
      const prod = !!fact(f, "production");
      if (prod) ev.push(tr("health.ev_production"));
      const structureOnly = !!fact(f, "structureOnly");
      const someTables = !!fact(f, "someTablesOnly");
      const partialAt = factNum(f, "lastPartialMs");
      if ((structureOnly || someTables) && partialAt) ev.push(tr("health.ev_lastPartial", { when: formatTime(partialAt) }));
      if (structureOnly || someTables) {
        return out(
          structureOnly ? tr("health.t_no_local_snapshot_structure") : tr("health.t_no_local_snapshot_some_tables"),
          [structureOnly ? tr("health.c_no_local_snapshot_structure") : tr("health.c_no_local_snapshot_some_tables"), prod ? tr("health.c_no_local_snapshot_prod") : ""].filter(Boolean),
          [tr("health.f_no_local_snapshot_partial")],
        );
      }
      const title = fact(f, "lastRunFailed") ? tr("health.t_no_local_snapshot_failed") : on ? tr("health.t_no_local_snapshot_stale") : tr("health.t_no_local_snapshot");
      return out(title, [tr("health.c_no_local_snapshot"), prod ? tr("health.c_no_local_snapshot_prod") : ""].filter(Boolean), [tr("health.f_no_local_snapshot")]);
    }
    case "provider_backup": {
      const provider = providerName(factStr(f, "provider"));
      return out(tr("health.t_provider_backup", { provider }), [tr("health.c_provider_backup")], [tr("health.f_provider_backup")]);
    }
    case "redis_no_persistence":
      ev.push(tr("health.ev_redisConfig"));
      return out(tr("health.t_redis_no_persistence"), [tr("health.c_redis_no_persistence")], [tr("health.f_redis_no_persistence")]);
    default:
      return out(tr("health.t_unknown", { check: f.check }), [tr("health.c_unknown")], []);
  }
}

function accessEvidence(f: Finding, ctx: Ctx, ev: string[]) {
  const r = reach(factStr(f, "reach"));
  if (r) ev.push(r);
  const bind = factStr(f, "bind");
  if (bind && !ctx.forAi) ev.push(tr("health.ev_bind", { bind: nm(ctx, bind) }));
  const p = factStr(f, "provider");
  if (p) ev.push(tr("health.ev_provider", { provider: providerName(p) }));
}

const PROVIDERS: Record<string, string> = {
  supabase: "Supabase", neon: "Neon", planetScale: "PlanetScale", railway: "Railway", render: "Render", upstash: "Upstash",
  atlas: "MongoDB Atlas", cockroach: "CockroachDB Cloud",
};

export function providerName(code: string | undefined): string {
  if (!code) return "";
  return PROVIDERS[code] ?? code;
}

const CHECK_NAMES: Record<string, () => string> = {
  rls_disabled: () => tr("health.name_rls_disabled"),
  rls_no_policy: () => tr("health.name_rls_no_policy"),
  rls_policy_always_true: () => tr("health.name_rls_policy_always_true"),
  rls_policy_public_read: () => tr("health.name_rls_policy_public_read"),
  rls_bypass_view: () => tr("health.name_rls_bypass_view"),
  rls_bypass_function: () => tr("health.name_rls_bypass_function"),
  service_role_in_frontend: () => tr("health.name_service_role_in_frontend"),
  plaintext_password: () => tr("health.name_plaintext_password"),
  personal_data: () => tr("health.name_personal_data"),
  no_password: () => tr("health.name_no_password"),
  empty_password_account: () => tr("health.name_empty_password_account"),
  trust_auth: () => tr("health.name_trust_auth"),
  default_password: () => tr("health.name_default_password"),
  public_exposed: () => tr("health.name_public_exposed"),
  no_tls: () => tr("health.name_no_tls"),
  superuser_account: () => tr("health.name_superuser_account"),
  no_primary_key: () => tr("health.name_no_primary_key"),
  fk_without_index: () => tr("health.name_fk_without_index"),
  seq_scan_heavy: () => tr("health.name_seq_scan_heavy"),
  sqlite_foreign_keys_off: () => tr("health.name_sqlite_foreign_keys_off"),
  sqlite_public_dir: () => tr("health.name_sqlite_public_dir"),
  no_local_snapshot: () => tr("health.name_no_local_snapshot"),
  provider_backup: () => tr("health.name_provider_backup"),
  redis_no_persistence: () => tr("health.name_redis_no_persistence"),
};

/** The name of a check, for the OK and not-checked lists. */
export function checkName(check: string): string {
  return Object.hasOwn(CHECK_NAMES, check) ? CHECK_NAMES[check]() : check;
}

const REASON_TEXTS: Record<Reason, () => { why: string; how: string }> = {
  no_permission: () => ({ why: tr("health.reason_no_permission"), how: tr("health.how_no_permission") }),
  timeout: () => ({ why: tr("health.reason_timeout"), how: tr("health.how_timeout") }),
  locked: () => ({ why: tr("health.reason_locked"), how: tr("health.how_locked") }),
  unsupported_version: () => ({ why: tr("health.reason_unsupported_version"), how: tr("health.how_unsupported_version") }),
  disabled_command: () => ({ why: tr("health.reason_disabled_command"), how: tr("health.how_disabled_command") }),
  feature_off: () => ({ why: tr("health.reason_feature_off"), how: tr("health.how_feature_off") }),
  stopped: () => ({ why: tr("health.reason_stopped"), how: tr("health.how_stopped") }),
  overall_timeout: () => ({ why: tr("health.reason_overall_timeout"), how: tr("health.how_overall_timeout") }),
  project_missing: () => ({ why: tr("health.reason_project_missing"), how: tr("health.how_project_missing") }),
  unreadable: () => ({ why: tr("health.reason_unreadable"), how: tr("health.how_unreadable") }),
  connection: () => ({ why: tr("health.reason_connection"), how: tr("health.how_connection") }),
  error: () => ({ why: tr("health.reason_error"), how: tr("health.how_error") }),
  other: () => ({ why: tr("health.reason_other"), how: tr("health.how_other") }),
};

/** Why an item wasn't checked, and how to make it checkable. */
export function notCheckedText(c: CheckResult): { why: string; how: string } {
  const r: Reason = c.reason && Object.hasOwn(REASON_TEXTS, c.reason) ? c.reason : "other";
  return REASON_TEXTS[r]();
}

const NOTES: Record<string, () => string> = {
  local_dev: () => tr("health.note_local_dev"),
  partial: () => tr("health.note_partial"),
  capped: () => tr("health.note_capped"),
  public_protected: () => tr("health.note_public_protected"),
  local: () => tr("health.note_local"),
  private: () => tr("health.note_private"),
  tunnel: () => tr("health.note_tunnel"),
  no_saved_password: () => tr("health.note_no_saved_password"),
  no_account: () => tr("health.note_no_account"),
  unseenMore: () => tr("health.note_unseenMore"),
  structure_only: () => tr("health.note_structure_only"),
  some_tables_only: () => tr("health.note_some_tables_only"),
  snapshot_stale: () => tr("health.note_snapshot_stale"),
};

/** How much a check looked at, once: "a of b" when part was looked at, otherwise
 * "n places"; none when an OK check cut at a limit says "no problems in the n looked at" instead.
 * `label`: on its own (a group heading's grey text); otherwise a sentence, to sit among others. */
export function checkCount(c: CheckResult, label = false): string | null {
  if (c.checked !== undefined && c.total !== undefined && c.total > c.checked) {
    return tr(label ? "health.checkedOf" : "health.checkedOfNote", { checked: formatCount(c.checked), total: formatCount(c.total) });
  }
  if (cleanSoFar(c) || c.checked === undefined || c.checked <= 0) return null;
  return tr(label ? "health.checkedCount" : "health.checkedCountNote", { count: c.checked });
}

/** OK but cut at a limit: say only what was looked at is clean, never the whole. */
function cleanSoFar(c: CheckResult): boolean {
  return c.status === "ok" && (c.notes ?? []).includes("capped") && !!c.checked;
}

/** Lines under an OK (or partly done) check: how much was looked at and why it reads as it does.
 * `withCount: false` leaves the count out (shown on its own by the caller, see checkCount). */
export function checkNotes(c: CheckResult, withCount = true): string[] {
  const out: string[] = [];
  const count = withCount ? checkCount(c) : null;
  if (count) out.push(count);
  if (cleanSoFar(c)) out.push(tr("health.note_cleanSoFar", { count: formatCount(c.checked ?? 0) }));
  for (const n of c.notes ?? []) if (Object.hasOwn(NOTES, n)) out.push(NOTES[n]());
  const failed = factNum(c, "failed");
  if (failed) out.push(tr("health.note_failed", { count: failed }));
  const tooDeep = factNum(c, "tooDeep");
  if (tooDeep) out.push(tr("health.note_tooDeep", { count: tooDeep, depth: factNum(c, "maxDepth") ?? 0 }));
  const lastSnap = factNum(c, "lastSnapshotMs");
  if ((c.notes ?? []).includes("snapshot_stale")) out.push(fact(c, "lastRunFailed") ? tr("health.note_snapshotFailed") : lastSnap ? tr("health.note_snapshotLast", { when: formatTime(lastSnap) }) : tr("health.note_snapshotNone"));
  const tooBig = factNum(c, "tooBig");
  if (tooBig) out.push(tr("health.note_tooBig", { count: tooBig }));
  const small = factNum(c, "smallSkipped");
  if (small) out.push(tr("health.note_smallSkipped", { count: small }));
  const local = factNum(c, "localTrust");
  if (local) out.push(tr("health.note_localTrust", { count: local }));
  if (c.more) out.push(tr("health.more", { count: c.more }));
  return out;
}

const STEPS: Record<string, () => string> = {
  pgContext: () => tr("health.step_pgContext"),
  myContext: () => tr("health.step_myContext"),
  mongoContext: () => tr("health.step_mongoContext"),
  redisContext: () => tr("health.step_redisContext"),
  pgRls: () => tr("health.step_pgRls"),
  pgPolicies: () => tr("health.step_pgPolicies"),
  pgViews: () => tr("health.step_pgViews"),
  pgFunctions: () => tr("health.step_pgFunctions"),
  pgStructure: () => tr("health.step_pgStructure"),
  myStructure: () => tr("health.step_myStructure"),
  sqliteStructure: () => tr("health.step_sqliteStructure"),
  pgSeqScan: () => tr("health.step_pgSeqScan"),
  mySeqScan: () => tr("health.step_mySeqScan"),
  pgAccess: () => tr("health.step_pgAccess"),
  myAccess: () => tr("health.step_myAccess"),
  redisPersistence: () => tr("health.step_redisPersistence"),
  projectKeys: () => tr("health.step_projectKeys"),
  sample: () => tr("health.step_sample"),
  access: () => tr("health.step_access"),
  account: () => tr("health.step_account"),
  backup: () => tr("health.step_backup"),
};

export function stepName(step: string): string {
  return Object.hasOwn(STEPS, step) ? STEPS[step]() : step;
}

const EFFECTS: Record<string, () => string> = {
  rls_enable: () => tr("health.effect_rls_enable"),
  policy_add: () => tr("health.effect_policy_add"),
  invoker: () => tr("health.effect_invoker"),
  revoke: () => tr("health.effect_revoke"),
  index: () => tr("health.effect_index"),
  index_locking: () => tr("health.effect_index_locking"),
  primary_key: () => tr("health.effect_primary_key"),
  primary_key_rewrite: () => tr("health.effect_primary_key_rewrite"),
};

/** What a fix does, in plain words (the confirmation's text). */
export function effectText(effect: string): string {
  return Object.hasOwn(EFFECTS, effect) ? EFFECTS[effect]() : "";
}

/** A primary-key fix that failed: one plain sentence for the reason (duplicates, empty values),
 * or null when the error is something else. The server's own text goes to the technical details. */
export function primaryKeyFailure(err: { code?: string; message: string }, column: string | null): string | null {
  const code = (err.code ?? "").split(" ")[0];
  const msg = err.message;
  const col = column ?? "id";
  if (code === "23505" || code === "1062" || /duplicate|could not create unique index|UNIQUE constraint failed/i.test(msg)) return tr("health.fixPkDuplicates", { column: col });
  if (code === "23502" || code === "1138" || code === "1171" || /contains null values|null value|use of null|NOT NULL constraint failed/i.test(msg)) return tr("health.fixPkNulls", { column: col });
  return null;
}

export function lastRunText(run: Run, now: number): string {
  // Inside a sentence: "Last checked just now", not "Just now".
  const a = ago(run.at, now);
  const when = `${a.charAt(0).toLowerCase()}${a.slice(1)} (${formatTime(run.at)})`;
  return run.complete ? tr("health.lastRun", { when, duration: formatDuration(run.durationMs) }) : tr("health.lastRunIncomplete", { when });
}

/** "Copy for Your AI": problem, consequence, where, evidence, the change and SQL, migrations. */
export function aiText(f: Finding, run: Run, plan: FixPlan | null): string {
  const d = describe(f, { kind: run.kind, forAi: true });
  const lines = [tr("health.aiIntro"), "", tr("health.aiDb", { kind: dbName(run.kind) }), tr("health.aiProblem", { text: d.title })];
  if (d.consequence.length) lines.push(tr("health.aiConsequence", { text: sentences(d.consequence) }));
  if (d.where) lines.push(tr("health.aiWhere", { text: d.where }));
  if (d.evidence.length) lines.push(tr("health.aiEvidence", { text: d.evidence.join("; ") }));
  if (d.fix.length) lines.push(tr("health.aiFix", { text: sentences(d.fix) }));
  if (plan) {
    lines.push("", tr("health.aiSql"), "", "```sql", ...plan.statements.map((s) => `${s};`), "```");
    if (plan.optional) lines.push("", tr("health.aiOptionalSql"), "", "```sql", plan.optional.endsWith(";") || plan.optionalIsTemplate ? plan.optional : `${plan.optional};`, "```");
  }
  lines.push("", run.migrations?.length ? tr("health.aiMigrations", { tools: run.migrations.join(", ") }) : tr("health.aiMigrationsNone"));
  return lines.join("\n");
}

/** Escapes a name for Markdown text. */
export function mdName(s: string): string {
  return s.replace(/([\\`*_[\]<>|#~])/g, "\\$1");
}

/** The Markdown report: same words as the page, no secrets or sampled values. */
export function markdown(name: string, run: Run, c: Compared, plans: Map<string, FixPlan>, keyOf: (f: Finding) => string): string {
  const ctx: Ctx = { kind: run.kind, name: mdName };
  const out: string[] = [`# ${tr("health.exportTitle", { name: mdName(name) })}`, ""];
  out.push(`- ${tr("health.exportMeta", { when: formatTime(run.at), duration: formatDuration(run.durationMs) })}`);
  if (run.database) out.push(`- ${tr("health.exportDatabase", { database: mdName(run.database) })}`);
  out.push(`- ${tr("health.exportSummary", { danger: c.counts.danger, warn: c.counts.warn, notChecked: c.counts.notChecked, ok: c.counts.ok })}`);
  if (!run.complete) out.push(`- ${tr("health.exportIncomplete")}`);
  out.push("", `> ${tr("health.exportNoSecrets")}`, "");
  const finding = (f: Finding) => {
    const d = describe(f, ctx);
    out.push(`### ${d.title}`, "");
    if (d.where) out.push(`- ${tr("health.ev_target", { where: mdName(d.where) })}`);
    if (d.consequence.length) out.push(`- **${tr("health.consequenceLabel")}**: ${sentences(d.consequence)}`);
    if (d.fix.length) out.push(`- **${tr("health.fixLabel")}**: ${sentences(d.fix)}`);
    if (d.evidence.length) out.push(`- **${tr("health.evidenceLabel")}**: ${d.evidence.join("; ")}`);
    const plan = plans.get(keyOf(f));
    if (plan) {
      out.push("", tr("health.exportSql"), "", "```sql", ...plan.statements.map((s) => `${s};`), "```");
    }
    out.push("");
  };
  const group = (title: string, items: Finding[]) => {
    if (!items.length) return;
    out.push(`## ${title}`, "");
    items.forEach(finding);
  };
  const dangers = c.findings.filter((f) => levelOf(f) === "danger");
  const warns = c.findings.filter((f) => levelOf(f) === "warn");
  group(`${tr("health.levelDanger")} (${dangers.length})`, dangers);
  group(`${tr("health.levelWarn")} (${warns.length})`, warns);
  if (c.notChecked.length) {
    out.push(`## ${tr("health.notCheckedHeading", { count: c.notChecked.length })}`, "");
    for (const n of c.notChecked) {
      const t = notCheckedText(n);
      out.push(`- **${checkName(n.check)}**: ${sentences([t.why, t.how, ...checkNotes(n)].filter(Boolean))}`);
    }
    out.push("");
  }
  // Not checked this time: the last complete run's findings of those checks, as on the page.
  if (c.stale.length && c.staleAt !== null) {
    out.push(`## ${tr("health.staleHeading", { when: formatTime(c.staleAt) })}`, "", `> ${tr("health.staleNote")}`, "");
    c.stale.forEach(finding);
  }
  if (c.ok.length) {
    out.push(`## ${tr("health.okHeading", { count: c.ok.length })}`, "");
    for (const o of c.ok) {
      const notes = checkNotes(o);
      out.push(`- ${checkName(o.check)}${notes.length ? `: ${sentences(notes)}` : ""}`);
    }
    out.push("");
  }
  group(tr("health.ignoredHeading", { count: c.ignored.length }), c.ignored);
  return `${out.join("\n").trimEnd()}\n`;
}
