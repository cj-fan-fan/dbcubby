// A GBK file whose Chinese comes late starts with plain ASCII, so the
// preview, which reads only the start, can't tell its encoding; the import reads the whole file.
// The choice then says "automatic, decided from the whole file", not "UTF-8 (detected)".
import { afterAll, describe, expect, it } from "vitest";

import type { FileSpec, Preview } from "@/lib/transfer";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";
import { encodingChoices } from "./ImportWizard";

const spec = (extra: Partial<FileSpec> = {}): FileSpec => ({ path: "/t/a.csv", format: "csv", encoding: "utf-8", encodingAuto: true, encodingSeen: false, header: true, ...extra });
const preview = (extra: Partial<Preview> = {}): Preview => ({
  spec: spec(),
  detectedEncoding: "utf-8",
  bom: false,
  sheets: [],
  columns: [],
  rows: [],
  more: true,
  fileSize: 4_000_000,
  warnings: [],
  typeNames: [],
  sampledAll: false,
  ...extra,
});

afterAll(() => setDict("zh", zh));

describe("the preview's encoding choice", () => {
  it.each(["zh", "en"] as const)("%s: plain ASCII at the start: automatic, from the whole file; nothing is called detected", (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const c = encodingChoices(spec(), preview());
    expect(c.value).toBe("");
    expect(c.options[0]).toEqual({ value: "", label: tr("transfer.encodingAutoWholeFile") });
    expect(c.options.map((o) => o.label).join("|")).not.toMatch(/detected|检测到/);
    expect(c.options.find((o) => o.value === "utf-8")?.label).toBe("UTF-8");
  });

  it("the start showed other than ASCII, or a BOM: automatic names what it reads as", () => {
    setDict("zh", zh);
    const gbk = tr("transfer.gb18030GBKSimplifiedChinese");
    expect(encodingChoices(spec({ encoding: "gb18030", encodingSeen: true }), preview({ detectedEncoding: "gb18030" })).options[0].label).toBe(tr("transfer.encodingAutoIs", { encoding: gbk }));
    expect(encodingChoices(spec(), preview({ bom: true })).options[0].label).toBe(tr("transfer.encodingAutoIs", { encoding: "UTF-8" }));
  });

  it("chosen by hand: that one is selected; an unlisted one is still there", () => {
    expect(encodingChoices(spec({ encoding: "big5", encodingAuto: false }), preview()).value).toBe("big5");
    const odd = encodingChoices(spec({ encoding: "koi8-r", encodingAuto: false }), preview());
    expect(odd.value).toBe("koi8-r");
    expect(odd.options[1]).toEqual({ value: "koi8-r", label: "koi8-r" });
  });
});
