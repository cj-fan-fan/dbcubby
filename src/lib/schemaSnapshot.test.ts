import { describe, expect, it } from "vitest";

import { prefsKey, sameSide, sideLabel } from "./schemaDiff";
import { defaultName, formatTime, groupSnapshots, shownName, type SnapshotMeta } from "./schemaSnapshot";

const meta = (over: Partial<SnapshotMeta>): SnapshotMeta => ({
  id: "x",
  name: "",
  connId: "c1",
  connName: "本地",
  kind: "postgres",
  database: "shop",
  schema: "public",
  createdAt: new Date(2026, 11, 11, 9, 5).getTime(),
  auto: false,
  reason: null,
  objects: 3,
  tables: 2,
  serverVersion: "17",
  size: 100,
  ...over,
});

describe("snapshot names", () => {
  it("defaults to connection · database · time", () => {
    expect(formatTime(new Date(2026, 0, 2, 3, 4).getTime())).toBe("2026-01-02 03:04");
    expect(defaultName("本地", { database: "shop", schema: null }, new Date(2026, 0, 2, 3, 4).getTime())).toBe("本地 · shop · 2026-01-02 03:04");
    expect(shownName(meta({}))).toBe("本地 · shop.public · 2026-12-11 09:05");
    expect(shownName(meta({ name: "上线前" }))).toBe("上线前");
  });

  it("groups by connection and database, newest first", () => {
    const list = [
      meta({ id: "a", createdAt: 1 }),
      meta({ id: "b", createdAt: 3, database: "crm" }),
      meta({ id: "c", createdAt: 2 }),
    ];
    const g = groupSnapshots(list, (_, f) => f);
    expect(g.map((x) => x.place)).toEqual(["crm.public", "shop.public"]);
    expect(g[1].items.map((x) => x.id)).toEqual(["c", "a"]);
  });
});

describe("sides", () => {
  const live = { connId: "c1", database: "shop", schema: "public" };
  const snap = { ...live, snapshot: "s1" };
  const file = { connId: "", database: "", schema: null, sqlFile: { path: "/x/a.sql", runner: "c1" } };
  it("tells snapshots and files apart from the live database", () => {
    expect(sameSide(live, { ...live })).toBe(true);
    expect(sameSide(live, snap)).toBe(false);
    expect(sameSide(snap, { ...snap })).toBe(true);
    expect(sameSide(file, { ...file, sqlFile: { path: "/x/a.sql", runner: null } })).toBe(false);
    expect(prefsKey(snap, live)).not.toBe(prefsKey(live, live));
    expect(sideLabel("本地", file)).toBe("文件 a.sql");
    expect(sideLabel("本地", snap, "上线前")).toBe("快照「上线前」");
  });
});
