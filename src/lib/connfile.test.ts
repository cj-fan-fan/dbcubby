import { describe, expect, it } from "vitest";

import {
  defaultChoices,
  defaultExportName,
  exportGroups,
  finalName,
  groupState,
  importCounts,
  passphraseProblem,
  passphraseProblemKind,
  reportLines,
  toggleGroup,
} from "./connfile";
import type { ConnectionConfig, ImportPreviewItem } from "./types";

const conn = (id: string, environment: ConnectionConfig["environment"]): ConnectionConfig => ({
  id,
  name: id,
  kind: "postgres",
  environment,
  savePassword: true,
});

const item = (index: number, name: string, conflict: ImportPreviewItem["conflict"] = null): ImportPreviewItem => ({
  index,
  id: `id-${index}`,
  name,
  kind: "mysql",
  environment: "dev",
  color: null,
  target: "u@h:3306",
  viaSsh: null,
  secrets: 1,
  virtualRelations: 0,
  conflict,
  keepBothName: `${name} (2)`,
  missing: [],
});

describe("export passphrase", () => {
  it("needs eight characters, counted as characters", () => {
    expect(passphraseProblem("1234567", "1234567")).toMatch(/至少 8/);
    expect(passphraseProblem("口令口令口令口", "口令口令口令口")).toMatch(/至少 8/);
    expect(passphraseProblem("口令口令口令口令", "口令口令口令口令")).toBeNull();
    expect(passphraseProblem("😀😀😀😀😀😀😀😀", "😀😀😀😀😀😀😀😀")).toBeNull();
  });
  it("must be typed twice the same", () => {
    expect(passphraseProblem("long enough", "")).toMatch(/再输入/);
    expect(passphraseProblem("long enough", "long enougH")).toMatch(/不一样/);
    expect(passphraseProblem("long enough", "long enough")).toBeNull();
    // The kind (what the hint's colour follows) does not depend on the wording.
    expect(passphraseProblemKind("1234567", "1234567")).toBe("short");
    expect(passphraseProblemKind("long enough", "")).toBe("again");
    expect(passphraseProblemKind("long enough", "long enougH")).toBe("mismatch");
    expect(passphraseProblemKind("long enough", "long enough")).toBeNull();
  });
});

describe("export groups", () => {
  const configs = [conn("a", "dev"), conn("b", "prod"), conn("c", "dev"), conn("d", "prod")];
  it("groups by environment, production first, keeping the list order", () => {
    expect(exportGroups(configs)).toEqual([
      { key: "prod", name: "生产", ids: ["b", "d"] },
      { key: "dev", name: "开发", ids: ["a", "c"] },
    ]);
  });
  it("ticks a whole group", () => {
    const dev = ["a", "c"];
    expect(groupState(dev, new Set(["a"]))).toBe("some");
    expect([...toggleGroup(dev, new Set(["a", "b"]))].sort()).toEqual(["a", "b", "c"]);
    expect([...toggleGroup(dev, new Set(["a", "b", "c"]))]).toEqual(["b"]);
    expect(groupState(dev, new Set())).toBe("none");
  });
});

it("default file name", () => {
  const d = new Date(2026, 11, 10, 15, 30);
  expect(defaultExportName("DBCubby", null, d)).toBe("DBCubby 连接 20261210-1530.dbconn");
  expect(defaultExportName("DBCubby", "prod/db: main", d)).toBe("prod_db_ main 连接 20261210-1530.dbconn");
});

describe("import choices", () => {
  const sameId = { sameId: true, existingId: "id-0", existingName: "PG", identical: false };
  const sameName = { sameId: false, existingId: "x", existingName: "MySQL", identical: false };
  const items = [item(0, "PG", sameId), item(1, "MySQL", sameName), item(2, "Redis")];

  it("conflicts are skipped unless chosen otherwise", () => {
    const choices = defaultChoices(items);
    expect(choices).toEqual({ 0: "skip", 1: "skip" });
    expect(importCounts(items, choices)).toEqual({ add: 1, overwrite: 0, keepBoth: 0, skip: 2, total: 1 });
    expect(importCounts(items, { 0: "overwrite", 1: "keepBoth" })).toEqual({ add: 1, overwrite: 1, keepBoth: 1, skip: 0, total: 3 });
  });

  it("keep both renames only when the name is taken", () => {
    expect(finalName(items[1], "keepBoth")).toBe("MySQL (2)");
    expect(finalName(items[1], "overwrite")).toBe("MySQL");
    // Same id under another name here: the copy keeps its name.
    const renamedHere = item(3, "PG new", { ...sameId, existingName: "PG old" });
    expect(finalName(renamedHere, "keepBoth")).toBe("PG new");
    expect(finalName(items[2], undefined)).toBe("Redis");
  });

  it("report lines", () => {
    const lines = reportLines({
      added: ["a", "b", "c", "d"],
      overwritten: [],
      renamed: [{ from: "MySQL", to: "MySQL (2)" }],
      skipped: ["PG"],
      secrets: 5,
      hostKeysAdded: 2,
      hostKeysConflicting: [],
      withMissingFiles: [],
      virtualRelations: 3,
    });
    expect(lines).toEqual([
      "新增 4 个连接：a、b、c 等",
      "“MySQL”另存为“MySQL (2)”",
      "跳过 1 个：PG",
      "保存了 5 个密码 / 口令",
      "导入了 3 个虚拟关系（ER 图）",
      "信任了 2 个 SSH 主机指纹（连接时不用再确认）",
    ]);
  });
});

describe("connTarget of Redis cluster and sentinel", () => {
  it("shows the nodes, not :6379", async () => {
    const { connTarget } = await import("./connfile");
    const base = { id: "r", name: "r", kind: "redis", host: null, port: null } as unknown as ConnectionConfig;
    expect(connTarget({ ...base, redis: { mode: "cluster", nodes: ["10.0.0.1:7000\n10.0.0.2:7000"], masterName: null } } as ConnectionConfig, 6379)).toBe("10.0.0.1:7000,10.0.0.2:7000");
    expect(connTarget({ ...base, user: "app", redis: { mode: "sentinel", nodes: ["s1:26379", "s2"], masterName: "mymaster" } } as ConnectionConfig, 6379)).toBe("app@s1:26379,s2/mymaster");
    expect(connTarget({ ...base, host: "h" } as ConnectionConfig, 6379)).toBe("h:6379");
  });
});
