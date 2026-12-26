// A health check run with one finding of every kind and every way an item can be not
// checked (1.13.0): for the text tests and the English render check. Names only, as the
// backend stores them; "n113_secret_value" and the like must never appear in any text.
import type { CheckResult, Finding, Run } from "@/lib/health";

export const FINDINGS: Finding[] = [
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "profiles" }, facts: { anon: ["SELECT", "INSERT"], authenticated: ["SELECT"], emailColumns: ["email"], ownerColumn: "user_id", authUid: true, defaultSchemas: true } },
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "members" }, facts: { anon: [], authenticated: ["SELECT"], authUid: false } },
  { check: "rls_disabled", level: "warn", target: { schema: "public", table: "spatial_ref_sys" }, facts: { anon: ["SELECT"], extension: true } },
  { check: "rls_no_policy", level: "warn", target: { schema: "public", table: "notes" }, facts: { anon: ["SELECT"], forced: true } },
  { check: "rls_policy_always_true", level: "danger", target: { schema: "public", table: "orders", object: "anyone inserts" }, facts: { role: "anon", command: "INSERT" } },
  { check: "rls_policy_always_true", level: "warn", target: { schema: "public", table: "posts", object: "signed in" }, facts: { role: "authenticated", command: "UPDATE", signedIn: true } },
  { check: "rls_policy_public_read", level: "warn", target: { schema: "public", table: "contacts", object: "read all" }, facts: { emailColumns: ["contact_email"] } },
  { check: "rls_bypass_view", level: "danger", target: { schema: "public", table: "orders_view", object: "orders_view" }, facts: { tables: ["public.orders"], roles: ["anon", "authenticated"], noInvokerOption: true } },
  { check: "rls_bypass_view", level: "warn", target: { schema: "public", table: "stats", object: "stats" }, facts: { materialized: true, roles: ["anon"] } },
  { check: "rls_bypass_function", level: "danger", target: { schema: "public", object: "get_all(p integer)" }, facts: { roles: ["anon", "authenticated"], function: "get_all", args: "p integer", noSearchPath: true } },
  { check: "rls_bypass_function", level: "warn", target: { schema: "api", object: "admin()" }, facts: { roles: ["authenticated"], function: "admin", args: "" } },
  { check: "service_role_in_frontend", level: "danger", target: { file: "src/lib/supabase.ts", line: 3 }, facts: { kind: "jwt_service_role", side: "frontend", sameProject: true } },
  { check: "service_role_in_frontend", level: "warn", target: { file: "lib/db.ts", line: 9 }, facts: { kind: "sb_secret", side: "unsure" } },
  { check: "service_role_in_frontend", level: "danger", target: { file: ".env.local", line: 2 }, facts: { kind: "public_env_name", side: "frontend", variable: "NEXT_PUBLIC_SERVICE_ROLE_KEY" } },
  { check: "plaintext_password", level: "danger", target: { schema: "public", table: "app_users", column: "password" }, facts: { sampled: 200, plain: 37, cut: true } },
  { check: "plaintext_password", level: "warn", target: { schema: "public", table: "legacy", column: "pwd" }, facts: { sampled: 50, weak: 50 } },
  { check: "personal_data", level: "danger", target: { schema: "public", table: "app_users", column: "phone" }, facts: { kind: "phone", sampled: 200, matched: 180, public: true } },
  { check: "personal_data", level: "warn", target: { schema: "public", table: "kyc", column: "id_card" }, facts: { kind: "id_number", sampled: 20, matched: 20 } },
  { check: "personal_data", level: "warn", target: { schema: "public", table: "pay", column: "card_no" }, facts: { kind: "bank_card", sampled: 10, matched: 9 } },
  { check: "no_password", level: "danger", target: { setting: "bind" }, facts: { reach: "public", bind: "0.0.0.0 n113-bind-host", provider: "upstash" } },
  { check: "empty_password_account", level: "danger", target: { setting: "'n113_nopw'@'%'" }, facts: { host: "%" } },
  { check: "empty_password_account", level: "warn", target: { setting: "'n113_local'@'localhost'" }, facts: { host: "localhost" } },
  { check: "trust_auth", level: "danger", target: { setting: "pg_hba.conf", line: 98 }, facts: { address: "10.9.8.0/24", databases: "all", users: "n113_hba_user" } },
  { check: "default_password", level: "warn", target: {}, facts: { reach: "local" } },
  { check: "public_exposed", level: "danger", target: {}, facts: { reach: "public", why: "no_tls", provider: "supabase" } },
  { check: "public_exposed", level: "danger", target: { setting: "bind" }, facts: { reach: "public", why: "no_password", bind: "*" } },
  { check: "no_tls", level: "danger", target: {}, facts: { reach: "public", provider: "supabase" } },
  { check: "no_tls", level: "warn", target: {}, facts: { reach: "private" } },
  { check: "superuser_account", level: "warn", target: { setting: "n113_app_user" }, facts: { superuser: true, bypassrls: true, projectSource: ".env.production:DATABASE_URL", supabase: true } },
  { check: "no_primary_key", level: "warn", target: { schema: "public", table: "events" }, facts: { rows: 120000, nullableUnique: ["events_code_key"], idColumn: "id" } },
  { check: "no_primary_key", level: "warn", target: { table: "log" }, facts: { rowid: true } },
  { check: "fk_without_index", level: "warn", target: { schema: "public", table: "items", object: "items_order_fk" }, facts: { columns: ["order_id"], references: "public.orders", rows: 50000 } },
  { check: "seq_scan_heavy", level: "warn", target: { schema: "public", table: "visits" }, facts: { seqScan: 12000, idxScan: 3, rows: 2000000, avgRowsPerScan: 1900000, statsSince: 1765000000000 } },
  { check: "seq_scan_heavy", level: "warn", target: { schema: "shop", table: "visits" }, facts: { fullScanRows: 9000000, indexRows: 10, rows: 300000 } },
  { check: "sqlite_foreign_keys_off", level: "warn", target: { setting: "foreign_keys" }, facts: { foreignKeys: 3, orphans: 12, orphansCapped: false } },
  { check: "sqlite_public_dir", level: "danger", target: { file: "public/app.db" }, facts: { folder: "public" } },
  { check: "no_local_snapshot", level: "warn", target: {}, facts: { snapshotOn: true, intervalHours: 24, lastSnapshotMs: 1765000000000, lastRunFailed: true, production: true } },
  { check: "no_local_snapshot", level: "warn", target: {}, facts: { snapshotOn: false, intervalHours: 24 } },
  { check: "provider_backup", level: "warn", target: { setting: "supabase" }, facts: { provider: "supabase" } },
  { check: "redis_no_persistence", level: "danger", target: { setting: "save / appendonly" } },
  { check: "superuser_account", level: "warn", target: { setting: "default" }, facts: { noAcl: true } },
  // 1.13.0: what the API roles can actually do, owners, foreign tables, columns, views, accounts, partial backups.
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "n113_read_only" }, facts: { anon: ["SELECT"], authenticated: ["SELECT"], anonColumns: ["id", "email"], emailColumns: ["email"] } },
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "n113_write_only" }, facts: { anon: ["INSERT"], authenticated: [], anonWriteColumns: ["body"] } },
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "n113_auth_read" }, facts: { anon: [], authenticated: ["SELECT"] } },
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "n113_auth_write" }, facts: { anon: [], authenticated: ["UPDATE"] } },
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "n113_owned" }, facts: { anon: ["SELECT", "UPDATE"], authenticated: ["SELECT"], ownerRole: "anon", rlsOn: true } },
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "n113_remote" }, facts: { anon: ["SELECT"], authenticated: ["SELECT"], foreign: true } },
  { check: "rls_no_policy", level: "warn", target: { schema: "public", table: "n113_restrictive" }, facts: { anon: ["SELECT"], restrictiveOnly: true } },
  { check: "rls_policy_public_read", level: "warn", target: { schema: "public", table: "n113_members", object: "signed in reads" }, facts: { role: "authenticated", signedIn: true, emailColumns: ["email"] } },
  { check: "rls_bypass_view", level: "danger", target: { schema: "public", table: "n113_v", object: "n113_v" }, facts: { tables: ["private.secrets", "public.n113_locked", "public.orders"], roles: ["anon", "authenticated"], columns: ["id", "email"], hiddenTables: ["private.secrets"], noAccessTables: ["public.n113_locked"], rlsTables: ["public.orders"], emailColumns: ["email"] } },
  { check: "superuser_account", level: "warn", target: { setting: "n113_bypass" }, facts: { superuser: false, bypassrls: true, createrole: false, supabase: true } },
  { check: "superuser_account", level: "warn", target: { setting: "n113_creator" }, facts: { superuser: false, bypassrls: false, createrole: true } },
  { check: "no_password", level: "warn", target: { setting: "requirepass" }, facts: { reach: "local", user: "default" } },
  { check: "no_local_snapshot", level: "warn", target: { setting: "structure" }, facts: { snapshotOn: true, intervalHours: 24, structureOnly: true, lastPartialMs: 1765000000000, production: true } },
  { check: "no_local_snapshot", level: "warn", target: { setting: "some" }, facts: { snapshotOn: true, intervalHours: 24, someTablesOnly: true, lastPartialMs: 1765000000000 } },
  // Owned by anon with RLS off, policies for other roles only, a view handing
  // over columns, a view over tables open to anon anyway.
  { check: "rls_disabled", level: "danger", target: { schema: "public", table: "n113_ownoff" }, facts: { anon: ["SELECT", "INSERT"], authenticated: ["SELECT"], ownerRole: "anon", rlsOn: false } },
  { check: "rls_no_policy", level: "warn", target: { schema: "public", table: "n113_svc" }, facts: { anon: ["SELECT"], otherRolesOnly: true } },
  { check: "rls_bypass_view", level: "danger", target: { schema: "public", table: "n113_vpart", object: "n113_vpart" }, facts: { tables: ["public.n113_partcol"], roles: ["anon", "authenticated"], columns: ["id", "secret"], noAccessColumns: ["public.n113_partcol.secret"] } },
  { check: "rls_bypass_view", level: "warn", target: { schema: "public", table: "n113_vpub", object: "n113_vpub" }, facts: { tables: ["public.n113_pub"], roles: ["anon"], columns: ["id", "title"], openRlsTables: ["public.n113_pub"] } },
  // A view handing over whole rows.
  { check: "rls_bypass_view", level: "danger", target: { schema: "public", table: "n113_vwhole", object: "n113_vwhole" }, facts: { tables: ["public.n113_partcol"], roles: ["anon", "authenticated"], columns: ["id", "j"], noAccessColumns: ["public.n113_partcol.note", "public.n113_partcol.secret"], wholeRowTables: ["public.n113_partcol"] } },
  { check: "some_future_check", level: "other", target: { table: "t" } },
];

const REASONS = ["no_permission", "timeout", "locked", "unsupported_version", "disabled_command", "feature_off", "stopped", "overall_timeout", "project_missing", "unreadable", "connection", "error", "other"] as const;

export const CHECKS: CheckResult[] = [
  ...[...new Set(FINDINGS.map((f) => f.check))].map((check) => ({ check, status: "findings" as const })),
  { check: "no_local_snapshot", status: "ok", notes: ["local_dev"] },
  { check: "service_role_in_frontend", status: "ok", checked: 5000, total: 6000, notes: ["partial"], facts: { tooBig: 2 } },
  { check: "plaintext_password", status: "ok", checked: 100, total: 140, notes: ["capped", "partial"], facts: { failed: 3 } },
  { check: "fk_without_index", status: "ok", facts: { smallSkipped: 4 } },
  { check: "rls_disabled", status: "ok", checked: 5000, total: 7200, notes: ["capped"] },
  { check: "rls_bypass_function", status: "ok", notes: ["partial", "unseenMore"] },
  { check: "sqlite_public_dir", status: "ok", checked: 900, notes: ["capped"], facts: { tooDeep: 3, maxDepth: 12 } },
  { check: "provider_backup", status: "ok", notes: ["local_dev", "structure_only"] },
  { check: "redis_no_persistence", status: "ok", notes: ["local_dev", "some_tables_only"] },
  { check: "rls_no_policy", status: "ok", notes: ["local_dev", "snapshot_stale"], facts: { lastSnapshotMs: 1765000000000 } },
  { check: "rls_policy_public_read", status: "ok", notes: ["local_dev", "snapshot_stale"], facts: { lastRunFailed: true } },
  { check: "rls_policy_always_true", status: "ok", notes: ["local_dev", "snapshot_stale"] },
  { check: "trust_auth", status: "ok", facts: { localTrust: 2 } },
  { check: "public_exposed", status: "ok", notes: ["public_protected"] },
  { check: "no_tls", status: "ok", notes: ["tunnel"] },
  { check: "default_password", status: "ok", notes: ["no_saved_password"] },
  { check: "no_primary_key", status: "ok", checked: 42, more: 5 },
  ...REASONS.map((reason, i) => ({ check: ["trust_auth", "empty_password_account", "seq_scan_heavy", "rls_bypass_view", "redis_no_persistence", "seq_scan_heavy", "plaintext_password", "personal_data", "service_role_in_frontend", "no_password", "superuser_account", "no_tls", "x_future"][i], status: "notChecked" as const, reason, detail: i === 0 ? "permission denied for view …" : undefined })),
];

export const RUN: Run = {
  at: 1765600000000,
  durationMs: 2400,
  complete: true,
  appVersion: "1.13.0",
  kind: "postgres",
  database: "postgres",
  checks: CHECKS,
  findings: FINDINGS,
  migrations: ["supabase", "prisma"],
  projectSource: ".env.production:DATABASE_URL",
  serverVersion: "17.2",
  versionNum: 170002,
};

/** Values that are names of accounts, hosts and addresses: kept out of the AI text. */
export const NOT_FOR_AI = ["n113_nopw", "n113_local", "n113_app_user", "n113-bind-host", "10.9.8.0", "n113_hba_user"];
