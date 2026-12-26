// Statements nested thousands of levels deep, or with a prefix repeated thousands of times, up to
// nearly a megabyte, read by every reader of SQL text in the interface: splitting, the danger
// check, the first-word check, the lint, completion, parameters, joins, the AI plan, scheduled
// scripts. None may run out of stack ("Maximum call stack size exceeded") or take long.
// Formatting is left out: it only runs when asked, in a separate library that is slow on such
// text but does not run out of stack.
import { describe, expect, it } from "vitest";
import { notSingle, writes } from "./aiPlan";
import { scriptDangers } from "./scheduleScript";
import { type Dialect, looksLikeMysqlCompound, scanSql, splitStatements, statementAt } from "./sql";
import { findDangers } from "./sqlDanger";
import { unknownFirstWord } from "./sqlFirstWord";
import { joinContext, tablesInSql } from "./sqlJoin";
import { lintStatements, sqlNames } from "./sqlLint";
import { findPlaceholders } from "./sqlParams";
import { scopeCompletion } from "./sqlScope";
import { tokenizeSql } from "./sqlTokens";

/** Prefixes, each with what closes one of them ("": nothing to close). */
const PREFIXES: [string, string][] = [
  ["(", ")"],
  ["SELECT (", ")"],
  ["WITH a AS (", ") SELECT 1"],
  ["COPY (", ") TO STDOUT"],
  ["CREATE TABLE a AS ", ""],
  ["EXPLAIN ", ""],
  ["EXPLAIN ANALYZE ", ""],
  ["SET STATEMENT a=1 FOR ", ""],
  ["ANALYZE ", ""],
  ["BEGIN ", ""],
  ["DECLARE ", ""],
  ["BEGIN NOT ATOMIC ", ""],
  ["CASE WHEN ", " THEN 1 END"],
  ["NOT ", ""],
  ["/*! ", " */"],
  ["/*M! ", " */"],
  ["-- \n", ""],
];

const CORE = "DELETE FROM t WHERE 1 = 1";
const NEARLY_1MB = 1_000_000;
const DIALECTS: Dialect[] = ["postgres", "mysql", "sqlite", "generic"];

/** Every reader, by name. */
const READERS: [string, (sql: string, d: Dialect) => unknown][] = [
  ["scanSql / splitStatements / statementAt", (s, d) => [scanSql(s, { dialect: d }), splitStatements(s, { dialect: d }), statementAt(s, s.length >> 1, { dialect: d })]],
  ["tokenizeSql", (s, d) => tokenizeSql(s, d)],
  ["findDangers", (s, d) => findDangers(splitStatements(s, { dialect: d }).map((st) => ({ sql: st.text })), d)],
  ["findDangers (whole text)", (s, d) => findDangers([{ sql: s }], d)],
  ["unknownFirstWord", (s, d) => unknownFirstWord(s, d)],
  ["lint", (s, d) => lintStatements([{ sql: s, from: 0 }], { dialect: d, tables: [], links: [], sqlMode: null, bigTableRows: 100_000 })],
  ["sqlNames", (s, d) => sqlNames(s, d)],
  ["findPlaceholders", (s, d) => findPlaceholders(s, d)],
  ["scopeCompletion", (s, d) => scopeCompletion(s, s.length, d, () => ["a"])],
  ["joins", (s) => [tablesInSql(s), joinContext(s)]],
  ["looksLikeMysqlCompound", (s) => looksLikeMysqlCompound(s)],
  ["AI plan (one statement, writes)", (s, d) => [notSingle(s, d), writes(s, d)]],
  ["scheduled script dangers", (s, d) => scriptDangers(s, d === "postgres" ? "postgres" : d === "mysql" ? "mysql" : "sqlite")],
];

/** About a second each; the test machine may be slower. */
const LIMIT_MS = 3000;

describe("deeply nested statements", () => {
  for (const [prefix, close] of PREFIXES) {
    const counts = [2_000, 20_000, Math.floor((NEARLY_1MB - CORE.length) / (prefix.length + close.length))];
    for (const n of counts) {
      for (const closed of close ? [false, true] : [false]) {
        it(`${JSON.stringify(prefix)} x ${n}${closed ? ", closed" : ""}`, () => {
          const sql = prefix.repeat(n) + CORE + (closed ? close.repeat(n) : "");
          const slow: string[] = [];
          for (const [name, read] of READERS) {
            for (const d of DIALECTS) {
              const t0 = performance.now();
              expect(() => read(sql, d), `${name}, ${d}`).not.toThrow();
              const ms = performance.now() - t0;
              if (ms > LIMIT_MS) slow.push(`${name}, ${d}: ${Math.round(ms)} ms`);
            }
          }
          expect(slow).toEqual([]);
        }, 600_000);
      }
    }
  }
});
