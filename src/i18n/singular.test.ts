// English says "1 change", "1 DDL statement", "1 row", never "1 changes".
import { afterAll, describe, expect, it } from "vitest";

import en from "./en";
import zh from "./zh";
import { setDict, tr } from "./index";

afterAll(() => setDict("zh", zh));

describe("one of something, in English", () => {
  it("is singular", () => {
    setDict("en", en as never);
    const one: [string, Record<string, unknown>, string][] = [
      ["tabs.changesSuffix", { count: 1 }, " change"],
      ["design.ddlStatements", { ddl: 1 }, "1 DDL statement"],
      ["grid.bytes", { len: 1 }, "<1 byte>"],
      ["chart.bytes", { len: 1 }, "(1 byte)"],
      ["backup.driftEmptied", { table: "t", from: "1" }, "t was emptied (1 row → 0)"],
      ["qa.writeRows", { rows: "1" }, "About 1 row (estimated)"],
      ["health.ev_rows", { rows: "1" }, "About 1 row"],
      ["users.users", { count: 1 }, "user"],
    ];
    const anyTr = tr as unknown as (key: string, params: Record<string, unknown>) => string;
    for (const [key, params, want] of one) expect(anyTr(key, params), key).toBe(want);
    expect(tr("users.nullPrincipals", { count: 1, usersWord: tr("users.users", { count: 1 }), changeCountText: "" })).toBe("1 user");
    expect(tr("datagen.writeKeys", { count: "1", keyType: "hash", pattern: "p", cluster: "db0", overwriteNote: "" }).trim()).toBe("Write 1 hash key (p) to db0.");
    expect(tr("design.ddlStatements", { ddl: 3 })).toBe("3 DDL statements");
    expect(tr("health.ev_seqScan", { seq: "1", idx: "2", avg: "1" })).toBe("1 full scan, 2 index scans, 1 row read per scan on average");
  });

  it("Chinese reads as before", () => {
    setDict("zh", zh);
    expect(tr("tabs.changesSuffix", { count: 1 })).toBe(" 处改动");
    expect(tr("users.nullPrincipals", { count: 1, usersWord: tr("users.users", { count: 1 }), changeCountText: "" })).toBe("1 个用户");
  });
});
