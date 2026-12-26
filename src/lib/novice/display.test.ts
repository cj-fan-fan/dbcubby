import { describe, expect, it } from "vitest";

import { formatEpoch, formatMoney, shiftDecimal, showValue } from "./display";

describe("display rules", () => {
  it("shifts decimals exactly", () => {
    expect(shiftDecimal("12345", 100)).toEqual({ sign: "", int: "123", frac: "45" });
    expect(shiftDecimal("5", 100)).toEqual({ sign: "", int: "0", frac: "05" });
    expect(shiftDecimal("-5", 100)).toEqual({ sign: "-", int: "0", frac: "05" });
    expect(shiftDecimal("1230", 100)).toEqual({ sign: "", int: "12", frac: "30" });
    expect(shiftDecimal("12.5", 100)).toEqual({ sign: "", int: "0", frac: "125" });
    expect(shiftDecimal("-0", 100)).toEqual({ sign: "", int: "0", frac: "00" });
    expect(shiftDecimal("99999999999999999999", 100)).toEqual({ sign: "", int: "999999999999999999", frac: "99" });
    expect(shiftDecimal("7", 1)).toEqual({ sign: "", int: "7", frac: "" });
    expect(shiftDecimal("abc", 100)).toBeNull();
    expect(shiftDecimal("1e5", 100)).toBeNull();
    expect(shiftDecimal("12", 7)).toBeNull();
  });

  it("formats money in the rule's currency, for the interface language", () => {
    // The currency comes from the data (the rule), the formatting from the language.
    expect(formatMoney("1234567", { divisor: 100, currency: "CNY" }, "zh-CN")).toBe("¥12,345.67");
    expect(formatMoney("1234567", { divisor: 100, currency: "CNY" }, "en-US")).toBe("CN¥12,345.67");
    expect(formatMoney("1234567", { divisor: 100, currency: "USD" }, "en-US")).toBe("$12,345.67");
    expect(formatMoney("1234567", { divisor: 100, currency: "USD" }, "zh-CN")).toBe("US$12,345.67");
    expect(formatMoney("-250", { divisor: 100, currency: "USD" }, "en-US")).toBe("-$2.50");
    // Exact digits, never through floating point.
    expect(formatMoney("123456789012345678901", { divisor: 100, currency: "USD" }, "en-US")).toBe("$1,234,567,890,123,456,789.01");
    expect(formatMoney("5", { divisor: 1000, currency: "CNY" }, "zh-CN")).toBe("¥0.005");
    // An unknown but well-formed code: the number and the code.
    expect(formatMoney("250", { divisor: 100, currency: "ZZZ" }, "en-US")).toMatch(/2\.50/);
    // Rules the first 1.15.0 builds wrote (a sign, not a code) show as they did.
    expect(formatMoney("1234567", { divisor: 100, symbol: "¥" }, "zh-CN")).toBe("¥12,345.67");
    expect(formatMoney("-250", { divisor: 100, symbol: "$" }, "en-US")).toBe("-$2.50");
    expect(formatMoney("0.1", { divisor: 1 }, "en-US")).toBe("0.1");
    expect(formatMoney("x", { divisor: 100 }, "en-US")).toBeUndefined();
  });

  it("formats timestamps in the local time zone, refusing what isn't one", () => {
    const s = formatEpoch("1700000000", "s", "en-US");
    expect(s).toBe(formatEpoch("1700000000000", "ms", "en-US"));
    expect(s).toBe(formatEpoch("1700000000000000", "us", "en-US"));
    expect(s).toContain("2023");
    expect(formatEpoch("hello", "s", "en-US")).toBeUndefined();
    expect(formatEpoch("99999999999999999", "s", "en-US")).toBeUndefined();
  });

  it("prefers the noted meaning, else the rule, else nothing", () => {
    const values = [["1", "paid"]] as const;
    expect(showValue("1", values, { kind: "money", divisor: 100 }, "en-US")).toBe("paid");
    expect(showValue("250", values, { kind: "money", divisor: 100, currency: "USD" }, "en-US")).toBe("$2.50");
    expect(showValue("250", undefined, undefined, "en-US")).toBeUndefined();
    expect(showValue("250", undefined, { kind: "unknown" }, "en-US")).toBeUndefined();
  });
});
