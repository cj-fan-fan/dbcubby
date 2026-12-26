import { describe, expect, it } from "vitest";

import { formatSql } from "@/lib/format";

describe("formatSql", () => {
  it("formats each statement and keeps what is between them", () => {
    const src = "select id,name from users where id=1;\n-- next\nselect count(*) from orders;";
    const { text, skipped } = formatSql(src, "postgres");
    expect(skipped).toBe(0);
    expect(text).toBe("select\n  id,\n  name\nfrom\n  users\nwhere\n  id = 1;\n-- next\nselect\n  count(*)\nfrom\n  orders;");
  });

  it("leaves routine bodies and dollar quotes alone", () => {
    const body = "CREATE FUNCTION f() RETURNS int AS $$ select 1 $$ LANGUAGE sql";
    const trigger = "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x=1; END";
    expect(formatSql(body, "postgres")).toEqual({ text: body, skipped: 1 });
    const mysql = `DELIMITER //\n${trigger}//\nDELIMITER ;\nselect 1;`;
    const out = formatSql(mysql, "mysql");
    expect(out.skipped).toBe(1);
    expect(out.text).toBe(`DELIMITER //\n${trigger}//\nDELIMITER ;\nselect\n  1;`);
  });

  it("keeps placeholders and backtick identifiers", () => {
    expect(formatSql("select `a b` from t where x = ?", "mysql").text).toBe("select\n  `a b`\nfrom\n  t\nwhere\n  x = ?");
    expect(formatSql("select * from t where id = $1", "postgres").text).toBe("select\n  *\nfrom\n  t\nwhere\n  id = $1");
  });

  it("leaves statements it cannot parse as written", () => {
    const src = "select (1;";
    expect(formatSql(src, "sqlite").text).toBe(src);
  });
});
