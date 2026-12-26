import { describe, expect, it } from "vitest";

import {
  delimiterAt,
  looksLikeMysqlCompound,
  scanSql,
  splitStatements,
  statementAt,
  withDelimiter,
  type Dialect,
} from "./sql";

const texts = (src: string, dialect: Dialect = "generic", delimiter?: string) =>
  splitStatements(src, { dialect, delimiter }).map((s) => s.text);

describe("all dialects", () => {
  const all: Dialect[] = ["mysql", "postgres", "sqlite", "generic"];

  it("splits at semicolons and keeps offsets", () => {
    for (const d of all) {
      const src = "SELECT 1;\n  SELECT 2 ;SELECT 3";
      const st = splitStatements(src, { dialect: d });
      expect(st.map((s) => s.text)).toEqual(["SELECT 1", "SELECT 2", "SELECT 3"]);
      for (const s of st) expect(src.slice(s.from, s.to)).toBe(s.text);
      expect(st[0].end).toBe(9);
      expect(st[2].end).toBe(src.length);
    }
  });

  it("ignores semicolons in strings, quoted identifiers and comments", () => {
    for (const d of all) {
      expect(texts("SELECT ';' AS a; SELECT 2", d)).toEqual(["SELECT ';' AS a", "SELECT 2"]);
      expect(texts("SELECT 'it''s; fine'; SELECT 2", d)).toEqual(["SELECT 'it''s; fine'", "SELECT 2"]);
      expect(texts("SELECT 1 /* ; */ + 1; SELECT 2", d)).toEqual(["SELECT 1 /* ; */ + 1", "SELECT 2"]);
      expect(texts("SELECT 1 -- a;b\n+ 1; SELECT 2", d)).toEqual(["SELECT 1 -- a;b\n+ 1", "SELECT 2"]);
    }
    expect(texts('SELECT 1 AS "a;b"; SELECT 2', "postgres")).toEqual(['SELECT 1 AS "a;b"', "SELECT 2"]);
    expect(texts('SELECT 1 AS "a"";b"; SELECT 2', "sqlite")).toEqual(['SELECT 1 AS "a"";b"', "SELECT 2"]);
    expect(texts("SELECT `a;b` FROM t; SELECT 2", "mysql")).toEqual(["SELECT `a;b` FROM t", "SELECT 2"]);
    expect(texts("SELECT `a``;b` FROM t; SELECT 2", "mysql")).toEqual(["SELECT `a``;b` FROM t", "SELECT 2"]);
    expect(texts("SELECT [a;b] FROM t; SELECT 2", "sqlite")).toEqual(["SELECT [a;b] FROM t", "SELECT 2"]);
  });

  it("drops empty statements and comment-only chunks", () => {
    expect(texts(";;  ;\n-- nothing\n/* here */ ;", "postgres")).toEqual([]);
    expect(texts("SELECT 1;\n-- trailing note", "postgres")).toEqual(["SELECT 1"]);
  });

  it("keeps a comment on its own line with the next statement, not one trailing the previous", () => {
    expect(texts("-- users\nSELECT 1;", "postgres")).toEqual(["-- users\nSELECT 1"]);
    expect(texts("SELECT 1; -- one\nSELECT 2;", "postgres")).toEqual(["SELECT 1", "SELECT 2"]);
    expect(texts("SELECT 1;\n/* two */\nSELECT 2;", "postgres")).toEqual(["SELECT 1", "/* two */\nSELECT 2"]);
  });

  it("runs to the end on an unterminated string or comment", () => {
    expect(texts("SELECT 'abc; SELECT 2", "postgres")).toEqual(["SELECT 'abc; SELECT 2"]);
    expect(texts("SELECT 1 /* x; SELECT 2", "mysql")).toEqual(["SELECT 1 /* x; SELECT 2"]);
  });
});

describe("MySQL", () => {
  it("treats # as a comment and -- only when followed by a space", () => {
    expect(texts("SELECT 1 # a;b\n; SELECT 2", "mysql")).toEqual(["SELECT 1 # a;b", "SELECT 2"]);
    expect(texts("SELECT 1--1; SELECT 2", "mysql")).toEqual(["SELECT 1--1", "SELECT 2"]);
    // In PostgreSQL # is an operator and -- always a comment.
    expect(texts("SELECT 1 # 2; SELECT 2", "postgres")).toEqual(["SELECT 1 # 2", "SELECT 2"]);
  });

  it("honours backslash escapes in both quote styles", () => {
    expect(texts("SELECT 'it\\'s; ok'; SELECT 2", "mysql")).toEqual(["SELECT 'it\\'s; ok'", "SELECT 2"]);
    expect(texts('SELECT "a\\";b"; SELECT 2', "mysql")).toEqual(['SELECT "a\\";b"', "SELECT 2"]);
  });

  it("keeps executable comments as statements", () => {
    expect(texts("/*!40101 SET NAMES utf8mb4 */;\n/*!40014 SET FOREIGN_KEY_CHECKS=0 */;", "mysql")).toEqual([
      "/*!40101 SET NAMES utf8mb4 */",
      "/*!40014 SET FOREIGN_KEY_CHECKS=0 */",
    ]);
  });

  const proc = [
    "DELIMITER $$",
    "CREATE PROCEDURE p(IN n INT)",
    "BEGIN",
    "  DECLARE s VARCHAR(10) DEFAULT 'a;b';",
    "  IF n > 0 THEN SELECT s; END IF;",
    "END$$",
    "DELIMITER ;",
    "",
    "CALL p(1);",
    "SELECT 2;",
  ].join("\n");

  it("handles DELIMITER lines", () => {
    const r = scanSql(proc, { dialect: "mysql" });
    expect(r.statements.map((s) => s.text)).toEqual([
      "CREATE PROCEDURE p(IN n INT)\nBEGIN\n  DECLARE s VARCHAR(10) DEFAULT 'a;b';\n  IF n > 0 THEN SELECT s; END IF;\nEND",
      "CALL p(1)",
      "SELECT 2",
    ]);
    expect(r.delimiters.map((d) => d.delimiter)).toEqual(["$$", ";"]);
    expect(proc.slice(r.delimiters[0].from, r.delimiters[0].to)).toBe("DELIMITER $$");
    expect(r.finalDelimiter).toBe(";");
  });

  it("accepts other delimiters, lower case, quotes and a delimiter after a space", () => {
    const src = "delimiter //\nCREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; END //\ndelimiter ;\nSELECT 1;";
    expect(texts(src, "mysql")).toEqual([
      "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; END",
      "SELECT 1",
    ]);
    expect(texts("DELIMITER '$$'\nSELECT 1$$\nSELECT 2$$", "mysql")).toEqual(["SELECT 1", "SELECT 2"]);
    expect(texts("DELIMITER ;;\nSELECT 1;;SELECT 2;;", "mysql")).toEqual(["SELECT 1", "SELECT 2"]);
  });

  it("does not take DELIMITER inside a statement, a string or a comment", () => {
    expect(texts("SELECT 'x\nDELIMITER $$'; SELECT 2", "mysql")).toEqual(["SELECT 'x\nDELIMITER $$'", "SELECT 2"]);
    expect(texts("/*\nDELIMITER $$\n*/ SELECT 1; SELECT 2", "mysql")).toEqual(["/*\nDELIMITER $$\n*/ SELECT 1", "SELECT 2"]);
    expect(texts("SELECT delimiter FROM t; SELECT 2", "mysql")).toEqual(["SELECT delimiter FROM t", "SELECT 2"]);
  });

  it("starts from a given delimiter (running a selection)", () => {
    expect(texts("SELECT 1; SELECT 2$$ SELECT 3$$", "mysql", "$$")).toEqual(["SELECT 1; SELECT 2", "SELECT 3"]);
  });

  it("reports the delimiter in effect at a position", () => {
    const inBody = proc.indexOf("IF n");
    expect(delimiterAt(proc, inBody, "mysql")).toBe("$$");
    expect(delimiterAt(proc, proc.indexOf("CALL"), "mysql")).toBe(";");
    expect(delimiterAt(proc, 0, "mysql")).toBe(";");
    expect(delimiterAt(proc, inBody, "postgres")).toBe(";");
  });

  it("finds the statement at the cursor across DELIMITER blocks", () => {
    const st = statementAt(proc, proc.indexOf("DECLARE"), { dialect: "mysql" });
    expect(st?.text.startsWith("CREATE PROCEDURE")).toBe(true);
    expect(st?.text.endsWith("END")).toBe(true);
    expect(statementAt(proc, proc.indexOf("CALL") + 2, { dialect: "mysql" })?.text).toBe("CALL p(1)");
  });

  it("recognises a compound statement written without DELIMITER", () => {
    expect(looksLikeMysqlCompound("CREATE PROCEDURE p()\nBEGIN\n  SELECT 1")).toBe(true);
    expect(looksLikeMysqlCompound("CREATE DEFINER=`root`@`%` TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET x = 1")).toBe(true);
    expect(looksLikeMysqlCompound("CREATE TABLE t (begin INT)")).toBe(false);
  });

  it("wraps a saved routine body in DELIMITER so it runs as one statement", () => {
    const body = "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n  SELECT '$$';\nEND";
    const wrapped = withDelimiter(body, "mysql");
    expect(wrapped).toBe(`DELIMITER //\n${body}//\nDELIMITER ;\n`);
    expect(splitStatements(wrapped, { dialect: "mysql" }).map((s) => s.text)).toEqual([body]);
    // Already wrapped, a single statement, or another dialect: unchanged.
    expect(withDelimiter(wrapped, "mysql")).toBe(wrapped);
    expect(withDelimiter("CREATE PROCEDURE p() BEGIN SELECT 1; END;", "mysql")).toBe(
      "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; END$$\nDELIMITER ;\n",
    );
    expect(withDelimiter("CREATE PROCEDURE p() SELECT 1", "mysql")).toBe("CREATE PROCEDURE p() SELECT 1");
    expect(withDelimiter("SELECT 1; SELECT 2", "mysql")).toBe("SELECT 1; SELECT 2");
    expect(withDelimiter(body, "postgres")).toBe(body);
  });
});

describe("PostgreSQL", () => {
  it("skips dollar-quoted bodies", () => {
    const fn = [
      "CREATE OR REPLACE FUNCTION f() RETURNS int AS $$",
      "BEGIN",
      "  RAISE NOTICE 'x;y';",
      "  RETURN 1;",
      "END;",
      "$$ LANGUAGE plpgsql;",
      "SELECT f();",
    ].join("\n");
    const st = texts(fn, "postgres");
    expect(st).toHaveLength(2);
    expect(st[0].endsWith("$$ LANGUAGE plpgsql")).toBe(true);
    expect(st[1]).toBe("SELECT f()");
  });

  it("matches tagged dollar quotes and leaves parameters and identifiers alone", () => {
    expect(texts("DO $fn$ BEGIN PERFORM '$$;'; END $fn$; SELECT 2", "postgres")).toEqual([
      "DO $fn$ BEGIN PERFORM '$$;'; END $fn$",
      "SELECT 2",
    ]);
    expect(texts("PREPARE q AS SELECT $1; EXECUTE q(1)", "postgres")).toEqual(["PREPARE q AS SELECT $1", "EXECUTE q(1)"]);
    expect(texts("SELECT a$b$ FROM t; SELECT 2", "postgres")).toEqual(["SELECT a$b$ FROM t", "SELECT 2"]);
  });

  it("splits a typed transaction into its statements", () => {
    expect(texts("BEGIN; INSERT INTO t VALUES (1); COMMIT;", "postgres")).toEqual([
      "BEGIN",
      "INSERT INTO t VALUES (1)",
      "COMMIT",
    ]);
  });

  it("keeps BEGIN ATOMIC … END bodies together, CASE … END included", () => {
    const src = [
      "CREATE FUNCTION g(a int) RETURNS int LANGUAGE sql",
      "BEGIN ATOMIC",
      "  SELECT CASE WHEN a > 0 THEN 1 ELSE 0 END;",
      "  SELECT 2;",
      "END;",
      "CREATE PROCEDURE p() LANGUAGE sql BEGIN ATOMIC INSERT INTO t VALUES (1); END;",
      "SELECT g(1);",
    ].join("\n");
    const st = texts(src, "postgres");
    expect(st).toHaveLength(3);
    expect(st[0].endsWith("SELECT 2;\nEND")).toBe(true);
    expect(st[1]).toBe("CREATE PROCEDURE p() LANGUAGE sql BEGIN ATOMIC INSERT INTO t VALUES (1); END");
    expect(st[2]).toBe("SELECT g(1)");
  });

  it("nests block comments and only escapes backslashes in E strings", () => {
    expect(texts("/* a /* b; */ c; */ SELECT 1; SELECT 2", "postgres")).toEqual([
      "/* a /* b; */ c; */ SELECT 1",
      "SELECT 2",
    ]);
    expect(texts("SELECT 'C:\\'; SELECT 2", "postgres")).toEqual(["SELECT 'C:\\'", "SELECT 2"]);
    expect(texts("SELECT E'it\\'s; x'; SELECT 2", "postgres")).toEqual(["SELECT E'it\\'s; x'", "SELECT 2"]);
  });
});

describe("SQLite", () => {
  it("keeps trigger bodies together", () => {
    const src = [
      "CREATE TRIGGER t AFTER INSERT ON a",
      "BEGIN",
      "  UPDATE b SET x = CASE WHEN new.y THEN 1 ELSE 2 END;",
      "  INSERT INTO c VALUES ('end;');",
      "END;",
      "CREATE TEMP TRIGGER IF NOT EXISTS u BEFORE DELETE ON a BEGIN SELECT 1; END;",
      "SELECT 1;",
    ].join("\n");
    const st = texts(src, "sqlite");
    expect(st).toHaveLength(3);
    expect(st[0].endsWith("VALUES ('end;');\nEND")).toBe(true);
    expect(st[1]).toBe("CREATE TEMP TRIGGER IF NOT EXISTS u BEFORE DELETE ON a BEGIN SELECT 1; END");
    expect(st[2]).toBe("SELECT 1");
  });

  it("does not treat other CREATE statements or a typed transaction as a body", () => {
    expect(texts("CREATE TABLE trigger_log (x); BEGIN; INSERT INTO t VALUES (1); END;", "sqlite")).toEqual([
      "CREATE TABLE trigger_log (x)",
      "BEGIN",
      "INSERT INTO t VALUES (1)",
      "END",
    ]);
  });
});

describe("statementAt", () => {
  const src = "SELECT 1;\n\nSELECT 2;  \nSELECT 3";
  it("prefers the statement just finished on the same line", () => {
    expect(statementAt(src, src.indexOf("2;") + 4)?.text).toBe("SELECT 2");
  });
  it("takes the next statement from a blank line", () => {
    expect(statementAt(src, 10)?.text).toBe("SELECT 2");
  });
  it("falls back to the previous statement at the end", () => {
    expect(statementAt("SELECT 1;\n\n", 11)?.text).toBe("SELECT 1");
  });
  it("returns null without statements", () => {
    expect(statementAt("-- nothing", 3)).toBeNull();
  });
});

describe("a lone \\r ends a PostgreSQL -- comment", () => {
  it("splits there in PostgreSQL only", () => {
    expect(splitStatements("SELECT 1 -- x\r; SELECT 2", { dialect: "postgres" })).toHaveLength(2);
    expect(splitStatements("SELECT 1 -- x\r\n; SELECT 2", { dialect: "postgres" })).toHaveLength(2);
    expect(splitStatements("UPDATE t SET x = x WHERE x = 1 -- x\r; DROP TABLE t", { dialect: "postgres" }).map((s) => s.text.trim().split(/\s+/)[0])).toEqual(["UPDATE", "DROP"]);
    expect(splitStatements("SELECT 1 -- x\r; SELECT 2", { dialect: "mysql" })).toHaveLength(1);
    expect(splitStatements("SELECT 1 #x\r; SELECT 2", { dialect: "mysql" })).toHaveLength(1);
    expect(splitStatements("SELECT 1 -- x\r; SELECT 2", { dialect: "sqlite" })).toHaveLength(1);
  });
});
