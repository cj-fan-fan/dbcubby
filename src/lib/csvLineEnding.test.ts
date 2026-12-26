// A CSV exported on Windows ends its lines with CRLF by default, as
// Windows programs expect (and RFC 4180 says); macOS keeps LF.
import { afterEach, describe, expect, it, vi } from "vitest";

const g = globalThis as { __DBC_PLATFORM__?: string };

afterEach(() => {
  delete g.__DBC_PLATFORM__;
  vi.resetModules();
});

describe("CSV line endings by default", () => {
  it("are CRLF on Windows", async () => {
    g.__DBC_PLATFORM__ = "windows";
    vi.resetModules();
    const { DEFAULT_CSV } = await import("./transfer");
    expect(DEFAULT_CSV.lineEnding).toBe("\r\n");
  });

  it("stay LF on macOS", async () => {
    vi.resetModules();
    const { DEFAULT_CSV } = await import("./transfer");
    expect(DEFAULT_CSV.lineEnding).toBe("\n");
  });
});
