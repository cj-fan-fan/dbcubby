// @vitest-environment node
// The install guide and the front pages name the packages as DBCubby_<版本>_…, never one version:
// a version written there goes stale at the next release, and nothing would say so. The release
// steps keep V=1.18.0 as the example to replace (the signing tool's tests paste them as they are).
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

const root = process.cwd();
// In the private repository the front pages are in release/public/; in the public one, at the top.
const front = existsSync(join(root, "release/public")) ? ["release/public/README.md", "release/public/README.en.md"] : ["README.md", "README.en.md"];
const PINNED = [/DBCubby_\d+\.\d+\.\d+_/, /\bVersion \d+\.\d+\.\d+/, /当前版本\s*\d/, /current version \d/i];

describe("docs that would go stale at the next release", () => {
  it.each(["docs/install.md", ...front])("%s names no version as the current one", (file) => {
    const lines = readFileSync(join(root, file), "utf8").split("\n");
    const found = lines.map((l, i) => [i + 1, l] as const).filter(([, l]) => PINNED.some((r) => r.test(l)));
    expect(found.map(([n, l]) => `${file}:${n}: ${l.slice(0, 120)}`)).toEqual([]);
  });
});
