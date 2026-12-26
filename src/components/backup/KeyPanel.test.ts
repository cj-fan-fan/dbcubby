// @vitest-environment node
// 1.12.0: "start over" keeps the key that is in the Keychain now (a new one only when
// there is none), so the confirmation must not promise a new key.
import { describe, expect, it } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";

describe("start over confirmation", () => {
  it("says new backups use the key now in the Keychain", () => {
    expect(zh.backup.startOverMessage).toContain("钥匙串里现在的密钥");
    expect(zh.backup.startOverMessage).not.toContain("一把新的密钥。");
    expect(en.backup.startOverMessage).toContain("the key now in the Keychain");
    expect(en.backup.startOverMessage).not.toContain("use a new key.");
  });
});
