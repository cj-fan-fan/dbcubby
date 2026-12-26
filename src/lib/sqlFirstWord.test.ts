// 1.15.0: the first word of a statement is checked against the statements of
// each database; an unknown one is asked about (never skips a protection).
import { describe, expect, it } from "vitest";

import { findDangers } from "./sqlDanger";
import { elsewhere, statementWords, unknownFirstWord } from "./sqlFirstWord";

describe("unknownFirstWord", () => {
  it("finds the typo", () => {
    expect(unknownFirstWord("SELEC * FROM t", "postgres")).toBe("SELEC");
    expect(unknownFirstWord("udpate t set a = 1", "mysql")).toBe("udpate");
    expect(unknownFirstWord("/* c */ -- d\n  DELET FROM t", "sqlite")).toBe("DELET");
    expect(unknownFirstWord("# c\nSELCT 1", "mysql")).toBe("SELCT");
  });

  it("knows every database's own statements", () => {
    const ok: [string, "postgres" | "mysql" | "sqlite"][] = [
      ["MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE", "postgres"],
      ["VACUUM ANALYZE t", "postgres"],
      ["COPY t TO STDOUT", "postgres"],
      ["DO $$ BEGIN END $$", "postgres"],
      ["LISTEN ch", "postgres"],
      ["REFRESH MATERIALIZED VIEW v", "postgres"],
      ["COMMENT ON TABLE t IS 'x'", "postgres"],
      ["SECURITY LABEL ON TABLE t IS 'x'", "postgres"],
      ["HANDLER t OPEN", "mysql"],
      ["XA START 'x'", "mysql"],
      ["DESCRIBE t", "mysql"],
      ["USE shop", "mysql"],
      ["RENAME TABLE a TO b", "mysql"],
      ["LOAD DATA INFILE 'x' INTO TABLE t", "mysql"],
      ["KILL 12", "mysql"],
      ["label1: BEGIN END", "mysql"],
      ["PRAGMA table_info(t)", "sqlite"],
      ["ATTACH 'x.db' AS x", "sqlite"],
      ["with x as (select 1) select * from x", "sqlite"],
      ["(SELECT 1) UNION (SELECT 2)", "postgres"],
      ["values (1)", "mysql"],
      ["table t", "postgres"],
    ];
    for (const [sql, d] of ok) expect(unknownFirstWord(sql, d), `${d}: ${sql}`).toBeNull();
  });

  it("leaves what doesn't start with a word to the database", () => {
    for (const sql of ["\\d t", ".tables", "'x'", "1", "/*!40101 SET NAMES utf8 */", "", "   ", "-- only a comment"]) {
      expect(unknownFirstWord(sql, sql.startsWith("/*!") ? "mysql" : "postgres"), sql).toBeNull();
    }
    // Other databases: nothing asked.
    expect(unknownFirstWord("SELEC 1", "generic")).toBeNull();
  });

  it("each database's words are its own (MERGE is PostgreSQL's, HANDLER MySQL's, PRAGMA SQLite's)", () => {
    expect(statementWords("postgres").has("MERGE")).toBe(true);
    expect(statementWords("mysql").has("HANDLER")).toBe(true);
    expect(statementWords("sqlite").has("PRAGMA")).toBe(true);
    expect(unknownFirstWord("PRAGMA x", "postgres")).toBe("PRAGMA");
    expect(unknownFirstWord("HANDLER t OPEN", "sqlite")).toBe("HANDLER");
  });

  it("every dangerous statement starts with a known word (the question never stands in for the danger check)", () => {
    const samples = ["DELETE FROM t", "UPDATE t SET a = 1", "TRUNCATE t", "DROP TABLE t", "ALTER TABLE t DROP COLUMN a", "REPLACE INTO t VALUES (1)"];
    for (const d of ["postgres", "mysql", "sqlite"] as const) {
      for (const sql of samples) {
        if (findDangers([{ sql, from: 0, to: sql.length }] as never, d).length === 0) continue;
        expect(unknownFirstWord(sql, d), `${d}: ${sql}`).toBeNull();
      }
    }
  });
});

describe("other databases' statements and nested comments", () => {
  it("a statement another database has is told apart from a typo", () => {
    expect(unknownFirstWord("MERGE INTO t USING s ON 1 = 1", "mysql")).toBe("MERGE");
    expect(elsewhere("MERGE", "mysql")).toBe(true);
    expect(elsewhere("pragma", "postgres")).toBe(true);
    expect(elsewhere("SELEC", "mysql")).toBe(false);
  });
  it("PostgreSQL's comments nest, the others' don't", () => {
    expect(unknownFirstWord("/* a /* b */ c */ SELECT 1", "postgres")).toBeNull();
    expect(unknownFirstWord("/* a /* b */ SELECT 1", "mysql")).toBeNull();
    expect(unknownFirstWord("/* a /* b */ c */ SELECT 1", "sqlite")).toBe("c");
    expect(unknownFirstWord("/* a /* b */ SELECT 1", "postgres")).toBeNull(); // never ends: the server says so
    expect(unknownFirstWord("/**/ SELEC 1", "postgres")).toBe("SELEC");
  });
});
