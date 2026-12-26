// Saved connections, connection status and the lazily loaded schema tree.
import { create } from "zustand";

import { forgetFkDenied, useNovice } from "@/stores/novice";

import { handleHostKeyError, MAX_HOST_KEY_PROMPTS } from "@/components/connection/HostKeyDialog";
import { traceAfterPaint, traceMark } from "@/lib/trace";
import { api, isAuthError, toDbError } from "@/lib/api";
import { onPlaceChanged, type Place } from "@/lib/place";
import { bytesId, dbIndex, dbName, filterPattern } from "@/lib/redis";
import type {
  AppInfo,
  CompletionTable,
  TableLink,
  ConnectionConfig,
  DbError,
  KvBytes,
  KvDatabase,
  MissingFile,
  ScannedKey,
  TableInfo,
  TableRef,
  TunnelEvent,
} from "@/lib/types";

import { useUi } from "./ui";
import { tr } from "@/i18n";
import { showDrift } from "@/stores/backupAsk";

/** Tree node keys. `\u001f` cannot appear in identifiers typed by humans. */
const SEP = "\u001f";
export const nodeKey = {
  conn: (id: string) => `c${SEP}${id}`,
  db: (id: string, db: string) => `d${SEP}${id}${SEP}${db}`,
  schema: (id: string, db: string, schema: string) => `s${SEP}${id}${SEP}${db}${SEP}${schema}`,
  table: (id: string, t: TableRef) =>
    `t${SEP}${id}${SEP}${t.database}${SEP}${t.schema ?? ""}${SEP}${t.name}`,
  /** Redis key folder; `prefix` ends with the separator. */
  folder: (id: string, db: string, prefix: string) => `f${SEP}${id}${SEP}${db}${SEP}${prefix}`,
  key: (id: string, db: string, key: KvBytes) => `k${SEP}${id}${SEP}${db}${SEP}${bytesId(key)}`,
};
/** Key for the table list of a database (schema = null) or schema. */
export const tablesKey = (id: string, db: string, schema: string | null) =>
  `${id}${SEP}${db}${SEP}${schema ?? ""}`;
/** Key for per-database data (schema list, completion). */
export const schemasKey = (id: string, db: string) => `${id}${SEP}${db}`;

export type ConnState = "idle" | "connecting" | "connected" | "error";

/** Keys of one Redis database loaded so far (SCAN batches). */
export interface RedisKeyList {
  keys: ScannedKey[];
  /** SCAN cursor; "0" = complete. */
  cursor: string;
  /** MATCH pattern the list was scanned with. */
  pattern: string | null;
  loading: boolean;
  error?: DbError;
}

/** Keys per SCAN batch in the tree. */
export const SCAN_BATCH = 500;

export interface ConnStatus {
  state: ConnState;
  serverVersion?: string;
  error?: DbError;
}

export interface ConnectionsState {
  appInfo: AppInfo | null;
  configs: ConnectionConfig[];
  /** Where each connection leads, read with `configs`. The tree of one that now leads elsewhere
   *  is dropped in the same step, so what the tree shows is always of the place here. */
  places: Record<string, Place>;
  loaded: boolean;
  status: Record<string, ConnStatus>;
  databases: Record<string, string[]>;
  /** `[]` = engine has no schema level. */
  schemas: Record<string, string[]>;
  tables: Record<string, TableInfo[]>;
  completion: Record<string, CompletionTable[]>;
  /** Foreign keys and virtual relations per database (JOIN completion, 跳到关联行). */
  links: Record<string, TableLink[]>;
  /** Redis: key counts per database (INFO keyspace), by connection id. */
  redisDbs: Record<string, KvDatabase[]>;
  /** Redis: loaded keys per database, by `schemasKey(id, "db0")`. */
  redisKeys: Record<string, RedisKeyList>;
  loading: Record<string, boolean>;
  nodeErrors: Record<string, DbError | undefined>;
  expanded: Record<string, boolean>;
  selected: string | null;
  filter: string;
  /** Connection whose password must be asked before connecting. */
  passwordPrompt: { id: string; resolve: (pw: string | null) => void } | null;
  /** SSH tunnel state per connection id (from `tunnel` events). */
  tunnels: Record<string, TunnelEvent>;
  /** Files (SQLite database, SSH keys, certificates) a connection refers to that are not on this machine. */
  missingFiles: Record<string, MissingFile[]>;

  init: () => Promise<void>;
  reloadConfigs: () => Promise<void>;
  refreshMissingFiles: () => Promise<void>;
  getConfig: (id: string) => ConnectionConfig | undefined;
  connect: (id: string) => Promise<boolean>;
  /** `false` when the user kept the connection (open transactions, 取消). */
  disconnect: (id: string, opts?: { force?: boolean }) => Promise<boolean>;
  /** Returns what to tell the user when some of its backups couldn't be deleted. */
  remove: (id: string, keepNotes?: boolean, deleteBackups?: boolean) => Promise<string | null>;
  toggle: (key: string, open?: boolean) => void;
  expandConnection: (id: string) => Promise<void>;
  expandDatabase: (id: string, db: string) => Promise<void>;
  expandSchema: (id: string, db: string, schema: string) => Promise<void>;
  refresh: (id: string, db?: string, schema?: string | null) => Promise<void>;
  loadCompletion: (id: string, db: string) => Promise<CompletionTable[]>;
  /** Foreign keys and virtual relations of a MySQL / PostgreSQL / SQLite database (cached). */
  loadLinks: (id: string, db: string) => Promise<TableLink[]>;
  /** Virtual relations changed (ER diagram): read again next time. */
  forgetLinks: (id: string, db: string) => void;
  defaultDatabase: (id: string) => string | null;
  setShowSystemDatabases: (id: string, show: boolean) => Promise<void>;
  setSelected: (key: string | null) => void;
  setFilter: (f: string) => void;
  /** Redis: loads the first (or, with `more`, the next) batch of keys of a database. */
  scanKeys: (id: string, db: string, more?: boolean) => Promise<void>;
  refreshRedisCounts: (id: string) => Promise<void>;
  /** Redis: keys changed outside the tree (a restore, its undo, a console command): the
   * counts and the key lists already loaded (of database `db`, or all) are read again. */
  redisChanged: (id: string, db?: number) => Promise<void>;
  /** Redis: forget a deleted key without rescanning. */
  dropKey: (id: string, db: number, key: KvBytes) => void;
  /** Redis: follow a rename in the loaded key list. */
  renameKey: (id: string, db: number, from: KvBytes, to: KvBytes) => void;
  onTunnelEvent: (e: TunnelEvent) => void;
}

/**
 * Profiles whose password was typed this run (not saved to the keychain): the backend keeps
 * it in memory until the app quits, so connecting again — also after 断开连接 — does not ask.
 * It is never written to disk. A rejected password is forgotten and asked for again, and so is
 * one for a connection that now leads to another server or account (`reloadConfigs`).
 */
const typedPasswords = new Set<string>();

type DisconnectGuard = (connId: string, action: string) => Promise<boolean>;
let disconnectGuard: DisconnectGuard | null = null;

/**
 * The tabs store asks here before a connection's sessions are dropped (open transactions
 * are committed or rolled back first, or the user cancels).
 */
/** `database` (`schema`; `undefined` = every schema) of `connId` may have changed structure. */
export type SchemaListener = (connId: string, database: string | undefined, schema: string | null | undefined) => void;
const schemaListeners = new Set<SchemaListener>();

/**
 * Called whenever the sidebar reloads tables: after the designer or a table operation saved,
 * after DDL in a query tab, and when the user refreshes. Open ER diagrams reload on it.
 */
export function onSchemaRefresh(fn: SchemaListener): () => void {
  schemaListeners.add(fn);
  return () => {
    schemaListeners.delete(fn);
  };
}

export function setDisconnectGuard(guard: DisconnectGuard) {
  disconnectGuard = guard;
}

/** Ask before dropping the connection's sessions; `true` = go ahead. */
export function confirmDropSessions(connId: string, action: string): Promise<boolean> {
  return disconnectGuard ? disconnectGuard(connId, action) : Promise.resolve(true);
}

/** The backend already holds a typed password for this profile (saved via the dialog). */
export function markPasswordTyped(id: string) {
  typedPasswords.add(id);
}

/** Connection `id` with nothing read and nothing open. */
function dropped(s: ConnectionsState, id: string): Partial<ConnectionsState> {
  const drop = <T,>(rec: Record<string, T>) => Object.fromEntries(Object.entries(rec).filter(([k]) => !k.includes(id)));
  return {
    status: { ...s.status, [id]: { state: "idle" } },
    databases: drop(s.databases),
    schemas: drop(s.schemas),
    tables: drop(s.tables),
    completion: drop(s.completion),
    links: drop(s.links),
    redisDbs: drop(s.redisDbs),
    redisKeys: drop(s.redisKeys),
    expanded: drop(s.expanded),
    nodeErrors: drop(s.nodeErrors),
  };
}

/** Kept as they were when they can't be read (never in practice); the backend still checks. */
async function readPlaces(): Promise<Record<string, Place>> {
  try {
    return (await api.connectionPlaces()) ?? {};
  } catch {
    return useConnections.getState().places;
  }
}

/** Taken before reading something for the tree: says afterwards whether the connection still
 *  leads there. What was read is of no use otherwise. */
function holds(id: string): () => boolean {
  const key = useConnections.getState().places[id]?.key;
  return () => useConnections.getState().places[id]?.key === key;
}

export const useConnections = create<ConnectionsState>((set, get) => ({
  appInfo: null,
  configs: [],
  places: {},
  loaded: false,
  status: {},
  databases: {},
  schemas: {},
  tables: {},
  completion: {},
  links: {},
  redisDbs: {},
  redisKeys: {},
  loading: {},
  nodeErrors: {},
  expanded: {},
  selected: null,
  filter: "",
  passwordPrompt: null,
  tunnels: {},
  missingFiles: {},

  init: async () => {
    const [appInfo, configs, places, tunnels] = await Promise.all([
      api.appInfo(),
      api.listConnections(),
      readPlaces(),
      api.tunnelStates().catch(() => [] as TunnelEvent[]),
    ]);
    set({ appInfo, configs, places, loaded: true, tunnels: Object.fromEntries(tunnels.map((t) => [t.connId, t])) });
    useNovice.getState().apply(appInfo.novice);
    void get().refreshMissingFiles();
    // A file copied over (or a drive mounted) while the app runs: check again on coming back.
    window.addEventListener("focus", () => void get().refreshMissingFiles());
  },

  refreshMissingFiles: async () => {
    const missingFiles = await api.connectionMissingFiles().catch(() => get().missingFiles);
    set({ missingFiles });
  },

  onTunnelEvent: (e) =>
    set((s) => {
      const tunnels = { ...s.tunnels };
      if (e.state === "closed") delete tunnels[e.connId];
      else tunnels[e.connId] = e;
      return { tunnels };
    }),

  reloadConfigs: async () => {
    const [configs, remembered, places] = await Promise.all([api.listConnections(), api.typedPasswords().catch(() => null), readPlaces()]);
    // Forgotten there with the old address (a save, an import): ask before connecting.
    if (remembered) for (const id of typedPasswords) if (!remembered.includes(id)) typedPasswords.delete(id);
    set((s) => {
      // One that leads elsewhere now: nothing that was read there stays (tables, keys, links).
      const moved = Object.keys(places).filter((id) => s.places[id] && s.places[id].key !== places[id].key);
      return { configs, places, ...moved.reduce<Partial<ConnectionsState>>((acc, id) => ({ ...acc, ...dropped({ ...s, ...acc }, id) }), {}) };
    });
    void get().refreshMissingFiles();
  },

  getConfig: (id) => get().configs.find((c) => c.id === id),

  connect: async (id) => {
    const st = get().status[id];
    if (st?.state === "connected") return true;
    forgetFkDenied(id);
    const cfg = get().getConfig(id);
    if (!cfg) return false;

    let password: string | null = null;
    if (cfg.kind !== "sqlite" && !cfg.savePassword && !typedPasswords.has(id)) {
      password = await new Promise<string | null>((resolve) =>
        set({ passwordPrompt: { id, resolve } }),
      );
      set({ passwordPrompt: null });
      if (password === null) return false;
    }

    const still = holds(id);
    set((s) => ({ status: { ...s.status, [id]: { state: "connecting" } } }));
    try {
      let info;
      // First connection to an SSH server: confirm its fingerprint in the app, then retry. Each
      // unknown hop of a jump chain asks in turn. A changed key is shown and refused (no way to
      // accept it from here).
      for (let attempt = 0; ; attempt++) {
        try {
          info = await api.connect(id, password);
          break;
        } catch (e) {
          const err = toDbError(e);
          // A changed key: a warning card over the main area, never a way to accept it.
          const changed = (k: typeof err) => useUi.getState().setHostKeyAlert({ connId: id, error: k });
          if (attempt >= MAX_HOST_KEY_PROMPTS || !(await handleHostKeyError(err, api.trustHostKey, changed))) throw e;
        }
      }
      // Changed to lead elsewhere meanwhile: those aren't its databases any more.
      if (!still()) return await get().connect(id);
      if (password !== null) typedPasswords.add(id);
      set((s) => ({
        status: { ...s.status, [id]: { state: "connected", serverVersion: info.serverVersion } },
        databases: { ...s.databases, [id]: info.databases },
      }));
      checkDrift(id, cfg.database ?? null);
      return true;
    } catch (e) {
      const error = toDbError(e);
      if (!still()) return get().connect(id);
      // A typed password that did not work, or a remembered one the server now refuses:
      // ask again next time.
      if (password !== null || isAuthError(error)) typedPasswords.delete(id);
      set((s) => ({ status: { ...s.status, [id]: { state: "error", error } } }));
      return false;
    }
  },

  disconnect: async (id, { force = false } = {}) => {
    if (!force && !(await confirmDropSessions(id, tr("conn.disconnecting")))) return false;
    await api.disconnect(id).catch(() => {});
    set((s) => dropped(s, id));
    if (useUi.getState().hostKeyAlert?.connId === id) useUi.getState().setHostKeyAlert(null);
    return true;
  },

  remove: async (id, keepNotes = false, deleteBackups = false) => {
    if (!(await confirmDropSessions(id, tr("conn.deletingConnection")))) return null;
    await get().disconnect(id, { force: true });
    const left = await api.deleteConnection(id, keepNotes, deleteBackups);
    // Remembered placeholder values (sqlParams `rememberValues`) and the Redis console's history
    // go with the connection.
    try {
      localStorage.removeItem(`param-values:${id}`);
      localStorage.removeItem(`redis-history:${id}`);
    } catch {
      // storage unavailable: nothing was remembered
    }
    await get().reloadConfigs();
    return left;
  },

  toggle: (key, open) =>
    set((s) => ({ expanded: { ...s.expanded, [key]: open ?? !s.expanded[key] } })),

  expandConnection: async (id) => {
    const key = nodeKey.conn(id);
    get().toggle(key, true);
    if (!(await get().connect(id))) {
      // Keep it open on failure so the error row is visible; collapse if the user cancelled.
      if (get().status[id]?.state !== "error") get().toggle(key, false);
      return;
    }
    if (get().getConfig(id)?.kind === "redis") void get().refreshRedisCounts(id);
    // Open the default database right away: one less click for SQLite / single-db servers.
    const db = get().defaultDatabase(id);
    if (db && get().expanded[nodeKey.db(id, db)] === undefined) {
      await get().expandDatabase(id, db);
    }
  },

  expandDatabase: async (id, db) => {
    const key = nodeKey.db(id, db);
    get().toggle(key, true);
    const sk = schemasKey(id, db);
    const kind = get().getConfig(id)?.kind;
    if (kind === "redis") {
      if (!get().redisKeys[sk]) await get().scanKeys(id, db);
      return;
    }
    if (kind === "mongodb") {
      // No schema level: collections sit right under the database.
      if (get().schemas[sk] === undefined) set((s) => ({ schemas: { ...s.schemas, [sk]: [] } }));
      await loadTables(id, db, null, key);
      return;
    }
    if (get().schemas[sk] === undefined) {
      const still = holds(id);
      set((s) => ({ loading: { ...s.loading, [key]: true } }));
      try {
        const schemas = await api.listSchemas(id, db);
        if (!still()) return;
        set((s) => ({ schemas: { ...s.schemas, [sk]: schemas } }));
      } catch (e) {
        if (still()) set((s) => ({ nodeErrors: { ...s.nodeErrors, [key]: toDbError(e) } }));
        return;
      } finally {
        set((s) => ({ loading: { ...s.loading, [key]: false } }));
      }
    }
    const schemas = get().schemas[sk] ?? [];
    if (schemas.length === 0) {
      await loadTables(id, db, null, key);
    } else if (schemas.includes("public") && get().expanded[nodeKey.schema(id, db, "public")] === undefined) {
      await get().expandSchema(id, db, "public");
    }
  },

  expandSchema: async (id, db, schema) => {
    const key = nodeKey.schema(id, db, schema);
    get().toggle(key, true);
    await loadTables(id, db, schema, key);
  },

  refresh: async (id, db, schema) => {
    for (const fn of schemaListeners) fn(id, db, schema);
    forgetFkDenied(id);
    if (db === undefined) {
      // Whole connection: reconnect and reload what was open.
      const expandedBefore = { ...get().expanded };
      if (!(await get().disconnect(id))) return;
      set((s) => ({ expanded: { ...s.expanded, ...expandedBefore } }));
      await get().expandConnection(id);
      for (const d of get().databases[id] ?? []) {
        if (expandedBefore[nodeKey.db(id, d)]) await get().expandDatabase(id, d);
      }
      return;
    }
    if (get().getConfig(id)?.kind === "redis") {
      void get().refreshRedisCounts(id);
      set((s) => {
        const redisKeys = { ...s.redisKeys };
        delete redisKeys[schemasKey(id, db)];
        return { redisKeys };
      });
      await get().expandDatabase(id, db);
      return;
    }
    set((s) => {
      const tables = { ...s.tables };
      const schemas = { ...s.schemas };
      const completion = { ...s.completion };
      delete completion[schemasKey(id, db)];
      const links = { ...s.links };
      delete links[schemasKey(id, db)];
      if (schema === undefined) {
        delete schemas[schemasKey(id, db)];
        for (const k of Object.keys(tables)) if (k.startsWith(`${id}${SEP}${db}${SEP}`)) delete tables[k];
      } else {
        delete tables[tablesKey(id, db, schema)];
      }
      return { tables, schemas, completion, links };
    });
    if (schema === undefined || schema === null) await get().expandDatabase(id, db);
    else await get().expandSchema(id, db, schema);
  },

  loadCompletion: async (id, db) => {
    void get().loadLinks(id, db);
    const k = schemasKey(id, db);
    const cached = get().completion[k];
    if (cached) return cached;
    const still = holds(id);
    try {
      const tables = await api.completionSchema(id, db);
      if (!still()) return [];
      set((s) => ({ completion: { ...s.completion, [k]: tables } }));
      return tables;
    } catch {
      return [];
    }
  },

  loadLinks: async (id, db) => {
    const k = schemasKey(id, db);
    const cached = get().links[k];
    if (cached) return cached;
    const kind = get().getConfig(id)?.kind;
    if (kind !== "mysql" && kind !== "postgres" && kind !== "sqlite") return [];
    const still = holds(id);
    try {
      const links = await api.erLinks(id, db);
      if (!still()) return [];
      set((s) => ({ links: { ...s.links, [k]: links } }));
      return links;
    } catch (e) {
      // Not cached: the next table page or completion request reads them again.
      traceMark(`links of ${db} failed: ${toDbError(e).message}`);
      return [];
    }
  },

  forgetLinks: (id, db) =>
    set((s) => {
      const links = { ...s.links };
      delete links[schemasKey(id, db)];
      return { links };
    }),

  defaultDatabase: (id) => {
    const cfg = get().getConfig(id);
    const listed = get().databases[id];
    // Not connected yet (every start since 1.17.0 reopens tabs without connecting): the
    // connection's own database, Redis's by its number; none set, nothing to go by.
    if (cfg && listed === undefined) {
      if (cfg.kind === "redis") return dbName(Number.parseInt(cfg.database ?? "0", 10) || 0);
      if (cfg.kind === "sqlite") return "main";
      return cfg.database?.trim() ? cfg.database : null;
    }
    const dbs = listed ?? [];
    if (cfg?.database && dbs.includes(cfg.database)) return cfg.database;
    if (cfg?.kind === "sqlite") return dbs.includes("main") ? "main" : (dbs[0] ?? null);
    if (cfg?.kind === "postgres") return dbs.includes("postgres") ? "postgres" : (dbs[0] ?? null);
    if (cfg?.kind === "redis") {
      const name = dbName(Number.parseInt(cfg.database ?? "0", 10) || 0);
      return dbs.includes(name) ? name : (dbs[0] ?? null);
    }
    const visible = cfg ? visibleDatabases(get(), cfg) : dbs;
    return visible.length === 1 ? visible[0] : null;
  },

  setShowSystemDatabases: async (id, show) => {
    const cfg = get().getConfig(id);
    if (!cfg || !!cfg.showSystemDatabases === show) return;
    // Cosmetic setting: the backend keeps the open connections.
    await api.saveConnection({ ...cfg, showSystemDatabases: show }, null);
    await get().reloadConfigs();
  },

  setSelected: (key) => set({ selected: key }),
  setFilter: (filter) => {
    set({ filter });
    // Redis: the filter becomes the SCAN MATCH pattern of the open databases.
    if (filterTimer) clearTimeout(filterTimer);
    filterTimer = setTimeout(() => {
      const s = get();
      const pattern = filterPattern(s.filter);
      for (const cfg of s.configs) {
        if (cfg.kind !== "redis" || s.status[cfg.id]?.state !== "connected") continue;
        for (const db of s.databases[cfg.id] ?? []) {
          const list = s.redisKeys[schemasKey(cfg.id, db)];
          if (list && list.pattern !== pattern) void s.scanKeys(cfg.id, db);
        }
      }
    }, 300);
  },

  scanKeys: async (id, db, more = false) => {
    const sk = schemasKey(id, db);
    const prev = get().redisKeys[sk];
    if (more && (!prev || prev.cursor === "0" || prev.loading)) return;
    const pattern = more ? (prev?.pattern ?? null) : filterPattern(get().filter);
    const base: RedisKeyList = more && prev ? prev : { keys: [], cursor: "0", pattern, loading: true };
    const token = (scanTokens[sk] = (scanTokens[sk] ?? 0) + 1);
    const still = holds(id);
    set((s) => ({ redisKeys: { ...s.redisKeys, [sk]: { ...base, pattern, loading: true, error: undefined } } }));
    try {
      const page = await api.redisScan(id, {
        db: dbIndex(db),
        pattern,
        cursor: more ? base.cursor : null,
        count: SCAN_BATCH,
      });
      if (scanTokens[sk] !== token || !still()) return;
      set((s) => ({
        redisKeys: {
          ...s.redisKeys,
          [sk]: { keys: base.keys.concat(page.keys), cursor: page.cursor, pattern, loading: false },
        },
      }));
    } catch (e) {
      if (scanTokens[sk] !== token || !still()) return;
      set((s) => ({
        redisKeys: { ...s.redisKeys, [sk]: { ...base, pattern, loading: false, error: toDbError(e) } },
      }));
    }
  },

  redisChanged: async (id, db) => {
    const lists = Object.keys(get().redisKeys)
      .filter((sk) => sk.startsWith(`${id}${SEP}`))
      .map((sk) => sk.slice(id.length + SEP.length))
      .filter((name) => db === undefined || name === dbName(db));
    await Promise.all([get().refreshRedisCounts(id), ...lists.map((name) => get().scanKeys(id, name))]);
  },

  refreshRedisCounts: async (id) => {
    const still = holds(id);
    try {
      const dbs = await api.redisDatabases(id);
      if (!still()) return;
      set((s) => ({ redisDbs: { ...s.redisDbs, [id]: dbs } }));
    } catch {
      // Counts are decoration; the tree still works without them.
    }
  },

  dropKey: (id, db, key) => {
    const sk = schemasKey(id, dbName(db));
    const list = get().redisKeys[sk];
    if (!list) return;
    const target = bytesId(key);
    const keys = list.keys.filter((k) => bytesId(k.key) !== target);
    if (keys.length !== list.keys.length) set((s) => ({ redisKeys: { ...s.redisKeys, [sk]: { ...list, keys } } }));
  },

  renameKey: (id, db, from, to) => {
    const sk = schemasKey(id, dbName(db));
    const list = get().redisKeys[sk];
    if (!list) return;
    const target = bytesId(from);
    const keys = list.keys.map((k) => (bytesId(k.key) === target ? { ...k, key: to } : k));
    set((s) => ({ redisKeys: { ...s.redisKeys, [sk]: { ...list, keys } } }));
  },
}));

let filterTimer: ReturnType<typeof setTimeout> | undefined;
const scanTokens: Record<string, number> = {};

export async function loadTables(id: string, db: string, schema: string | null, nodeKeyStr: string) {
  const { tables } = useConnections.getState();
  const tk = tablesKey(id, db, schema);
  if (tables[tk]) return;
  useConnections.setState((s) => ({
    loading: { ...s.loading, [nodeKeyStr]: true },
    nodeErrors: { ...s.nodeErrors, [nodeKeyStr]: undefined },
  }));
  const still = holds(id);
  traceMark(`tree: list tables of ${schema ?? db}`);
  try {
    const kind = useConnections.getState().getConfig(id)?.kind;
    const list: TableInfo[] =
      kind === "mongodb"
        ? (await api.mongoListCollections(id, db, true)).map((c) => ({ name: c.name, kind: c.kind, count: c.count }))
        : await api.listTables(id, db, schema);
    if (!still()) return;
    useConnections.setState((s) => ({ tables: { ...s.tables, [tk]: list } }));
    traceAfterPaint(`tree: ${list.length} tables shown`);
  } catch (e) {
    if (!still()) return;
    useConnections.setState((s) => ({ nodeErrors: { ...s.nodeErrors, [nodeKeyStr]: toDbError(e) } }));
  } finally {
    useConnections.setState((s) => ({ loading: { ...s.loading, [nodeKeyStr]: false } }));
  }
}

/** Databases shown for a connection: system databases are hidden unless asked for. */
export function visibleDatabases(
  s: Pick<ConnectionsState, "databases" | "appInfo">,
  cfg: ConnectionConfig,
): string[] {
  const all = s.databases[cfg.id] ?? [];
  if (cfg.showSystemDatabases) return all;
  const hidden = s.appInfo?.drivers.find((d) => d.kind === cfg.kind)?.systemDatabases ?? [];
  return hidden.length === 0 ? all : all.filter((d) => !hidden.includes(d));
}

/** Whether the connection type has system databases to hide. */
export function hasSystemDatabases(s: Pick<ConnectionsState, "appInfo">, cfg: ConnectionConfig): boolean {
  return (s.appInfo?.drivers.find((d) => d.kind === cfg.kind)?.systemDatabases.length ?? 0) > 0;
}

/** True when two profiles connect the same way (mirrors `ConnectionConfig::same_connection`). */
export function sameConnection(a: ConnectionConfig, b: ConnectionConfig): boolean {
  return (
    a.kind === b.kind &&
    (a.host ?? null) === (b.host ?? null) &&
    (a.port ?? null) === (b.port ?? null) &&
    (a.user ?? null) === (b.user ?? null) &&
    (a.database ?? null) === (b.database ?? null) &&
    (a.sslMode ?? null) === (b.sslMode ?? null) &&
    a.savePassword === b.savePassword &&
    (a.filePath ?? null) === (b.filePath ?? null) &&
    (a.uri ?? null) === (b.uri ?? null) &&
    (a.authSource ?? null) === (b.authSource ?? null) &&
    JSON.stringify(activeSsh(a)) === JSON.stringify(activeSsh(b)) &&
    JSON.stringify(tlsKey(a)) === JSON.stringify(tlsKey(b)) &&
    (a.connectTimeoutSecs ?? null) === (b.connectTimeoutSecs ?? null) &&
    (a.transactionPool ?? null) === (b.transactionPool ?? null) &&
    JSON.stringify(redisKey(a)) === JSON.stringify(redisKey(b))
  );
}

/** Cluster / sentinel settings that matter for connecting. */
function redisKey(c: ConnectionConfig) {
  if (c.kind !== "redis" || !c.redis) return null;
  return [c.redis.mode, c.redis.nodes, c.redis.mode === "sentinel" ? (c.redis.masterName ?? null) : null];
}

/** The SSH settings that matter for connecting (none when off, or for SQLite). */
function activeSsh(c: ConnectionConfig) {
  if (!c.ssh?.enabled || c.kind === "sqlite") return null;
  const h = (x: { host: string; port?: number | null; user: string; auth: string; keyFile?: string | null }) =>
    [x.host, x.port ?? null, x.user, x.auth, x.keyFile ?? null];
  return [h(c.ssh), (c.ssh.jumps ?? []).map(h), c.ssh.alias ?? null, c.ssh.keepaliveSecs ?? null];
}

function tlsKey(c: ConnectionConfig) {
  return c.tls ? [c.tls.caFile ?? null, c.tls.certFile ?? null, c.tls.keyFile ?? null] : null;
}

/** SSH chain of a profile for tooltips: `tunnel@bastion → tunnel@gw → db:5432`. */
export function sshChainText(c: ConnectionConfig): string | null {
  if (!c.ssh?.enabled || c.kind === "sqlite") return null;
  const hop = (h: { host: string; port?: number | null; user: string }) =>
    `${h.user ? `${h.user}@` : ""}${h.host}${h.port && h.port !== 22 ? `:${h.port}` : ""}`;
  const hops = [...(c.ssh.jumps ?? []), c.ssh].map(hop);
  const target = c.uri ? tr("conn.hostConnection") : `${c.host || "localhost"}${c.port ? `:${c.port}` : ""}`;
  return [...hops, target].join(" → ");
}

/** Every loaded table, for the command palette. */
export function allLoadedTables(): { connId: string; table: TableRef; kind: TableInfo["kind"] }[] {
  const { tables, configs } = useConnections.getState();
  const known = new Set(configs.map((c) => c.id));
  const out: { connId: string; table: TableRef; kind: TableInfo["kind"] }[] = [];
  for (const [k, list] of Object.entries(tables)) {
    const [connId, database, schema] = k.split(SEP);
    if (!known.has(connId)) continue;
    for (const t of list) {
      out.push({ connId, table: { database, schema: schema || null, name: t.name }, kind: t.kind });
    }
  }
  return out;
}

/**
 * 1.12.0: after connecting, compares the database with what was recorded last time, in the
 * background (a moment later, so the sidebar loads first; the backend gives it at most 5 s).
 * Changes made outside DBCubby show a banner; nothing else waits on it.
 */
function checkDrift(connId: string, database: string | null) {
  window.setTimeout(() => {
    void import("@/lib/backup")
      .then((m) => m.backupApi.driftCheck(connId, database))
      .then(async (r) => {
        if (r && r.changes.some((c) => !c.own)) showDrift(r);
      })
      .catch(() => {});
  }, 1500);
}

// Something was refused because the connection was changed meanwhile: what is known here is old.
onPlaceChanged(() => void useConnections.getState().reloadConfigs().catch(() => {}));
