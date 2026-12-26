import { describe, expect, it } from "vitest";

import { confirmSummary } from "@/components/ui/confirm";
import { tr } from "@/i18n";

import {
  cellChanges,
  changeCountText,
  type CellEdit,
  describeChange,
  diffAttrs,
  dropChangesConfirm,
  EMPTY_PENDING,
  filterEffective,
  filterPrincipals,
  generatePassword,
  groupByObject,
  keyId,
  matrixGroups,
  matrixRows,
  nextState,
  type ObjKind,
  type ObjectCatalog,
  type Pending,
  objKey,
  objLabel,
  pendingCount,
  pendingOf,
  type Principal,
  rebase,
  redisWarnings,
  renameBlocked,
  setCell,
  setCells,
  setMember,
  shownState,
  splitRules,
  stateIn,
  toChanges,
  type UserList,
} from "./users";

function catalog(objects: ObjectCatalog["objects"], truncated = false): ObjectCatalog {
  return { database: "shop", objects, columns: [], defaultAcls: [], notices: [], truncated, tookMs: 1 };
}

const t = (schema: string, name: string, kind: "table" | "view" | "sequence" = "table") => ({
  kind,
  database: "shop",
  schema,
  name,
  acl: [] as { grantee: string; privs: string[]; grantable?: string[] }[],
});

const app = { key: { name: "app" }, role: false };

describe("keys and labels", () => {
  it("matches the backend's ids", () => {
    expect(keyId({ name: "app" })).toBe("app");
    expect(keyId({ name: "app", host: "%" })).toBe("app@%");
    expect(keyId({ name: "app", host: "" })).toBe("app@");
    expect(keyId({ name: "app", db: "shop" })).toBe("shop.app");
  });

  it("labels objects", () => {
    expect(objLabel({ kind: "table", database: "d", schema: "s", name: "t" })).toBe("s.t");
    expect(objLabel({ kind: "column", schema: "s", name: "t", detail: "c" })).toBe("s.t.c");
    expect(objLabel({ kind: "function", schema: "s", name: "f", detail: "x integer" })).toBe("s.f(x integer)");
    expect(objLabel({ kind: "allTables", schema: "s" })).toBe("s 里所有表和视图");
    expect(objLabel({ kind: "table", database: "shop", name: "orders" })).toBe("shop.orders");
    expect(objLabel({ kind: "procedure", database: "shop", name: "p", detail: "" })).toBe("shop.p()");
    expect(objLabel({ kind: "global", name: "*.*" })).toBe("*.*");
    expect(objLabel({ kind: "global", name: "admin" })).toBe("全局（*.*）");
  });

  it("filters principals", () => {
    const ps = [
      { id: "app", system: false },
      { id: "pg_monitor", system: true },
      { id: "reader", system: false, comment: "reporting" },
    ] as Principal[];
    expect(filterPrincipals(ps, "", false).map((p) => p.id)).toEqual(["app", "reader"]);
    expect(filterPrincipals(ps, "PG", true).map((p) => p.id)).toEqual(["pg_monitor"]);
    expect(filterPrincipals(ps, "report", false).map((p) => p.id)).toEqual(["reader"]);
  });
});

describe("cells", () => {
  it("reads the state from an ACL", () => {
    const acl = [{ grantee: "app", privs: ["SELECT", "UPDATE"], grantable: ["UPDATE"] }];
    expect(stateIn(acl, "app", "SELECT")).toBe(1);
    expect(stateIn(acl, "app", "UPDATE")).toBe(2);
    expect(stateIn(acl, "app", "DELETE")).toBe(0);
    expect(stateIn(acl, "other", "SELECT")).toBe(0);
  });

  it("cycles with and without GRANT OPTION", () => {
    expect([nextState(0, "perPrivilege"), nextState(1, "perPrivilege"), nextState(2, "perPrivilege")]).toEqual([1, 2, 0]);
    expect([nextState(0, "column"), nextState(1, "none"), nextState(2, "none")]).toEqual([1, 0, 0]);
  });

  it("forgets an edit set back to where it started", () => {
    const cell = { object: { kind: "table" as const, database: "shop", schema: "public", name: "t" }, privilege: "SELECT" };
    let p = setCell(EMPTY_PENDING, app, cell, 0, 1);
    expect(pendingCount(p)).toBe(1);
    expect(shownState(p, "app", cell, 0)).toBe(1);
    p = setCell(p, app, cell, 1, 2);
    expect(p.cells.app.edits[Object.keys(p.cells.app.edits)[0]]).toMatchObject({ from: 0, to: 2 });
    p = setCell(p, app, cell, 2, 0);
    expect(pendingCount(p)).toBe(0);
    expect(p.cells.app).toBeUndefined();
  });

  it("bulk-selects cells", () => {
    const cells = ["a", "b", "c"].map((n, i) => ({
      cell: { object: { kind: "table" as const, database: "shop", schema: "s", name: n }, privilege: "SELECT" },
      current: (i === 0 ? 1 : 0) as 0 | 1,
    }));
    const p = setCells(EMPTY_PENDING, app, cells, 1);
    // `a` already had it.
    expect(pendingOf(p, "app")).toBe(2);
  });
});

describe("changes", () => {
  const edit = (o: Partial<CellEdit["object"]>, privilege: string, from: 0 | 1 | 2, to: 0 | 1 | 2): CellEdit => ({
    object: { kind: "table", database: "shop", schema: "public", ...o },
    privilege,
    from,
    to,
  });

  it("merges privileges per object and splits by grant option", () => {
    const ch = cellChanges(
      "postgres",
      app,
      [edit({ name: "t" }, "SELECT", 0, 1), edit({ name: "t" }, "INSERT", 0, 1), edit({ name: "t" }, "UPDATE", 0, 2)],
      {},
    );
    expect(ch).toEqual([
      { op: "grant", key: { name: "app" }, object: { kind: "table", database: "shop", schema: "public", name: "t" }, privileges: ["SELECT", "INSERT"], columns: [], grantOption: false },
      { op: "grant", key: { name: "app" }, object: { kind: "table", database: "shop", schema: "public", name: "t" }, privileges: ["UPDATE"], columns: [], grantOption: true },
    ]);
  });

  it("revokes, or revokes only the grant option", () => {
    const ch = cellChanges("postgres", app, [edit({ name: "t" }, "SELECT", 2, 1), edit({ name: "t" }, "DELETE", 1, 0), edit({ name: "t" }, "INSERT", 2, 0)], {});
    expect(ch.map((c) => [c.op, "privileges" in c ? c.privileges : [], c.op === "revoke" ? c.grantOptionOnly : null])).toEqual([
      ["revoke", ["SELECT"], true],
      ["revoke", ["DELETE", "INSERT"], false],
    ]);
  });

  it("puts column grants of a table together", () => {
    const ch = cellChanges(
      "mysql",
      { key: { name: "app", host: "%" }, role: false },
      [
        edit({ kind: "column", name: "t", detail: "a" }, "UPDATE", 0, 1),
        edit({ kind: "column", name: "t", detail: "b" }, "UPDATE", 0, 1),
        edit({ kind: "column", name: "t", detail: "a" }, "SELECT", 0, 1),
      ],
      {},
    );
    expect(ch).toHaveLength(2);
    expect(ch[0]).toMatchObject({ op: "grant", privileges: ["UPDATE"], columns: ["a", "b"], object: { kind: "column", name: "t" } });
    expect((ch[0] as { object: { detail?: string } }).object.detail).toBeUndefined();
    expect(ch[1]).toMatchObject({ privileges: ["SELECT"], columns: ["a"] });
  });

  it("merges a whole schema into ON ALL TABLES IN SCHEMA (PostgreSQL)", () => {
    const cats = { shop: catalog([t("s", "a"), t("s", "b"), t("s", "v", "view"), t("other", "x"), t("s", "seq", "sequence")]) };
    const all = [edit({ schema: "s", name: "a" }, "SELECT", 0, 1), edit({ schema: "s", name: "b" }, "SELECT", 0, 1), edit({ kind: "view", schema: "s", name: "v" }, "SELECT", 0, 1)];
    const ch = cellChanges("postgres", app, all, cats);
    expect(ch).toEqual([
      { op: "grant", key: { name: "app" }, object: { kind: "allTables", database: "shop", schema: "s" }, privileges: ["SELECT"], columns: [], grantOption: false },
    ]);
    // Not every table: one statement per table.
    expect(cellChanges("postgres", app, all.slice(0, 2), cats)).toHaveLength(2);
    // A truncated catalog may miss tables: never merged.
    expect(cellChanges("postgres", app, all, { shop: { ...cats.shop, truncated: true } })).toHaveLength(3);
    // MySQL has no such statement.
    expect(cellChanges("mysql", app, all, cats)).toHaveLength(3);
    // Revoking from every table merges too.
    const rev = all.map((e) => ({ ...e, from: 1 as const, to: 0 as const }));
    expect(cellChanges("postgres", app, rev, cats)[0]).toMatchObject({ op: "revoke", object: { kind: "allTables" } });
  });

  it("merges a schema's functions and its procedures separately (PostgreSQL)", () => {
    const fn = (name: string, detail: string, kind: "function" | "procedure" = "function") => ({ kind, database: "shop", schema: "s", name, detail, acl: [] });
    // Two overloads of f count as two rows.
    const objs = [fn("f", "integer"), fn("f", "text"), fn("g", ""), fn("p1", "", "procedure"), fn("p2", "integer", "procedure"), t("s", "a")];
    const cats = { shop: catalog(objs) };
    const e = (o: ReturnType<typeof fn>) => edit({ kind: o.kind, schema: "s", name: o.name, detail: o.detail }, "EXECUTE", 0, 1);
    const funcs = objs.slice(0, 3).map((o) => e(o as ReturnType<typeof fn>));
    const procs = objs.slice(3, 5).map((o) => e(o as ReturnType<typeof fn>));
    expect(cellChanges("postgres", app, funcs, cats)).toEqual([
      { op: "grant", key: { name: "app" }, object: { kind: "allFunctions", database: "shop", schema: "s" }, privileges: ["EXECUTE"], columns: [], grantOption: false },
    ]);
    // Procedures are their own bulk statement, never folded into ALL FUNCTIONS / ALL ROUTINES.
    const both = cellChanges("postgres", app, [...funcs, ...procs], cats);
    expect(both.map((c) => (c as { object: { kind: string } }).object.kind).sort()).toEqual(["allFunctions", "allProcedures"]);
    // Only one overload ticked: function by function.
    expect(cellChanges("postgres", app, funcs.slice(1), cats)).toHaveLength(2);
    // An extension's functions are not in the matrix, but ALL FUNCTIONS would reach them: no merge.
    const ext = { shop: { ...catalog(objs), unlistedRoutines: [{ schema: "s", functions: 3, procedures: 0 }] } };
    expect(cellChanges("postgres", app, funcs, ext)).toHaveLength(3);
    expect(cellChanges("postgres", app, procs, ext)[0]).toMatchObject({ object: { kind: "allProcedures" } });
    // Revoke merges the same way, and shows as merged in the summary.
    const rev = cellChanges("postgres", app, funcs.map((x) => ({ ...x, from: 1 as const, to: 0 as const })), cats);
    expect(rev[0]).toMatchObject({ op: "revoke", object: { kind: "allFunctions" } });
    expect(describeChange(rev[0])).toBe("收回 app EXECUTE ON s 里所有函数");
  });

  it("turns MongoDB cells into role grants", () => {
    const user = { key: { name: "app", db: "shop" }, role: false };
    const ch = cellChanges(
      "mongodb",
      user,
      [edit({ kind: "database", name: "shop", database: "shop", schema: undefined }, "readWrite", 0, 1), edit({ kind: "global", name: "admin", database: "admin", schema: undefined }, "clusterMonitor", 1, 0)],
      {},
    );
    expect(ch).toEqual([
      { op: "grantRole", key: { name: "app", db: "shop" }, role: { name: "readWrite", db: "shop" }, toRole: false },
      { op: "revokeRole", key: { name: "app", db: "shop" }, role: { name: "clusterMonitor", db: "admin" }, toRole: false },
    ]);
  });

  it("collects every pending edit", () => {
    let p: Pending = { ...EMPTY_PENDING };
    p = { ...p, creates: [{ key: { name: "new" }, role: false, attrs: { login: true }, password: "s3cret", roles: [], privileges: [] }] };
    p = { ...p, alters: { app: { key: { name: "app" }, attrs: { connLimit: 3 } } } };
    p = { ...p, passwords: { app: { key: { name: "app" }, password: "hunter2" } } };
    p = setMember(p, { key: { name: "app" }, role: { name: "reader" }, grant: true, admin: false, toRole: false }, false, false);
    p = { ...p, drops: { old: { key: { name: "old" }, role: true, reassignTo: "postgres", dropOwned: true } } };
    p = setCell(p, app, { object: { kind: "table", database: "shop", schema: "s", name: "a" }, privilege: "SELECT" }, 0, 1);
    const ch = toChanges("postgres", p, {});
    expect(ch.map((c) => c.op)).toEqual(["create", "alter", "password", "grantRole", "grant", "drop"]);
    expect(pendingCount(p)).toBe(6);
    expect(pendingOf(p, "app")).toBe(4);
    // Summaries never show a password.
    const text = ch.map(describeChange).join("\n");
    expect(text).not.toContain("s3cret");
    expect(text).not.toContain("hunter2");
    expect(text).toContain("修改 app 的密码");
  });

  it("counts merged changes, with the ticks in brackets when they differ", () => {
    const cats = { shop: catalog([t("s", "a"), t("s", "b"), t("s", "c")]) };
    let p: Pending = { ...EMPTY_PENDING };
    for (const n of ["a", "b", "c"]) {
      for (const priv of ["SELECT", "INSERT"]) p = setCell(p, app, { object: { kind: "table", database: "shop", schema: "s", name: n }, privilege: priv }, 0, 1);
    }
    // 6 ticks, merged into one ALL TABLES grant with two privileges.
    expect(pendingCount(p)).toBe(6);
    const ch = toChanges("postgres", p, cats);
    expect(ch).toHaveLength(1);
    expect(changeCountText(ch.length, pendingCount(p))).toBe("1 项改动（6 处勾选）");
    expect(changeCountText(3, 3)).toBe("3 项改动");
    expect(changeCountText(3, 6, "待执行")).toBe("3 项改动待执行（6 处勾选）");
  });

  it("renames last, and only where the database can", () => {
    let p: Pending = { ...EMPTY_PENDING, renames: { app: { key: { name: "app" }, to: { name: "app2" } } } };
    p = setCell(p, app, { object: { kind: "table", database: "shop", schema: "s", name: "a" }, privilege: "SELECT" }, 0, 1);
    const ch = toChanges("postgres", p, {});
    expect(ch.map((c) => c.op)).toEqual(["grant", "rename"]);
    expect(describeChange(ch[1])).toBe("把 app 改名为 app2");
    expect(describeChange({ op: "rename", key: { name: "u", host: "%" }, to: { name: "v", host: "10.%" } })).toBe("把 u@% 改名为 v@10.%");
    expect(pendingOf(p, "app")).toBe(2);
    const pr = { id: "app", key: { name: "app" }, kind: "user", attrs: {}, system: false } as Principal;
    expect(renameBlocked("postgres", pr, "admin", false)).toBeNull();
    expect(renameBlocked("postgres", pr, "app", false)).toContain("当前登录");
    // MySQL: the logged-in account may be renamed (with an extra warning in the page).
    expect(renameBlocked("mysql", { ...pr, id: "app@%" }, "app@%", false)).toBeNull();
    expect(renameBlocked("mongodb", pr, null, false)).toContain("没有");
    expect(renameBlocked("redis", pr, null, false)).toContain("没有改名命令");
    expect(renameBlocked("postgres", { ...pr, system: true }, null, false)).not.toBeNull();
    expect(renameBlocked("postgres", pr, null, true)).not.toBeNull();
  });

  it("drops a membership edit that matches the current state", () => {
    const e = { key: { name: "app" }, role: { name: "reader" }, grant: true, admin: false, toRole: false };
    expect(pendingCount(setMember(EMPTY_PENDING, e, true, false))).toBe(0);
    expect(pendingCount(setMember(EMPTY_PENDING, { ...e, admin: true }, true, false))).toBe(1);
    expect(pendingCount(setMember(EMPTY_PENDING, { ...e, grant: false }, false, false))).toBe(0);
  });
});

describe("attributes", () => {
  it("keeps only changed attributes", () => {
    expect(diffAttrs({ login: true, connLimit: -1 }, { login: true, connLimit: 5 })).toEqual({ connLimit: 5 });
    expect(diffAttrs({ login: true }, { login: true })).toBeNull();
    expect(diffAttrs({ commands: ["+get"] }, { commands: ["+get", "+set"] })).toEqual({ commands: ["+get", "+set"] });
    expect(diffAttrs({}, { createdb: false })).toEqual({ createdb: false });
  });
});

describe("rebase after a run", () => {
  it("keeps only what has not happened", () => {
    let p: Pending = { ...EMPTY_PENDING, creates: [{ key: { name: "made" }, role: true, attrs: {}, password: null, roles: [], privileges: [] }, { key: { name: "notyet" }, role: true, attrs: {}, password: null, roles: [], privileges: [] }] };
    p = setCell(p, app, { object: { kind: "table", database: "shop", schema: "s", name: "a" }, privilege: "SELECT" }, 0, 1);
    p = setCell(p, app, { object: { kind: "table", database: "shop", schema: "s", name: "b" }, privilege: "SELECT" }, 0, 1);
    p = { ...p, alters: { app: { key: { name: "app" }, attrs: { connLimit: 3, createdb: true } } } };
    p = { ...p, drops: { gone: { key: { name: "gone" }, role: true, reassignTo: null, dropOwned: false } } };
    const a = t("s", "a");
    a.acl = [{ grantee: "app", privs: ["SELECT"] }];
    const list = {
      principals: [
        { id: "app", key: { name: "app" }, kind: "user", attrs: { connLimit: 3, createdb: false }, system: false },
        { id: "made", key: { name: "made" }, kind: "role", attrs: {}, system: false },
      ],
      memberships: [],
    } as unknown as UserList;
    const r = rebase(p, list, { shop: catalog([a, t("s", "b")]) }, new Set());
    expect(r.creates.map((c) => c.key.name)).toEqual(["notyet"]);
    expect(Object.values(r.cells.app.edits).map((e) => e.object.name)).toEqual(["b"]);
    expect(r.alters.app.attrs).toEqual({ createdb: true });
    expect(r.drops).toEqual({});
    // A rename is done once the new name exists and the old one is gone.
    const q: Pending = { ...EMPTY_PENDING, renames: { app: { key: { name: "app" }, to: { name: "app2" } }, made: { key: { name: "made" }, to: { name: "m2" } } } };
    const after = { ...list, principals: [list.principals[0], { ...list.principals[1], id: "m2", key: { name: "m2" } }] } as UserList;
    expect(Object.keys(rebase(q, after, {}, new Set()).renames)).toEqual(["app"]);
  });
});

describe("matrix", () => {
  const cat = catalog([
    { kind: "database", database: "shop", name: "shop", acl: [] },
    { kind: "schema", database: "shop", schema: "s", name: "s", acl: [] },
    t("s", "orders"),
    t("s", "items"),
    t("p", "users"),
  ]);

  it("groups by schema and filters", () => {
    const g = matrixGroups(cat, "", null);
    expect(g.map((x) => [x.label, x.objects.length])).toEqual([
      ["全局和库", 1],
      ["s", 3],
      ["p", 1],
    ]);
    expect(matrixGroups(cat, "ord", null).map((x) => x.objects.map((o) => o.name))).toEqual([["orders"]]);
    expect(matrixGroups(cat, "", new Set(["table"])).flatMap((x) => x.objects).length).toBe(3);
  });

  it("collapses groups and expands columns", () => {
    const g = matrixGroups(cat, "", null);
    const orders = cat.objects[2];
    const rows = matrixRows(g, new Set(["shop/p"]), { [objKey(orders)]: ["id", "total"] });
    expect(rows.map((r) => (r.t === "group" ? `#${r.group.label}` : r.t === "object" ? r.object.name : `.${r.column}`))).toEqual([
      "#全局和库",
      "shop",
      "#s",
      "s",
      "items",
      "orders",
      ".id",
      ".total",
      "#p",
    ]);
  });

  it("sorts objects naturally inside a group", () => {
    const t = (name: string, kind: ObjKind = "table") => ({ kind, database: "d", schema: "s", name, acl: [] });
    const c = { ...cat, objects: [t("s", "schema"), t("t10"), t("f", "function"), t("t2"), t("T1")] };
    expect(matrixGroups(c, "", null)[0].objects.map((o) => o.name)).toEqual(["s", "T1", "t2", "t10", "f"]);
  });
});

describe("effective", () => {
  const rows = [
    { object: { kind: "table" as const, schema: "s", name: "orders" }, privilege: "SELECT", via: [{ kind: "role" as const, role: "reader", active: true, grantable: false }] },
    { object: { kind: "table" as const, schema: "s", name: "orders" }, privilege: "UPDATE", via: [{ kind: "direct" as const, active: true, grantable: false }] },
    { object: { kind: "table" as const, schema: "s", name: "items" }, privilege: "SELECT", via: [{ kind: "public" as const, active: true, grantable: false }] },
  ];
  it("filters and groups", () => {
    expect(filterEffective(rows, "", true)).toHaveLength(1);
    expect(filterEffective(rows, "reader", false)).toHaveLength(1);
    expect(filterEffective(rows, "items", false)).toHaveLength(1);
    expect(groupByObject(rows).map((g) => [g.object.name, g.rows.length])).toEqual([
      ["orders", 2],
      ["items", 1],
    ]);
  });
});

describe("passwords", () => {
  it("has every class of character and no quotes", () => {
    for (let i = 0; i < 50; i++) {
      const pw = generatePassword(24);
      expect(pw).toHaveLength(24);
      expect(pw).toMatch(/[a-z]/);
      expect(pw).toMatch(/[A-Z]/);
      expect(pw).toMatch(/[0-9]/);
      expect(pw).toMatch(/[-_.!#%^*+=~]/);
      expect(pw).not.toMatch(/['"\\@:/ `$]/);
    }
    expect(generatePassword(4)).toHaveLength(12);
    expect(new Set(Array.from({ length: 20 }, () => generatePassword())).size).toBe(20);
  });
});

describe("redis", () => {
  it("splits rules and warns", () => {
    expect(splitRules(" +@read  +get\n~app:* ")).toEqual(["+@read", "+get", "~app:*"]);
    expect(redisWarnings({ nopass: true, commands: ["+@all"] })).toHaveLength(2);
    expect(redisWarnings({ commands: ["+@read"] })).toEqual([]);
  });
});

describe("刷新 after the connection moved", () => {
  it("drops the changes on the page without saying the database changes", () => {
    const o = dropChangesConfirm("2 处改动");
    expect(o.summary).toBeNull();
    expect(o.message).toContain("2 处改动");
    expect(confirmSummary(o) ?? "").not.toContain(tr("plain.confirmDanger"));
    expect(confirmSummary({ ...o, summary: undefined })).toContain(tr("plain.confirmDanger"));
  });
});
