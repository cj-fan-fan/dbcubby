// @vitest-environment node
// Third Windows recheck, "later" 5: of the codes beside an error, only the app's own are left out;
// every code the Rust side sets by itself is either one of them or the database's own kind.
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

import { shownCode } from "@/lib/plain/classify";

/** Codes the app sets that copy a database's own (Redis, SQLite, MongoDB): shown. */
const DATABASES = new Set(["READONLY", "WRONGPASS", "13 Unauthorized"]);

function rustFiles(dir: string, out: string[] = []): string[] {
  for (const n of readdirSync(dir)) {
    const p = join(dir, n);
    if (statSync(p).isDirectory()) rustFiles(p, out);
    else if (n.endsWith(".rs")) out.push(p);
  }
  return out;
}

describe("codes beside an error", () => {
  it("shows the database's, whatever they look like", () => {
    for (const c of ["23505", "42P01", "1062 (23000)", "SQLITE_CONSTRAINT", "SQLITE_BUSY", "WRONGTYPE", "NOAUTH", "DuplicateKey", "11000"]) {
      expect(shownCode(c)).toBe(c);
    }
  });

  it("leaves out every code of the app's own", () => {
    const codes = new Set<string>();
    for (const f of rustFiles("src-tauri/src")) {
      for (const m of readFileSync(f, "utf8").matchAll(/(?:with_code\(|code: Some\(|code = Some\()"([^"]+)"/g)) codes.add(m[1]);
    }
    expect(codes.size).toBeGreaterThan(50);
    const shown = [...codes].filter((c) => shownCode(c) !== null && !/\d/.test(c) && !c.startsWith("SQLITE_") && !DATABASES.has(c));
    expect(shown).toEqual([]);
    for (const c of ["CONNECTION_LOST", "EDIT_STALE", "BACKUP_FAILED", "CANCELLED"]) expect(shownCode(c)).toBeNull();
  });
});
