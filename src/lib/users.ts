// 用户和权限: the backend's types and commands (src-tauri/src/commands/users.rs) and the pure
// logic of the page: the privilege matrix (current state from the ACLs, cell cycling, bulk
// selection), turning pending edits into changes (merging a schema's tables into one
// `ON ALL TABLES IN SCHEMA`), rebasing them after a run, and random passwords.
import { invoke } from "@/lib/invoke";

import { toDbError } from "./api";
import type { DbError, DbKind } from "./types";
import { tr } from "@/i18n";

// ---- Backend types ------------------------------------------------------------------------

export interface PrincipalKey {
  name: string;
  /** MySQL account host. */
  host?: string;
  /** MongoDB database of the user / role. */
  db?: string;
}

export type PrincipalKind = "user" | "role";

export interface Attrs {
  login?: boolean;
  superuser?: boolean;
  createdb?: boolean;
  createrole?: boolean;
  replication?: boolean;
  bypassrls?: boolean;
  inherit?: boolean;
  connLimit?: number;
  validUntil?: string;
  plugin?: string;
  locked?: boolean;
  passwordExpired?: boolean;
  passwordLifetime?: number;
  maxQueries?: number;
  maxUpdates?: number;
  maxConnections?: number;
  maxUserConnections?: number;
  passwordChanged?: string;
  mechanisms?: string[];
  customData?: string;
  enabled?: boolean;
  nopass?: boolean;
  passwords?: number;
  commands?: string[];
  keys?: string[];
  channels?: string[];
  selectors?: string[];
}

export interface MongoPrivilege {
  db?: string | null;
  collection?: string | null;
  cluster?: boolean;
  anyResource?: boolean;
  actions: string[];
}

export interface Principal {
  id: string;
  key: PrincipalKey;
  kind: PrincipalKind;
  attrs: Attrs;
  system: boolean;
  comment?: string;
  privileges?: MongoPrivilege[];
}

export interface Membership {
  role: string;
  member: string;
  admin: boolean;
  inherit?: boolean;
  set?: boolean;
  defaultRole?: boolean;
}

export interface Caps {
  currentUser: string | null;
  canViewAll: boolean;
  canManage: boolean;
  roles: boolean;
  missing?: string;
}

export interface Notice {
  scope: string;
  message: string;
  hint: string | null;
}

export interface RedisTarget {
  mode: "single" | "cluster" | "sentinel";
  nodes: string[];
  /** Nodes it should go to that cannot be reached now. */
  unreachable?: { node: string; error: string }[];
  note?: string;
}

export interface UserList {
  principals: Principal[];
  memberships: Membership[];
  databases: string[];
  caps: Caps;
  notices: Notice[];
  redis?: RedisTarget;
  tookMs: number;
}

export type ObjKind =
  | "global"
  | "database"
  | "schema"
  | "table"
  | "view"
  | "sequence"
  | "function"
  | "procedure"
  | "column"
  | "allTables"
  | "allSequences"
  | "allFunctions"
  | "allProcedures"
  | "collection";

export interface ObjectRef {
  kind: ObjKind | null;
  database?: string;
  schema?: string;
  name?: string;
  /** Function arguments; a column's name. */
  detail?: string;
}

export interface AclEntry {
  /** "" = PUBLIC. */
  grantee: string;
  privs: string[];
  grantable?: string[];
}

export interface ColumnAcl {
  name: string;
  acl: AclEntry[];
}

export interface DbObject extends ObjectRef {
  owner?: string;
  acl: AclEntry[];
  /** No ACL stored: these are the built-in defaults. */
  defaultAcl?: boolean;
  columns?: ColumnAcl[];
}

export type GrantOption = "perPrivilege" | "column" | "none";

export interface KindColumns {
  kind: ObjKind;
  privileges: string[];
  grantOption: GrantOption;
}

export interface DefaultAcl {
  creator: string;
  schema: string | null;
  objectType: string;
  acl: AclEntry[];
}

export interface ObjectCatalog {
  database: string | null;
  objects: DbObject[];
  columns: KindColumns[];
  defaultAcls: DefaultAcl[];
  notices: Notice[];
  truncated: boolean;
  /** PostgreSQL: schemas with functions / procedures the matrix does not list (extension members). */
  unlistedRoutines?: { schema: string; functions: number; procedures: number }[];
  tookMs: number;
}

export type ViaKind = "direct" | "role" | "public" | "owner" | "predefined" | "rule";

export interface Via {
  kind: ViaKind;
  role?: string;
  path?: string[];
  active: boolean;
  grantable: boolean;
}

export interface EffectiveRow {
  object: ObjectRef;
  privilege: string;
  via: Via[];
}

export interface Effective {
  principal: string;
  rows: EffectiveRow[];
  notes: string[];
  raw?: string;
  rawLabel?: string;
  notices: Notice[];
  tookMs: number;
}

export type Change =
  | {
      op: "create";
      key: PrincipalKey;
      role: boolean;
      attrs: Attrs;
      password?: string | null;
      roles?: PrincipalKey[];
      privileges?: MongoPrivilege[];
    }
  | { op: "alter"; key: PrincipalKey; attrs: Attrs }
  | { op: "password"; key: PrincipalKey; password: string | null }
  | { op: "rename"; key: PrincipalKey; to: PrincipalKey }
  | { op: "drop"; key: PrincipalKey; role: boolean; reassignTo?: string | null; dropOwned?: boolean }
  | { op: "grant"; key: PrincipalKey; object: ObjectRef; privileges: string[]; columns?: string[]; grantOption?: boolean }
  | { op: "revoke"; key: PrincipalKey; object: ObjectRef; privileges: string[]; columns?: string[]; grantOptionOnly?: boolean }
  | { op: "grantRole"; key: PrincipalKey; role: PrincipalKey; admin?: boolean; toRole?: boolean }
  | { op: "revokeRole"; key: PrincipalKey; role: PrincipalKey; toRole?: boolean }
  | { op: "defaultRoles"; key: PrincipalKey; roles: PrincipalKey[] }
  | {
      op: "defaultPrivileges";
      key: PrincipalKey;
      grant: boolean;
      database: string | null;
      creator: string;
      schema: string | null;
      objectType: string;
      privileges: string[];
      grantOption?: boolean;
    }
  | { op: "rolePrivileges"; key: PrincipalKey; grant: boolean; privileges: MongoPrivilege[] };

export interface PlannedStatement {
  /** Passwords shown as `***`. */
  text: string;
  database?: string;
  danger?: string;
}

export interface PlanView {
  statements: PlannedStatement[];
  notes: string[];
  /** How the statements run when it can surprise (no transaction, node by node…); highlighted. */
  warnings: string[];
  errors: string[];
  dangerous: boolean;
}

export type StepStatus = "done" | "failed" | "rolledBack" | "notRun";

export interface StepResult {
  text: string;
  status: StepStatus;
  database?: string;
  node?: string;
  error?: DbError;
  elapsedMs: number;
}

export interface ApplyOutcome {
  ok: boolean;
  steps: StepResult[];
  /** Redis: `aclfile` is configured (ACL SAVE writes it). */
  aclFile?: boolean;
  elapsedMs: number;
}

export interface DropCheck {
  facts: string[];
  ownsObjects: boolean;
  ownedDatabases: string[];
  sessions: number;
  isCurrent: boolean;
  notices: Notice[];
}

export interface UsersOpened {
  id: string;
  kind: DbKind;
  database: string | null;
  serverVersion: string | null;
  /** Another value than the page had before: the connection was changed. */
  connection: string;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const usersApi = {
  open: (connId: string) => call<UsersOpened>("users_open", { connId }),
  list: (id: string) => call<UserList>("users_list", { id }),
  catalog: (id: string, database: string | null) => call<ObjectCatalog>("users_catalog", { id, database }),
  columns: (id: string, database: string, schema: string | null, table: string) =>
    call<string[]>("users_columns", { id, database, schema, table }),
  effective: (id: string, principal: string, database: string | null) =>
    call<Effective>("users_effective", { id, principal, database }),
  plan: (id: string, changes: Change[]) => call<PlanView>("users_plan", { id, changes }),
  apply: (id: string, changes: Change[]) => call<ApplyOutcome>("users_apply", { id, changes }),
  dropCheck: (id: string, key: PrincipalKey, role: boolean) => call<DropCheck>("users_drop_check", { id, key, role }),
  aclSave: (id: string) => call<StepResult[]>("users_acl_save", { id }),
  dryRun: (id: string, user: string, line: string) => call<string>("users_dry_run", { id, user, line }),
  /** The connection was changed since the page opened: what it shows is from before. */
  moved: (id: string) => call<boolean>("users_moved", { id }),
  close: (id: string) => call<void>("users_close", { id }),
};

// ---- Keys ---------------------------------------------------------------------------------

/** Same as the backend's `PrincipalKey::id`: `name`, `name@host`, `db.name`. */
export function keyId(k: PrincipalKey): string {
  if (k.host !== undefined && k.host !== null) return `${k.name}@${k.host}`;
  if (k.db) return `${k.db}.${k.name}`;
  return k.name;
}

/** The kinds a database has. */
export function hasRoles(kind: DbKind): boolean {
  return kind === "postgres" || kind === "mysql" || kind === "mongodb";
}

/** Why a principal cannot be renamed here; `null` when it can. */
export function renameBlocked(kind: DbKind, p: Principal, currentUser: string | null, dropping: boolean): string | null {
  if (kind === "mongodb") return tr("users.mongoDBHasNoCommandRename");
  if (kind === "redis") return tr("users.redisACLHasNoRename");
  if (p.system) return tr("users.builtAccountsCantRenamed");
  if (dropping) return tr("users.alreadyDeletedPendingChanges");
  if (kind === "postgres" && p.id === currentUser) return tr("users.roleYoureLoggedPostgreSQLDoesnt");
  return null;
}

/** What a principal is called on this kind of database. */
export function principalWord(kind: DbKind, p: Pick<Principal, "kind"> | null): string {
  if (kind === "postgres") return p?.kind === "user" ? tr("users.userWord") : tr("users.role");
  if (kind === "redis") return tr("users.aclUser");
  return p?.kind === "role" ? tr("users.role") : tr("users.userWord");
}

export function filterPrincipals(list: Principal[], search: string, showSystem: boolean): Principal[] {
  const q = search.trim().toLowerCase();
  return list.filter((p) => (showSystem || !p.system) && (!q || p.id.toLowerCase().includes(q) || (p.comment ?? "").toLowerCase().includes(q)));
}

// ---- Objects ------------------------------------------------------------------------------

export const KIND_LABEL: Record<ObjKind, string> = {
  get global() { return tr("palette.global"); },
  get database() { return tr("library.database"); },
  get schema() { return tr("common.schemaLabel"); },
  get table() { return tr("common.table"); },
  get view() { return tr("users.view"); },
  get sequence() { return tr("users.sequence"); },
  get function() { return tr("users.function"); },
  get procedure() { return tr("users.procedure"); },
  get column() { return tr("common.column"); },
  get allTables() { return tr("users.allTablesSchema"); },
  get allSequences() { return tr("users.allSequencesSchema"); },
  get allFunctions() { return tr("users.allFunctionsSchema"); },
  get allProcedures() { return tr("users.allProceduresSchema"); },
  get collection() { return tr("explain.collection"); },
};

/** Stable key of an object (database, schema, name, detail). */
export function objKey(o: ObjectRef): string {
  return JSON.stringify([o.kind ?? "", o.database ?? "", o.schema ?? "", o.name ?? "", o.detail ?? ""]);
}

export function objLabel(o: ObjectRef): string {
  const kind = o.kind ?? "global";
  if (kind === "global") return o.name && o.name !== "admin" ? o.name : tr("users.global");
  if (kind === "database") return o.name ?? o.database ?? "";
  if (kind === "schema") return o.name ?? o.schema ?? "";
  if (kind === "allTables") return tr("users.allTablesViews", { schema: o.schema ?? "" });
  if (kind === "allSequences") return tr("users.allSequences", { schema: o.schema ?? "" });
  if (kind === "allFunctions") return tr("users.allFunctions", { schema: o.schema ?? "" });
  if (kind === "allProcedures") return tr("users.allProcedures", { schema: o.schema ?? "" });
  // PostgreSQL qualifies by schema; MySQL has no schema, so qualify by database instead.
  const base = [o.schema ?? o.database, o.name].filter(Boolean).join(".");
  if (kind === "column") return `${base}.${o.detail ?? ""}`;
  if (kind === "function" || kind === "procedure") return `${base}(${o.detail ?? ""})`;
  if (kind === "collection") return [o.database, o.name].filter(Boolean).join(".");
  return base;
}

/** A matrix cell: nothing, granted, granted with GRANT OPTION. */
export type CellState = 0 | 1 | 2;

/** The column of an object row: the object, or one of its columns. */
export interface CellRef {
  object: ObjectRef;
  privilege: string;
}

export function cellKey(c: CellRef): string {
  return `${objKey(c.object)}|${c.privilege}`;
}

/** The ACL entry of `grantee` on the object. */
export function aclOf(acl: AclEntry[], grantee: string): AclEntry | undefined {
  return acl.find((a) => a.grantee === grantee);
}

export function stateIn(acl: AclEntry[] | undefined, grantee: string, privilege: string): CellState {
  const e = acl ? aclOf(acl, grantee) : undefined;
  if (!e || !e.privs.includes(privilege)) return 0;
  return e.grantable?.includes(privilege) ? 2 : 1;
}

/** The object's row for a column cell: the table with `detail` = column name. */
export function columnRef(table: ObjectRef, column: string): ObjectRef {
  return { kind: "column", database: table.database, schema: table.schema, name: table.name, detail: column };
}

/** Current state of a cell for `grantee` in the catalog. */
export function currentState(obj: DbObject, grantee: string, privilege: string, column?: string): CellState {
  if (column !== undefined) {
    const col = obj.columns?.find((c) => c.name === column);
    return stateIn(col?.acl, grantee, privilege);
  }
  return stateIn(obj.acl, grantee, privilege);
}

/** Granted to PUBLIC (PostgreSQL): every role has it. */
export function publicHas(obj: DbObject, privilege: string): boolean {
  return stateIn(obj.acl, "", privilege) > 0;
}

/** Next state when a cell is clicked. With GRANT OPTION per privilege: none → granted → with option → none. */
export function nextState(s: CellState, grantOption: GrantOption): CellState {
  if (grantOption !== "perPrivilege") return s === 0 ? 1 : 0;
  return ((s + 1) % 3) as CellState;
}

export function columnsFor(cat: ObjectCatalog | null, kind: ObjKind): KindColumns | undefined {
  return cat?.columns.find((c) => c.kind === kind);
}

// ---- Pending edits ------------------------------------------------------------------------

export interface CellEdit {
  object: ObjectRef;
  privilege: string;
  from: CellState;
  to: CellState;
}

export interface CreateDraft {
  key: PrincipalKey;
  role: boolean;
  attrs: Attrs;
  password: string | null;
  roles: PrincipalKey[];
  privileges: MongoPrivilege[];
}

export interface MemberEdit {
  key: PrincipalKey;
  role: PrincipalKey;
  grant: boolean;
  admin: boolean;
  toRole: boolean;
}

export interface DropDraft {
  key: PrincipalKey;
  role: boolean;
  reassignTo: string | null;
  dropOwned: boolean;
}

export interface Pending {
  creates: CreateDraft[];
  /** Principal id → changed attributes. */
  alters: Record<string, { key: PrincipalKey; attrs: Attrs }>;
  passwords: Record<string, { key: PrincipalKey; password: string | null }>;
  /** Principal id → new name (MySQL: name and host). Runs after the other changes. */
  renames: Record<string, { key: PrincipalKey; to: PrincipalKey }>;
  /** Principal id → cell key → edit. */
  cells: Record<string, { key: PrincipalKey; role: boolean; edits: Record<string, CellEdit> }>;
  /** `member|role` → edit. */
  members: Record<string, MemberEdit>;
  defaultRoles: Record<string, { key: PrincipalKey; roles: PrincipalKey[] }>;
  defaultPrivs: Extract<Change, { op: "defaultPrivileges" }>[];
  rolePrivs: Extract<Change, { op: "rolePrivileges" }>[];
  drops: Record<string, DropDraft>;
}

export const EMPTY_PENDING: Pending = {
  creates: [],
  alters: {},
  passwords: {},
  renames: {},
  cells: {},
  members: {},
  defaultRoles: {},
  defaultPrivs: [],
  rolePrivs: [],
  drops: {},
};

/** Sets a cell; an edit back to where it started disappears. */
export function setCell(p: Pending, principal: { key: PrincipalKey; role: boolean }, cell: CellRef, from: CellState, to: CellState): Pending {
  const pid = keyId(principal.key);
  const k = cellKey(cell);
  const cur = p.cells[pid] ?? { key: principal.key, role: principal.role, edits: {} };
  const start = cur.edits[k]?.from ?? from;
  const edits = { ...cur.edits };
  if (start === to) delete edits[k];
  else edits[k] = { object: cell.object, privilege: cell.privilege, from: start, to };
  const cells = { ...p.cells };
  if (Object.keys(edits).length) cells[pid] = { ...cur, edits };
  else delete cells[pid];
  return { ...p, cells };
}

/** The state shown for a cell: pending, else current. */
export function shownState(p: Pending, pid: string, cell: CellRef, current: CellState): CellState {
  return p.cells[pid]?.edits[cellKey(cell)]?.to ?? current;
}

export function isEdited(p: Pending, pid: string, cell: CellRef): boolean {
  return !!p.cells[pid]?.edits[cellKey(cell)];
}

/**
 * Bulk selection: every cell of `cells` set to `to` (states clamped: no GRANT OPTION where the
 * kind has none). `current` gives each cell's state before any edit.
 */
export function setCells(
  p: Pending,
  principal: { key: PrincipalKey; role: boolean },
  cells: { cell: CellRef; current: CellState }[],
  to: CellState,
): Pending {
  let next = p;
  for (const { cell, current } of cells) next = setCell(next, principal, cell, current, to);
  return next;
}

export function setMember(p: Pending, e: MemberEdit, isMember: boolean, isAdmin: boolean): Pending {
  const k = `${keyId(e.key)}|${keyId(e.role)}`;
  const members = { ...p.members };
  // Back to how it is: nothing to do.
  if (e.grant === isMember && (!e.grant || e.admin === isAdmin)) delete members[k];
  else members[k] = e;
  return { ...p, members };
}

export function pendingCount(p: Pending): number {
  return (
    p.creates.length +
    Object.keys(p.alters).length +
    Object.keys(p.passwords).length +
    Object.keys(p.renames ?? {}).length +
    Object.values(p.cells).reduce((n, c) => n + Object.keys(c.edits).length, 0) +
    Object.keys(p.members).length +
    Object.keys(p.defaultRoles).length +
    p.defaultPrivs.length +
    p.rolePrivs.length +
    Object.keys(p.drops).length
  );
}

/** Pending edits of one principal (badge in the list). */
export function pendingOf(p: Pending, pid: string): number {
  return (
    (p.creates.some((c) => keyId(c.key) === pid) ? 1 : 0) +
    (p.alters[pid] ? 1 : 0) +
    (p.passwords[pid] ? 1 : 0) +
    (p.renames?.[pid] ? 1 : 0) +
    Object.keys(p.cells[pid]?.edits ?? {}).length +
    Object.keys(p.members).filter((k) => k.startsWith(`${pid}|`)).length +
    (p.defaultRoles[pid] ? 1 : 0) +
    p.defaultPrivs.filter((c) => keyId(c.key) === pid).length +
    p.rolePrivs.filter((c) => keyId(c.key) === pid).length +
    (p.drops[pid] ? 1 : 0)
  );
}

/**
 * How the pending work is counted everywhere (toolbar, bar at the bottom, preview, tab):
 * "改动" is always the merged changes; the ticks follow in brackets when they differ
 * (`3 项改动（6 处勾选）`); `verb` goes before the brackets (`3 项改动待执行（6 处勾选）`).
 */
export function changeCountText(changes: number, ticks: number, verb = ""): string {
  return ticks > changes ? tr("users.changesTicks", { changes, verb, ticks }) : tr("users.changes", { changes, verb });
}

/** The changed attributes of a draft (`undefined` keys left out); `null` when nothing changed. */
export function diffAttrs(orig: Attrs, draft: Attrs): Attrs | null {
  const out: Record<string, unknown> = {};
  for (const k of Object.keys(draft) as (keyof Attrs)[]) {
    const a = orig[k];
    const b = draft[k];
    if (b === undefined) continue;
    if (JSON.stringify(a ?? null) !== JSON.stringify(b ?? null)) out[k] = b;
  }
  return Object.keys(out).length ? (out as Attrs) : null;
}

// ---- Changes ------------------------------------------------------------------------------

const TABLE_LIKE: ObjKind[] = ["table", "view"];

type Family = "tables" | "sequences" | "functions" | "procedures";

/** The matrix kinds a bulk object stands for, and the bulk kind. */
const FAMILIES: Record<Family, { kinds: ObjKind[]; bulk: ObjKind }> = {
  tables: { kinds: TABLE_LIKE, bulk: "allTables" },
  sequences: { kinds: ["sequence"], bulk: "allSequences" },
  // `ALL FUNCTIONS` is plain, aggregate and window functions (the matrix's function rows);
  // procedures are separate rows and `ALL PROCEDURES` (PostgreSQL 11+). Never `ALL ROUTINES`:
  // each bulk statement covers exactly one kind of row.
  functions: { kinds: ["function"], bulk: "allFunctions" },
  procedures: { kinds: ["procedure"], bulk: "allProcedures" },
};

function familyOf(kind: ObjKind | null): Family | null {
  for (const [f, d] of Object.entries(FAMILIES) as [Family, (typeof FAMILIES)[Family]][]) if (kind && d.kinds.includes(kind)) return f;
  return null;
}

/**
 * PostgreSQL: grants / revokes of one privilege on every table and view of a schema become one
 * `… ON ALL TABLES IN SCHEMA` (likewise sequences, functions and procedures). Only with the
 * whole schema in the catalog, and for functions / procedures only when the schema has none
 * the matrix leaves out (extension members): the bulk statement must reach exactly the rows
 * that were ticked.
 */
function coalesceSchemas(
  edits: CellEdit[],
  catalogs: Record<string, ObjectCatalog | undefined>,
): { merged: { object: ObjectRef; privilege: string; from: CellState; to: CellState }[]; rest: CellEdit[] } {
  const groups = new Map<string, CellEdit[]>();
  for (const e of edits) {
    const family = familyOf(e.object.kind);
    if (!family) continue;
    const g = JSON.stringify([family, e.object.database, e.object.schema, e.privilege, e.from, e.to]);
    const list = groups.get(g) ?? [];
    list.push(e);
    groups.set(g, list);
  }
  const used = new Set<CellEdit>();
  const merged: { object: ObjectRef; privilege: string; from: CellState; to: CellState }[] = [];
  const ident = (o: ObjectRef) => `${o.kind}:${o.name}(${o.detail ?? ""})`;
  for (const [g, list] of groups) {
    const [family, database, schema] = JSON.parse(g) as [Family, string, string];
    const cat = catalogs[database ?? ""];
    if (!cat || cat.truncated || list.length < 2) continue;
    if (family === "functions" || family === "procedures") {
      const hidden = cat.unlistedRoutines?.find((u) => u.schema === schema);
      if (hidden && (family === "functions" ? hidden.functions : hidden.procedures) > 0) continue;
    }
    const kinds = FAMILIES[family].kinds;
    const all = cat.objects.filter((o) => o.kind && kinds.includes(o.kind) && o.schema === schema && o.database === database);
    const names = new Set(list.map((e) => ident(e.object)));
    if (all.length !== list.length || !all.every((o) => names.has(ident(o)))) continue;
    list.forEach((e) => used.add(e));
    merged.push({
      object: { kind: FAMILIES[family].bulk, database, schema },
      privilege: list[0].privilege,
      from: list[0].from,
      to: list[0].to,
    });
  }
  return { merged, rest: edits.filter((e) => !used.has(e)) };
}

/** The changes of a principal's matrix edits, merged per object. */
export function cellChanges(
  kind: DbKind,
  principal: { key: PrincipalKey; role: boolean },
  edits: CellEdit[],
  catalogs: Record<string, ObjectCatalog | undefined>,
): Change[] {
  const key = principal.key;
  if (kind === "mongodb") {
    // Rows are databases, columns are roles: granting a role of that database.
    return edits.map((e) => {
      const role: PrincipalKey = { name: e.privilege, db: e.object.database ?? e.object.name ?? "admin" };
      return e.to > 0
        ? { op: "grantRole" as const, key, role, toRole: principal.role }
        : { op: "revokeRole" as const, key, role, toRole: principal.role };
    });
  }
  let rows: { object: ObjectRef; privilege: string; from: CellState; to: CellState }[] = edits;
  if (kind === "postgres") {
    const { merged, rest } = coalesceSchemas(edits, catalogs);
    rows = [...merged, ...rest];
  }
  // Group: op + object (+ column) + option → privileges.
  type G = { op: "grant" | "revoke"; object: ObjectRef; columns: string[]; option: boolean; privileges: string[] };
  const groups = new Map<string, G>();
  const add = (op: G["op"], object: ObjectRef, privilege: string, option: boolean) => {
    const isCol = object.kind === "column";
    const target: ObjectRef = isCol ? { ...object, detail: undefined } : object;
    const columns = isCol ? [object.detail ?? ""] : [];
    // Columns: one change per privilege and table, the columns listed together.
    const g = JSON.stringify([op, objKey(target), option, isCol ? privilege : ""]);
    const cur = groups.get(g);
    if (cur) {
      if (isCol) {
        if (!cur.columns.includes(columns[0])) cur.columns.push(columns[0]);
      } else if (!cur.privileges.includes(privilege)) cur.privileges.push(privilege);
    } else groups.set(g, { op, object: target, columns, option, privileges: [privilege] });
  };
  for (const e of rows) {
    if (e.to > e.from) {
      // none → granted / with option; granted → with option (GRANT … WITH GRANT OPTION adds it).
      add("grant", e.object, e.privilege, e.to === 2);
    } else if (e.to === 0) {
      add("revoke", e.object, e.privilege, false);
    } else {
      // with option → granted: only the option goes.
      add("revoke", e.object, e.privilege, true);
    }
  }
  return [...groups.values()].map((g) =>
    g.op === "grant"
      ? { op: "grant", key, object: g.object, privileges: g.privileges, columns: g.columns, grantOption: g.option }
      : { op: "revoke", key, object: g.object, privileges: g.privileges, columns: g.columns, grantOptionOnly: g.option },
  );
}

/** Every pending edit as changes for the backend (it orders them: roles, grants, drops). */
export function toChanges(kind: DbKind, p: Pending, catalogs: Record<string, ObjectCatalog | undefined>): Change[] {
  const out: Change[] = [];
  for (const c of p.creates) {
    out.push({ op: "create", key: c.key, role: c.role, attrs: c.attrs, password: c.password, roles: c.roles, privileges: c.privileges });
  }
  for (const a of Object.values(p.alters)) out.push({ op: "alter", key: a.key, attrs: a.attrs });
  for (const pw of Object.values(p.passwords)) out.push({ op: "password", key: pw.key, password: pw.password });
  for (const m of Object.values(p.members)) {
    out.push(
      m.grant
        ? { op: "grantRole", key: m.key, role: m.role, admin: m.admin, toRole: m.toRole }
        : { op: "revokeRole", key: m.key, role: m.role, toRole: m.toRole },
    );
  }
  for (const d of Object.values(p.defaultRoles)) out.push({ op: "defaultRoles", key: d.key, roles: d.roles });
  for (const c of Object.values(p.cells)) out.push(...cellChanges(kind, c, Object.values(c.edits), catalogs));
  out.push(...p.defaultPrivs, ...p.rolePrivs);
  // The backend runs renames after everything that still names the old account.
  for (const r of Object.values(p.renames ?? {})) out.push({ op: "rename", key: r.key, to: r.to });
  for (const d of Object.values(p.drops)) {
    out.push({ op: "drop", key: d.key, role: d.role, reassignTo: d.reassignTo, dropOwned: d.dropOwned });
  }
  return out;
}

/** One line for the pending list. Never contains a password. */
/** A change as the pending list and the confirm dialog show it; `drop` ones are in red. */
export function summarizeChange(c: Change): { text: string; drop: boolean } {
  return { text: describeChange(c), drop: c.op === "drop" };
}

export function describeChange(c: Change): string {
  const who = keyId(c.key);
  switch (c.op) {
    case "create":
      return tr("users.newRoleWho", { roleWord: c.role ? tr("users.roleWord") : tr("users.user"), who, passwordNote: c.password ? tr("users.password") : "" });
    case "alter":
      return tr("users.changeAttributes", { who, keys: Object.keys(c.attrs).join(tr("common.listSep")) });
    case "password":
      return c.password === null ? tr("users.removePasswordWho", { who }) : tr("users.changePassword", { who });
    case "rename":
      return tr("users.renameWho", { who, to: keyId(c.to) });
    case "drop":
      return tr("users.deleteWho", { who });
    case "grant":
      return tr("users.grantWho", { who, privileges: c.privileges.join(", "), columns: c.columns?.length ? ` (${c.columns.join(", ")})` : "", object: objLabel(c.object), grantable: c.grantOption ? tr("users.grantable") : "" });
    case "revoke":
      return `${c.grantOptionOnly ? tr("users.revokeGrantOption") : tr("users.revoke")} ${who} ${c.privileges.join(", ")}${c.columns?.length ? ` (${c.columns.join(", ")})` : ""} ON ${objLabel(c.object)}`;
    case "grantRole":
      return tr("users.grantRole", { role: keyId(c.role), who, admin: c.admin ? tr("users.admin") : "" });
    case "revokeRole":
      return tr("users.revokeRole", { who, role: keyId(c.role) });
    case "defaultRoles":
      return tr("users.defaultRoles", { who, roles: c.roles.map(keyId).join(", ") || tr("users.noneWord") });
    case "defaultPrivileges":
      return tr("users.createdLater", { action: c.grant ? tr("users.defaultGrant") : tr("users.defaultRevoke"), who, privileges: c.privileges.join(", "), objectType: c.objectType, creator: c.creator, schema: c.schema ?? tr("users.allSchemas") });
    case "rolePrivileges":
      return tr("users.roleWho", { direction: c.grant ? tr("users.toRole") : tr("users.fromRole"), who, action: c.grant ? tr("users.add") : tr("users.removeWord"), privileges: c.privileges.map((p) => p.actions.join("/")).join("; ") });
  }
}

// ---- After a run ----------------------------------------------------------------------------

/**
 * After a run (that may have stopped halfway): drops what has already happened, so what is
 * left is what still needs doing. Cells already in their target state, creates of principals
 * that exist, drops of ones that are gone, attributes equal to the current ones.
 * Passwords are always dropped (a run that got that far set them; a new one is easy to type).
 */
export function rebase(
  p: Pending,
  list: UserList,
  catalogs: Record<string, ObjectCatalog | undefined>,
  passwordsDone: Set<string>,
): Pending {
  const byId = new Map(list.principals.map((x) => [x.id, x]));
  const creates = p.creates.filter((c) => !byId.has(keyId(c.key)));
  const alters: Pending["alters"] = {};
  for (const [id, a] of Object.entries(p.alters)) {
    const cur = byId.get(id);
    const left = cur ? diffAttrs(cur.attrs, a.attrs) : a.attrs;
    if (left) alters[id] = { key: a.key, attrs: left };
  }
  const passwords: Pending["passwords"] = {};
  for (const [id, pw] of Object.entries(p.passwords)) if (!passwordsDone.has(id) && byId.has(id)) passwords[id] = pw;
  // A rename is done when the new name exists and the old one is gone.
  const renames: Pending["renames"] = {};
  for (const [id, r] of Object.entries(p.renames ?? {})) if (byId.has(id) && !byId.has(keyId(r.to))) renames[id] = r;
  const cells: Pending["cells"] = {};
  for (const [id, c] of Object.entries(p.cells)) {
    const edits: Record<string, CellEdit> = {};
    for (const [k, e] of Object.entries(c.edits)) {
      const now = stateNow(e.object, e.privilege, id, catalogs);
      if (now === undefined || now !== e.to) edits[k] = { ...e, from: now ?? e.from };
    }
    if (Object.keys(edits).length) cells[id] = { ...c, edits };
  }
  const members: Pending["members"] = {};
  for (const [k, m] of Object.entries(p.members)) {
    const has = list.memberships.find((x) => x.member === keyId(m.key) && x.role === keyId(m.role));
    const done = m.grant ? !!has && has.admin === m.admin : !has;
    if (!done) members[k] = m;
  }
  const drops: Pending["drops"] = {};
  for (const [id, d] of Object.entries(p.drops)) if (byId.has(id)) drops[id] = d;
  return {
    creates,
    alters,
    passwords,
    renames,
    cells,
    members,
    defaultRoles: {},
    defaultPrivs: [],
    rolePrivs: [],
    drops,
  };
}

/** A cell's state in freshly read catalogs; `undefined` when no catalog has the object. */
function stateNow(object: ObjectRef, privilege: string, grantee: string, catalogs: Record<string, ObjectCatalog | undefined>): CellState | undefined {
  const own = catalogs[object.database ?? ""];
  const cats = [own, ...Object.values(catalogs).filter((c) => c !== own)].filter((c): c is ObjectCatalog => !!c);
  const same = (x: ObjectRef, kinds: (ObjKind | null)[]) =>
    kinds.includes(x.kind) && (x.database ?? "") === (object.database ?? "") && (x.schema ?? "") === (object.schema ?? "") && x.name === object.name;
  for (const cat of cats) {
    if (object.kind === "column") {
      const t = cat.objects.find((o) => same(o, ["table", "view"]));
      if (t) return currentState(t, grantee, privilege, object.detail);
    } else {
      const o = cat.objects.find((x) => same(x, [object.kind]) && (x.detail ?? "") === (object.detail ?? ""));
      if (o) return currentState(o, grantee, privilege);
    }
  }
  return undefined;
}

// ---- Effective --------------------------------------------------------------------------------

export function viaLabel(v: Via): string {
  switch (v.kind) {
    case "direct":
      return tr("users.grantedDirectly");
    case "role":
      return tr("users.roleRole", { role: v.role ?? "" });
    case "public":
      return "PUBLIC";
    case "owner":
      return tr("users.ownerLabel");
    case "predefined":
      return tr("users.builtRole", { role: v.role ?? "" });
    case "rule":
      return tr("users.aclRule");
  }
}

export function filterEffective(rows: EffectiveRow[], search: string, onlyDirect: boolean): EffectiveRow[] {
  const q = search.trim().toLowerCase();
  return rows.filter(
    (r) =>
      (!onlyDirect || r.via.some((v) => v.kind === "direct")) &&
      (!q ||
        objLabel(r.object).toLowerCase().includes(q) ||
        r.privilege.toLowerCase().includes(q) ||
        r.via.some((v) => (v.role ?? "").toLowerCase().includes(q))),
  );
}

/** Effective rows grouped by object, in order of first appearance. */
export function groupByObject(rows: EffectiveRow[]): { object: ObjectRef; rows: EffectiveRow[] }[] {
  const out = new Map<string, { object: ObjectRef; rows: EffectiveRow[] }>();
  for (const r of rows) {
    const k = objKey(r.object);
    const g = out.get(k) ?? { object: r.object, rows: [] };
    g.rows.push(r);
    out.set(k, g);
  }
  return [...out.values()];
}

// ---- Matrix rows ------------------------------------------------------------------------------

export interface MatrixGroup {
  /** `db` or `db/schema`. */
  id: string;
  label: string;
  objects: DbObject[];
}

/**
 * Objects grouped by database / schema, filtered by `search` (name, schema) and by the kinds
 * shown. Databases and schemas themselves come first in their group.
 */
export function matrixGroups(cat: ObjectCatalog, search: string, kinds: Set<ObjKind> | null): MatrixGroup[] {
  const q = search.trim().toLowerCase();
  const groups = new Map<string, MatrixGroup>();
  for (const o of cat.objects) {
    if (kinds && o.kind && !kinds.has(o.kind)) continue;
    if (q && !objLabel(o).toLowerCase().includes(q)) continue;
    const top = o.kind === "global" || o.kind === "database";
    const id = top ? "" : o.schema ? `${o.database ?? ""}/${o.schema}` : (o.database ?? "");
    const label = top ? tr("users.globalDatabases") : o.schema ? `${o.schema}` : (o.database ?? "");
    const g = groups.get(id) ?? { id, label, objects: [] };
    g.objects.push(o);
    groups.set(id, g);
  }
  // Natural order (t2 before t10); the schema / database row first, routines last as before.
  const rank = (o: DbObject) => (o.kind === "global" || o.kind === "database" || o.kind === "schema" ? 0 : o.kind === "function" || o.kind === "procedure" ? 2 : 1);
  const top = (o: DbObject) => o.kind === "global" || o.kind === "database";
  for (const g of groups.values()) {
    if (g.id === "" && g.objects.every(top)) {
      // 全局和库: global first, then databases by name
      g.objects.sort((a, b) => Number(a.kind !== "global") - Number(b.kind !== "global") || NATURAL.compare(a.name ?? "", b.name ?? ""));
    } else {
      g.objects.sort((a, b) => rank(a) - rank(b) || NATURAL.compare(a.name ?? "", b.name ?? ""));
    }
  }
  return [...groups.values()];
}

export const NATURAL = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });

/** Flattened rows of the matrix: group headers, then objects of open groups, then their columns. */
export type MatrixRow =
  | { t: "group"; group: MatrixGroup; open: boolean }
  | { t: "object"; object: DbObject }
  | { t: "column"; table: DbObject; column: string };

export function matrixRows(
  groups: MatrixGroup[],
  collapsed: Set<string>,
  expanded: Record<string, string[] | undefined>,
): MatrixRow[] {
  const rows: MatrixRow[] = [];
  for (const g of groups) {
    const open = !collapsed.has(g.id);
    rows.push({ t: "group", group: g, open });
    if (!open) continue;
    for (const o of g.objects) {
      rows.push({ t: "object", object: o });
      const cols = expanded[objKey(o)];
      if (cols) for (const c of cols) rows.push({ t: "column", table: o, column: c });
    }
  }
  return rows;
}

// ---- Passwords ----------------------------------------------------------------------------

const LOWER = "abcdefghijkmnopqrstuvwxyz";
const UPPER = "ABCDEFGHJKLMNPQRSTUVWXYZ";
const DIGITS = "23456789";
// No quotes, backslash, `@`, `:` or `/` (break URLs and some shells); no space.
const SYMBOLS = "-_.!#%^*+=~";

function pick(set: string, rnd: Uint32Array, i: number): string {
  return set[rnd[i] % set.length];
}

/** A random password with lower / upper case letters, digits and symbols. */
export function generatePassword(length = 24, random: (n: number) => Uint32Array = cryptoRandom): string {
  const n = Math.max(12, Math.min(128, length));
  const all = LOWER + UPPER + DIGITS + SYMBOLS;
  const rnd = random(n * 2);
  const chars = [pick(LOWER, rnd, 0), pick(UPPER, rnd, 1), pick(DIGITS, rnd, 2), pick(SYMBOLS, rnd, 3)];
  for (let i = 4; i < n; i++) chars.push(pick(all, rnd, i));
  // Shuffle so the four guaranteed classes are not always first.
  for (let i = chars.length - 1; i > 0; i--) {
    const j = rnd[n + i] % (i + 1);
    [chars[i], chars[j]] = [chars[j], chars[i]];
  }
  return chars.join("");
}

function cryptoRandom(n: number): Uint32Array {
  const a = new Uint32Array(n);
  crypto.getRandomValues(a);
  return a;
}

// ---- Redis rules ------------------------------------------------------------------------------

/** One rule per line or separated by spaces → list (empty lines dropped). */
export function splitRules(text: string): string[] {
  return text
    .split(/\s+/)
    .map((s) => s.trim())
    .filter(Boolean);
}

/** Rules that would let anybody in through a user, to warn about. */
export function redisWarnings(attrs: Attrs): string[] {
  const out: string[] = [];
  if (attrs.nopass) out.push(tr("users.nopassAnyoneLogUserWithout"));
  if (attrs.commands?.some((c) => c === "+@all" || c === "allcommands")) out.push(tr("users.allRunEveryCommandIncluding"));
  if (attrs.commands?.some((c) => c === "+@dangerous")) out.push(tr("users.dangerousIncludesDangerousCommandsSu"));
  return out;
}

// ---- Built-in lists (forms) -------------------------------------------------------------------

export const PG_DEFAULT_OBJECT_TYPES = ["TABLES", "SEQUENCES", "FUNCTIONS", "TYPES", "SCHEMAS"] as const;

export const PG_DEFAULT_PRIVS: Record<string, string[]> = {
  TABLES: ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"],
  SEQUENCES: ["USAGE", "SELECT", "UPDATE"],
  FUNCTIONS: ["EXECUTE"],
  TYPES: ["USAGE"],
  SCHEMAS: ["USAGE", "CREATE"],
};

/** PostgreSQL letters of `pg_default_acl.defaclobjtype` → object type. */
export const MYSQL_PLUGINS = ["caching_sha2_password", "mysql_native_password", "sha256_password"];

export const MONGO_MECHANISMS = ["SCRAM-SHA-256", "SCRAM-SHA-1"];

/** The question before 刷新 drops changes not run yet, once the connection leads elsewhere. Only
 *  what is on the page goes: nothing in the database changes, so it doesn't say it does. */
export function dropChangesConfirm(countText: string) {
  return {
    title: tr("users.refreshDropsChanges"),
    message: tr("users.haventRunLostIncludingAny", { countText }),
    confirmLabel: tr("common.refresh"),
    tone: "danger" as const,
    summary: null,
  };
}
