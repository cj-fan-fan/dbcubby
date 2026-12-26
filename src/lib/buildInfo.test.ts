// 1.17.0: the Windows package is made from a copy without .git (scripts/windows-package.sh), so
// that script works out the build line 关于 DBCubby shows. It must count the same commits as
// build.rs does from git: both lists of what doesn't make another build are the same.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

const patterns = (text: string) => [...text.matchAll(/:\(top,exclude\)[^"'\s]+/g)].map((m) => m[0]).sort();

describe("build info", () => {
  it("is worked out by the same rule for the Windows package", () => {
    const build = patterns(readFileSync(join(process.cwd(), "src-tauri/build.rs"), "utf8"));
    const script = patterns(readFileSync(join(process.cwd(), "scripts/windows-package.sh"), "utf8"));
    expect(build.length).toBeGreaterThan(5);
    expect(script).toEqual(build);
  });
});
