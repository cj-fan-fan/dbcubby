import { describe, expect, it, vi } from "vitest";

vi.mock("@/lib/api", () => ({ api: {} }));

import { matchFavorite, normStatement } from "@/lib/chartState";
import type { Favorite } from "@/lib/types";
import { mongoFindText } from "@/stores/tabs";

const fav = (p: Partial<Favorite>): Favorite =>
  ({ id: "f", name: "f", kind: "postgres", connId: null, database: null, folder: null, statement: "", ...p }) as Favorite;

describe("charts saved with favorites", () => {
  it("compares statements without spacing and the final semicolon", () => {
    expect(normStatement("  SELECT a,\n  b FROM t ;  ")).toBe("SELECT a, b FROM t");
  });

  it("finds the favorite a result came from: same text and type, its connection or any", () => {
    const list = [
      fav({ id: "other-conn", statement: "select 1", connId: "c2" }),
      fav({ id: "mysql", statement: "select 1", kind: "mysql" }),
      fav({ id: "any", statement: "select 1;" }),
    ];
    expect(matchFavorite(list, "select   1", "c1", "postgres")?.id).toBe("any");
    expect(matchFavorite(list, "select 1", "c2", "postgres")?.id).toBe("other-conn");
    expect(matchFavorite(list, "select 2", "c1", "postgres")).toBeNull();
    expect(matchFavorite(list, null, "c1", "postgres")).toBeNull();
  });
});

describe("a collection page's query", () => {
  it("keeps the filter, projection and sort", () => {
    expect(mongoFindText("orders")).toBe("db.orders.find({})");
    expect(mongoFindText("orders", { filter: "", sort: "", projection: "" })).toBe("db.orders.find({})");
    expect(mongoFindText("my orders", { filter: '{ city: "北京" }', sort: "{ at: 1 }", projection: "{ at: 1, amount: 1 }" })).toBe(
      'db.getCollection("my orders").find({ city: "北京" }, { at: 1, amount: 1 }).sort({ at: 1 })',
    );
  });
});
