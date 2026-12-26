import { describe, expect, it } from "vitest";

import { isAuthError } from "./api";
import { bsonLabel, fileFormatOf, fileStamp, importFilled, inferredLabel, queryName, safeFileName } from "./transfer";
import { cellText, parseJson } from "./ejson";
import type { DbError } from "./types";
import { byteSize, formatTook, tookInline } from "./utils";

describe("file names", () => {
  it("keeps names readable and drops path characters", () => {
    expect(safeFileName("订单 2024")).toBe("订单 2024");
    expect(safeFileName("a/b\\c:d")).toBe("a_b_c_d");
    expect(safeFileName("  ")).toBe("export");
    expect(safeFileName('x*?"<>|y')).toBe("x_y");
  });

  it("stamps with local date and time", () => {
    expect(fileStamp(new Date(2024, 0, 5, 9, 7))).toBe("20240105-0907");
  });

  it("names a query export after its first table", () => {
    expect(queryName("select * from orders where id > 1")).toBe("orders");
    expect(queryName('SELECT * FROM "public"."用户" u')).toBe("用户");
    expect(queryName("select * from `shop`.`items`")).toBe("items");
    expect(queryName("select 1")).toBe("query");
  });
});

describe("import files", () => {
  it("knows the formats by extension", () => {
    expect(fileFormatOf("/x/a.CSV")).toBe("csv");
    expect(fileFormatOf("/x/a.txt")).toBe("csv");
    expect(fileFormatOf("/x/a.tsv")).toBe("tsv");
    expect(fileFormatOf("/x/a.xlsx")).toBe("xlsx");
    expect(fileFormatOf("/x/a.xls")).toBe("xlsx");
    expect(fileFormatOf("/x/a.json")).toBe("json");
    expect(fileFormatOf("/x/a.ndjson")).toBe("jsonl");
    expect(fileFormatOf("/x/a.parquet")).toBeNull();
    expect(fileFormatOf("/x/noext")).toBeNull();
  });

  it("labels inferred types", () => {
    expect(inferredLabel({ kind: "decimal", precision: 20, scale: 4 })).toBe("小数(20,4)");
    expect(inferredLabel({ kind: "bigInt" })).toBe("大整数");
    expect(inferredLabel({ kind: "text", maxLen: 12 })).toBe("文本");
  });
});

describe("byte sizes", () => {
  it("says the unit once", () => {
    expect(byteSize(16)).toBe("16 字节");
    expect(byteSize(1023)).toBe("1,023 字节");
    expect(byteSize(1536)).toBe("1.5 KB（1,536 字节）");
  });
});

describe("auth errors", () => {
  const err = (e: Partial<DbError>): DbError => ({ kind: "connection", message: "", ...e });

  it("recognises rejected credentials", () => {
    expect(isAuthError(err({ code: "28P01", message: "password authentication failed for user x" }))).toBe(true);
    expect(isAuthError(err({ code: "1045", message: "Access denied for user 'x'@'h'" }))).toBe(true);
    expect(isAuthError(err({ code: "18", message: "Authentication failed." }))).toBe(true);
    expect(isAuthError(err({ message: "WRONGPASS invalid username-password pair" }))).toBe(true);
  });

  it("keeps the password for other failures", () => {
    expect(isAuthError(err({ message: "Connection refused (os error 61)" }))).toBe(false);
    expect(isAuthError(err({ message: "timed out" }))).toBe(false);
    expect(isAuthError({ kind: "query", message: "password authentication failed" })).toBe(false);
  });
});

describe("MongoDB import preview (1.17.0)", () => {
  it("names the BSON type, and shows Extended JSON by its value", () => {
    expect(bsonLabel("int32")).toBe("整数（Int32）");
    expect(bsonLabel("int64")).toBe("长整数（Int64）");
    expect(bsonLabel("mixed")).toBe("多种类型");
    expect(bsonLabel("objectId")).toBe("ObjectId");
    // What the backend sends for each cell: relaxed Extended JSON of the value.
    expect(cellText(parseJson("1")).text).toBe("1");
    expect(cellText(parseJson('{"$numberInt":"1"}')).text).toBe("1");
    expect(cellText(parseJson('{"$date":"2026-01-01T00:00:00Z"}')).text).toBe("2026-01-01T00:00:00Z");
    expect(cellText(parseJson('"客户1 😀"')).text).toBe("客户1 😀");
    expect(cellText(parseJson('{"分数":0,"时间":{"$date":"2026-01-01T00:00:00Z"}}')).text).toBe('{ "分数": 0, "时间": ISODate("2026-01-01T00:00:00Z") }');
  });
});

describe("how long a finished import took (1.17.0)", () => {
  it("never says 0 seconds", () => {
    expect(formatTook(0)).toBe("不到 1 秒");
    expect(formatTook(999)).toBe("不到 1 秒");
    expect(formatTook(1000)).toBe("1.0 秒");
    expect(formatTook(3456)).toBe("3.4 秒");
    expect(formatTook(9999)).toBe("9.9 秒");
    expect(formatTook(10_000)).toBe("10 秒");
    expect(formatTook(65_000)).toBe("1 分 05 秒");
    // At the end of a line (1.17.0 said "用时 不到 1 秒", with a space).
    expect(tookInline(20)).toBe("，用时不到 1 秒");
    expect(tookInline(3456)).toBe("，用时 3.4 秒");
  });
});

describe("import wizard keeps what was filled in (1.17.0)", () => {
  const first = { newTable: true, tableName: "", newName: "people" };
  it("only the file chosen: closes as before", () => {
    expect(importFilled({ step: 0, resumed: false, first, now: first })).toBe(false);
    // Before the file is chosen (the wizard isn't shown yet).
    expect(importFilled({ step: 0, resumed: false, first: null, now: first })).toBe(false);
  });
  it("a changed target, a later step or a resumed import: asks", () => {
    expect(importFilled({ step: 0, resumed: false, first, now: { ...first, newName: "people2" } })).toBe(true);
    expect(importFilled({ step: 0, resumed: false, first, now: { ...first, newTable: false, tableName: "客户" } })).toBe(true);
    expect(importFilled({ step: 1, resumed: false, first, now: first })).toBe(true);
    expect(importFilled({ step: 0, resumed: true, first, now: first })).toBe(true);
  });
});
