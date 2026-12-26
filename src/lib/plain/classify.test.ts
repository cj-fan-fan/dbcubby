// The plain explanation chosen for real errors from real databases: the fixtures are written
// by src-tauri/tests/novice_plain.rs (it needs the test databases; see its header).
import fs from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

import zh from "@/i18n/zh/plain";
import en from "@/i18n/en/plain";
import type { DbError, DbKind } from "@/lib/types";

import { classify, type PlainId, redisReplyError } from "./classify";

interface Fixture {
  db: DbKind;
  /** The server's messages were in this language (the English run has none). */
  language?: string;
  scenarios: { scenario: string; expect: PlainId; error: DbError }[];
  replies?: { scenario: string; expect: PlainId; reply: string }[];
}

const DIR = path.join(__dirname, "__fixtures__");
const fixtures: Fixture[] = fs
  .readdirSync(DIR)
  .filter((f) => f.startsWith("live-") && f.endsWith(".json"))
  .map((f) => JSON.parse(fs.readFileSync(path.join(DIR, f), "utf8")) as Fixture);

describe("plain explanations for real errors", () => {
  it("has a fixture for each of the five databases", () => {
    expect(fixtures.filter((f) => !f.language).map((f) => f.db).sort()).toEqual(["mongodb", "mysql", "postgres", "redis", "sqlite"]);
  });

  it("gives the same explanations when MySQL answers in German (lc_messages = de_DE)", () => {
    const de = fixtures.find((f) => f.db === "mysql" && f.language === "de");
    const en = fixtures.find((f) => f.db === "mysql" && !f.language);
    expect(de?.scenarios.length).toBeGreaterThanOrEqual(9);
    let translated = 0;
    for (const s of de?.scenarios ?? []) {
      const twin = en?.scenarios.find((e) => e.scenario === s.scenario);
      expect(twin, s.scenario).toBeDefined();
      if (s.error.message !== twin?.error.message) translated++;
      expect(classify(s.error, "mysql")).toBe(classify(twin!.error, "mysql"));
    }
    // MySQL leaves a few messages untranslated; most are German.
    expect(translated).toBeGreaterThanOrEqual(5);
  });

  for (const f of fixtures) {
    for (const s of f.scenarios) {
      it(`${f.db}${f.language ? ` (${f.language})` : ""}: ${s.scenario} → ${s.expect}`, () => {
        expect(classify(s.error, f.db)).toBe(s.expect);
        // The raw error stays what the database said.
        expect(s.error.message.length).toBeGreaterThan(0);
      });
    }
    for (const r of f.replies ?? []) {
      it(`${f.db} console reply: ${r.scenario} → ${r.expect}`, () => {
        const e = redisReplyError(r.reply);
        expect(e.message).toBe(r.reply);
        expect(classify(e, f.db)).toBe(r.expect);
      });
    }
  }

  it("covers each kind the task lists, on every SQL database", () => {
    const want: Record<string, PlainId[]> = {
      postgres: ["unique", "foreignKey", "notNull", "badValue", "permission", "lockTimeout", "deadlock", "syntax", "noTable", "noColumn"],
      mysql: ["unique", "fkMissing", "fkInUse", "notNull", "badValue", "permission", "lockTimeout", "deadlock", "syntax", "noTable", "noColumn"],
      sqlite: ["unique", "foreignKey", "notNull", "badValue", "syntax", "noTable", "noColumn"],
    };
    for (const [db, ids] of Object.entries(want)) {
      const got = new Set(fixtures.find((f) => f.db === db && !f.language)?.scenarios.map((s) => s.expect));
      for (const id of ids) expect(got.has(id), `${db} lacks ${id}`).toBe(true);
    }
  });
});

describe("classify by code, not wording", () => {
  it("ignores the message for coded errors (a translated server message)", () => {
    expect(classify({ kind: "query", message: "doppelter Schlüsselwert verletzt Unique-Constraint", code: "23505" }, "postgres")).toBe("unique");
    expect(classify({ kind: "query", message: "重复键违反唯一约束", code: "1062 (23000)" }, "mysql")).toBe("unique");
  });

  it("splits SQLite's generic error only by its fixed English beginnings", () => {
    const e = (message: string): DbError => ({ kind: "query", message, data: { sqliteExtended: 1 } });
    expect(classify(e("no such table: t"), "sqlite")).toBe("noTable");
    expect(classify(e("no such column: c"), "sqlite")).toBe("noColumn");
    expect(classify(e('near "x": syntax error'), "sqlite")).toBe("syntax");
    expect(classify(e("table t has no column named c"), "sqlite")).toBe("sqliteError");
    expect(classify(e("something mentioning no such table: x later"), "sqlite")).toBe("sqliteError");
  });

  it("a SQLite file another program holds is a lock, not a connection failure", () => {
    // What drivers/sqlite.rs returns when opening or querying a file under BEGIN EXCLUSIVE
    // (src-tauri/tests/sqlite_busy.rs): a query error with SQLite's own code.
    const busy: DbError = { kind: "query", message: "另一个程序正在用这个数据库文件：/x/r115_copy.sqlite", code: "SQLITE_BUSY", detail: "database is locked", data: { sqliteExtended: 5 } };
    expect(classify(busy, "sqlite")).toBe("fileLocked");
    expect(classify({ ...busy, data: { sqliteExtended: 517 } }, "sqlite")).toBe("fileLocked");
    expect(classify({ ...busy, code: "SQLITE_LOCKED", data: { sqliteExtended: 6 } }, "sqlite")).toBe("fileLocked");
    expect(zh.fileLocked).toContain("另一个程序正在用这个文件");
    expect(zh.fileLockedDo).toContain("关掉它，或者等一会儿再试");
    expect(`${zh.fileLocked}${zh.fileLockedDo}`).not.toMatch(/网络|TLS|端口|地址/);
  });

  it("reads Redis's first word, and a bare ERR generically", () => {
    for (const w of ["WRONGTYPE", "NOAUTH", "NOPERM", "WRONGPASS", "MOVED", "ASK", "READONLY", "OOM", "BUSY", "LOADING", "NOSCRIPT", "EXECABORT", "ERR"]) {
      expect(classify(redisReplyError(`${w} something`), "redis")).not.toBeNull();
    }
    expect(classify(redisReplyError("ERR unknown command 'FOO'"), "redis")).toBe("redisError");
    expect(classify(redisReplyError("weird reply"), "redis")).toBeNull();
  });

  it("explains connection failures without a code as one kind, and nothing for a stop", () => {
    expect(classify({ kind: "connection", message: "Connection refused" }, "postgres")).toBe("connection");
    expect(classify({ kind: "query", message: "x", code: "CANCELLED" }, "postgres")).toBeNull();
    expect(classify({ kind: "query", message: "x" }, "postgres")).toBeNull();
  });

  it("has both sentences, in both languages, for every explanation", () => {
    const ids = new Set<string>();
    for (const k of Object.keys(zh)) if (k.endsWith("Do") && k !== "whatToDo") ids.add(k.slice(0, -2));
    for (const id of ids) {
      expect(zh).toHaveProperty(id);
      expect(en).toHaveProperty(id);
      expect(en).toHaveProperty(`${id}Do`);
    }
    const all: PlainId[] = ["unique", "foreignKey", "fkMissing", "fkInUse", "notNull", "check", "badValue", "outOfRange", "permission", "auth", "lockTimeout", "deadlock", "timeout", "syntax", "noTable", "noColumn", "noDatabase", "readOnlyTx", "tooManyConnections", "connection", "connectionLost", "diskFull", "fileLocked", "fileReadOnly", "sqliteError", "wrongType", "noAuth", "noPerm", "wrongPass", "moved", "replicaReadOnly", "outOfMemory", "scriptBusy", "loading", "noScript", "execAbort", "redisError", "writeConflict", "uniqueDoc", "mongoBadValue"];
    for (const id of all) expect(ids.has(id), id).toBe(true);
  });

  it("maps only the listed SQLSTATE 22 codes and leaves MySQL 1290 (a server setting) unexplained", () => {
    const q = (code: string) => ({ kind: "query" as const, message: "x", code });
    for (const [c, id] of [["22P02", "badValue"], ["22007", "badValue"], ["22008", "outOfRange"], ["22003", "outOfRange"], ["22001", "outOfRange"]] as const) expect(classify(q(c), "postgres"), c).toBe(id);
    for (const c of ["22012", "22023", "2200F", "22000"]) expect(classify(q(c), "postgres"), c).toBeNull();
    // 1290 is --read-only, --secure-file-priv, --skip-grant-tables …: not always a read-only transaction.
    expect(classify(q("1290 (HY000)"), "mysql")).toBeNull();
    // 1836 (ER_READ_ONLY_MODE) is the server's read_only setting too: no explanation.
    expect(classify(q("1836 (HY000)"), "mysql")).toBeNull();
    expect(classify(q("1792 (25006)"), "mysql")).toBe("readOnlyTx");
  });
});

// The advice never tells anyone to delete data or change the table structure (the
// connection may be production). Only the lint about the user's own statement without WHERE
// talks about deleting, and it says the statement is confirmed and backed up first.
describe("what to do", () => {
  const advice = (dict: Record<string, string>) => Object.entries(dict).filter(([k]) => k.endsWith("Do") && k !== "whatToDo");
  // The hardest words only, any case and form, nothing taken out first; the
  // snapshots below are the real check: any change to any advice shows up in the diff and is
  // read by a person.
  const HARD = /\b(drop(s|ped|ping)?|truncat(e|es|ed|ing)|alter(s|ed|ing)?|flushall)\b|\bdelet(e|es|ed|ing)\s+from\b/i;
  it("never says DROP, TRUNCATE, ALTER, FLUSHALL or DELETE FROM", () => {
    for (const [k, v] of [...advice(zh), ...advice(en)]) {
      // Including the lint about the user's own statement without WHERE (no exception any more).
      expect(v, k).not.toMatch(HARD);
    }
    expect("Dropping the table").toMatch(HARD);
    expect("truncated").toMatch(HARD);
    expect("FLUSHALL").toMatch(HARD);
    expect("deleting from t").toMatch(HARD);
    expect("an alternative").not.toMatch(HARD);
  });
  it("every piece of advice, word for word (zh)", () => {
    expect(Object.fromEntries(advice(zh))).toMatchInlineSnapshot(`
      {
        "authDo": "在「编辑连接」里检查用户名和密码；云数据库可以在服务商后台重置密码后再试。",
        "badValueDo": "按这一列的类型改值：数字只写数字，日期写成 2026-12-15 这样。",
        "checkDo": "看详细信息里是哪条规则，把值改成符合规则的样子。",
        "connectionDo": "点下面的按钮，DBCubby 会分析原因并告诉你怎么修。",
        "connectionLostDo": "再执行一次，DBCubby 会自动重新连上；还是连不上时，点下面的按钮分析原因。",
        "deadlockDo": "直接再试一次通常就好。",
        "diskFullDo": "请管理这台服务器的人扩容磁盘（云数据库在服务商后台扩容）后再试。",
        "execAbortDo": "看详细信息里是哪条命令出错，改好以后重新执行整个事务。",
        "fileLockedDo": "关掉它，或者等一会儿再试。",
        "fileReadOnlyDo": "检查文件的读写权限，或者在「编辑连接」里取消只读。",
        "fkInUseDo": "不删，把它标记成「已停用」，编号也不改。还有别的行指向它，删了或改了编号，那些行就对不上了。",
        "fkMissingDo": "先在被指向的那张表里建好这一行，或者改成一个已经存在的编号。",
        "foreignKeyDo": "新增或修改时，先确认指向的那一行存在。要删的话，不删，把它标记成「已停用」；还有别的行指向它。",
        "lint_between_dateDo": "写成「>= 开始日期 AND < 结束日期的下一天」。",
        "lint_big_tableDo": "加上条件或 LIMIT，只取需要的部分。",
        "lint_eq_nullDo": "要判断是不是空，写 IS NULL。",
        "lint_group_byDo": "把它加进 GROUP BY，或者用 MAX()、MIN() 写明要哪一个。",
        "lint_join_fanoutDo": "如果要的是总数或合计，先在一张表里汇总好再连；要的是明细就可以不管。",
        "lint_no_whereDo": "确认真的要改 / 删全部；只想动一部分就加上 WHERE 条件。执行前还会再确认；改之前会先备份（备份不成功会先问你）。",
        "lint_not_in_nullDo": "改用 NOT EXISTS，或者在子查询里排除空值。",
        "lint_tz_literalDo": "在时间后面写上时区（比如 +08），结果就固定了。",
        "loadingDo": "等一会儿再试。",
        "lockTimeoutDo": "稍等一下再试；如果一直这样，看看是不是有别的标签页或程序开着没提交的事务。",
        "mongoBadValueDo": "看详细信息里 MongoDB 的原话，是哪个操作符或选项，对照 MongoDB 的命令写法改一下。",
        "movedDo": "在「编辑连接」里把连接方式设成集群，DBCubby 会自动找到对的节点。",
        "noAuthDo": "在「编辑连接」里填上密码再试。",
        "noColumnDo": "检查列名的拼写；点开这张表看看实际有哪些列。",
        "noDatabaseDo": "在「编辑连接」里改成存在的库名；云数据库的库名可以在服务商后台看到。",
        "noPermDo": "换一个有权限的用户，或者请管理员调整这个用户的 ACL。",
        "noScriptDo": "重新加载脚本（SCRIPT LOAD）后再执行。",
        "noTableDo": "检查表名的拼写和大小写，或者确认连的是不是对的库（左边侧栏里能看到有哪些表）。",
        "notNullDo": "给这一列填一个值；不知道填什么的话，看看同一张表里别的行这一列是怎么填的。",
        "outOfMemoryDo": "请管理员在服务商后台加内存或设置淘汰策略后再试（淘汰策略会自动删掉一些 key）。",
        "outOfRangeDo": "换一个小一点 / 短一点的值；如果确实需要存这么大的值，请管理这个数据库的人看看。",
        "permissionDo": "换一个有权限的账号连接，或者请管理这个数据库的人给这个账号加上权限。",
        "readOnlyTxDo": "只读是故意的。要改数据，用表格里的「编辑」，或者「更多 › 新建查询」：改之前照常先备份（备份不成功会先问你要不要继续），危险的语句和生产库还要确认。",
        "redisErrorDo": "看详细信息里 Redis 的原话，对照命令的写法改一下。",
        "replicaReadOnlyDo": "连到主节点再写；如果用的是哨兵或集群，在「编辑连接」里选对应的方式。",
        "scriptBusyDo": "等脚本跑完再试；如果脚本卡住了，管理员可以用 SCRIPT KILL 停掉它。",
        "sqliteErrorDo": "看详细信息里 SQLite 的原话；不会改的话，可以在问答里用大白话再问一次。",
        "syntaxDo": "看详细信息里提示出错的位置；不会改的话，可以在问答里用大白话再问一次。",
        "timeoutDo": "缩小范围再试（加个筛选条件、少查几行）；问答里的查询有时间上限是为了不拖慢数据库。",
        "tooManyConnectionsDo": "关掉一些不用的标签页或程序再试；云数据库建议用它们的连接池地址。",
        "uniqueDo": "换一个没用过的值；如果本来就是同一条记录，改成更新那一行，而不是再新增一行。",
        "uniqueDocDo": "换一个没用过的值；如果本来就是同一份文档，改成更新那份文档，而不是再插入一个。",
        "writeConflictDo": "再试一次就好。",
        "wrongPassDo": "在「编辑连接」里检查用户名和密码。",
        "wrongTypeDo": "先看看这个 key 是什么类型（在侧栏里点开它），再用对应类型的命令。",
      }
    `);
  });
  it("every piece of advice, word for word (en)", () => {
    expect(Object.fromEntries(advice(en))).toMatchInlineSnapshot(`
      {
        "authDo": "Check the user name and password in Edit Connection. For a cloud database you can reset the password in the provider's dashboard and try again.",
        "badValueDo": "Match the column's type: numbers only for numbers, and dates written like 2026-12-15.",
        "checkDo": "See which rule it is under Details, and change the value so it fits.",
        "connectionDo": "Click the button below and DBCubby will work out the cause and tell you how to fix it.",
        "connectionLostDo": "Run it again and DBCubby reconnects by itself; if it still can't connect, click the button below to find out why.",
        "deadlockDo": "Just try again; it usually works.",
        "diskFullDo": "Ask whoever manages the server to add disk space (for a cloud database, in the provider's dashboard), then try again.",
        "execAbortDo": "Details shows which command failed. Fix it and run the whole transaction again.",
        "fileLockedDo": "Close it, or wait a moment and try again.",
        "fileReadOnlyDo": "Check the file's permissions, or turn off read-only in Edit Connection.",
        "fkInUseDo": "Don't delete it: mark it as inactive instead, and keep its key. Other rows still point to it; deleted or renumbered, they would no longer match anything.",
        "fkMissingDo": "Create that row in the other table first, or use a key that already exists.",
        "foreignKeyDo": "When adding or changing, make sure the row it points to exists. To get rid of a row, don't delete it: mark it as inactive; other rows still point to it.",
        "lint_between_dateDo": "Write ">= start date AND < the day after the end date" instead.",
        "lint_big_tableDo": "Add a condition or a LIMIT to fetch only what you need.",
        "lint_eq_nullDo": "To check for an empty value, write IS NULL.",
        "lint_group_byDo": "Add it to GROUP BY, or say which value you want with MAX() or MIN().",
        "lint_join_fanoutDo": "If you want totals or counts, summarize one table first and then join. If you want the details, it's fine.",
        "lint_no_whereDo": "Make sure you really mean all of them; to change only some, add a WHERE condition. You'll be asked again, and a backup is made first (if it fails, you're asked before going on).",
        "lint_not_in_nullDo": "Use NOT EXISTS instead, or leave out empty values in the subquery.",
        "lint_tz_literalDo": "Add the time zone after the time (for example +08) to make the result fixed.",
        "loadingDo": "Try again in a little while.",
        "lockTimeoutDo": "Try again in a moment. If it keeps happening, check for another tab or program with a transaction that hasn't been committed.",
        "mongoBadValueDo": "Details has MongoDB's own words saying which operator or option it is; compare it with how the command should be written.",
        "movedDo": "Set the connection type to Cluster in Edit Connection, and DBCubby will find the right node for you.",
        "noAuthDo": "Enter the password in Edit Connection and try again.",
        "noColumnDo": "Check the column name's spelling; open the table to see which columns it actually has.",
        "noDatabaseDo": "Change it to an existing database in Edit Connection; for a cloud database, the provider's dashboard shows the name.",
        "noPermDo": "Use a user with the right permissions, or ask an administrator to adjust this user's ACL.",
        "noScriptDo": "Load the script again (SCRIPT LOAD), then run it.",
        "noTableDo": "Check the table name's spelling and case, and that you're connected to the right database (the sidebar lists its tables).",
        "notNullDo": "Fill in a value for this column. Not sure what to put? See how other rows of the table fill it in.",
        "outOfMemoryDo": "Ask an administrator to add memory or set an eviction policy in the provider's dashboard, then try again. (An eviction policy deletes some keys automatically.)",
        "outOfRangeDo": "Use a smaller or shorter value. If you really need to store values this big, ask whoever manages this database.",
        "permissionDo": "Connect with an account that has the right privileges, or ask whoever manages the database to grant them.",
        "readOnlyTxDo": "Read-only is on purpose. To change data, use Edit in the table or More › New Query: a backup is made first as usual (if it fails, you're asked whether to go on), and risky statements and production databases are confirmed.",
        "redisErrorDo": "Compare Redis's own words under Details with how the command should be written.",
        "replicaReadOnlyDo": "Connect to the primary to write. With Sentinel or a cluster, choose that connection type in Edit Connection.",
        "scriptBusyDo": "Wait for the script to finish. If it's stuck, an administrator can stop it with SCRIPT KILL.",
        "sqliteErrorDo": "Details has SQLite's own words. If you're not sure how to fix it, ask the question again in Ask, in your own words.",
        "syntaxDo": "Details shows where it went wrong. If you're not sure how to fix it, ask the question again in Ask, in your own words.",
        "timeoutDo": "Narrow it down and try again (add a filter, fetch fewer rows). Ask has a time limit so it doesn't slow your database down.",
        "tooManyConnectionsDo": "Close tabs or programs you aren't using and try again. For cloud databases, use the provider's pooled connection address.",
        "uniqueDo": "Use a value that isn't taken. If it's really the same record, update that row instead of adding a new one.",
        "uniqueDocDo": "Use a value that isn't taken. If it's really the same document, update that document instead of inserting another.",
        "writeConflictDo": "Try again.",
        "wrongPassDo": "Check the user name and password in Edit Connection.",
        "wrongTypeDo": "Check the key's type first (open it in the sidebar), then use a command for that type.",
      }
    `);
  });
  it("a row other rows point to: first don't delete it, mark it inactive", () => {
    expect(zh.fkInUseDo.startsWith("不删，把它标记成「已停用」")).toBe(true);
    expect(en.fkInUseDo.startsWith("Don't delete it: mark it as inactive")).toBe(true);
    expect(zh.foreignKeyDo).toContain("不删，把它标记成「已停用」");
    expect(en.foreignKeyDo).toContain("don't delete it: mark it as inactive");
  });
  it("NOT NULL: fill in a value, nothing about the structure", () => {
    expect(zh.notNullDo).not.toMatch(/结构|设计/);
    expect(en.notNullDo).not.toMatch(/structure|design/i);
  });
  it("deadlocks and write conflicts don't promise nothing was half-saved (a script may have saved earlier statements)", () => {
    for (const k of ["deadlockDo", "writeConflictDo"] as const) {
      expect(zh[k]).not.toMatch(/保存一半|没有任何改动/);
      expect(en[k]).not.toMatch(/half-saved|nothing was/i);
    }
  });
});

describe("a connection that dropped", () => {
  it("isn't explained as a wrong address", () => {
    const lost = { kind: "connection" as const, message: "The connection to the server was lost", code: "CONNECTION_LOST" };
    for (const db of ["postgres", "mysql", "sqlite", "redis", "mongodb"] as const) expect(classify(lost, db)).toBe("connectionLost");
    expect(classify({ kind: "connection", message: "Lost connection to server during query", code: "2013 (HY000)" }, "mysql")).toBe("connectionLost");
    expect(classify({ kind: "connection", message: "MySQL server has gone away", code: "2006" }, "mysql")).toBe("connectionLost");
    expect(classify({ kind: "connection", message: "terminating connection due to administrator command", code: "57P01" }, "postgres")).toBe("connectionLost");
    expect(classify({ kind: "connection", message: "the database system is starting up", code: "57P03" }, "postgres")).not.toBe("connectionLost");
    expect(classify({ kind: "connection", message: "Connection refused" }, "postgres")).toBe("connection");
  });
});

describe("the error panel's title", () => {
  it("says the connection was lost, not that it couldn't connect", async () => {
    const { titleOf } = await import("@/components/tabs/ErrorPanel");
    const { setDict } = await import("@/i18n");
    setDict("en", (await import("@/i18n/en")).default as never);
    expect(titleOf({ kind: "connection", code: "CONNECTION_LOST" })).toBe("Connection lost");
    expect(titleOf({ kind: "connection" })).toBe("Couldn’t connect");
  });
});
