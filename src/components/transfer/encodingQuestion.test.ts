// 1.15.2: a file with too few characters to tell its encoding is stopped before anything is
// written, and the words in it are shown first.
import { beforeEach, describe, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { Done } from "@/lib/transfer";

const joined: string[] = [];
const asked: { title: string; message: string; confirmLabel: string; cancelLabel?: string; focusCancel?: boolean }[] = [];
let answer = true;
vi.mock("@/components/ui/confirm", () => ({
  confirmAction: async (o: (typeof asked)[number]) => {
    asked.push({ ...o, message: o.message.replace(/\u2060/g, "") });
    joined.push(o.message);
    return answer;
  },
}));

import { useTransfers } from "@/stores/transfers";

import { askEncoding } from "./encodingQuestion";

const stopped = (data: Record<string, unknown>): Done => ({
  jobId: "j1",
  ok: false,
  cancelled: false,
  summary: null,
  error: { kind: "query", message: "x", code: "FILE_ENCODING_CONFIRM", data },
});

beforeEach(() => {
  asked.length = 0;
  joined.length = 0;
  answer = true;
  setDict("zh", zh);
});

describe("a file whose encoding isn't sure", () => {
  it("shows the words; going on runs it again, the other button goes back", async () => {
    useTransfers.setState({ jobs: [{ id: "j1" }, { id: "j2" }] as never });
    const again = vi.fn();
    const other = vi.fn();
    const d = stopped({ samples: ["张三", "北京"], utf8: null });
    expect(askEncoding(d, "a.sql", again, other)).toBe(true);
    await Promise.resolve();
    expect(useTransfers.getState().jobs.map((j) => j.id)).toEqual(["j2"]);
    expect(asked[0].message).toBe("这个文件不是 UTF-8。按 GBK 读，里面的文字是：张三、北京。对吗？");
    expect([asked[0].confirmLabel, asked[0].cancelLabel]).toEqual(["文字是对的，继续", "换一种编码"]);
    expect(asked[0].focusCancel).toBe(true);
    expect([again.mock.calls.length, other.mock.calls.length]).toEqual([1, 0]);

    answer = false;
    askEncoding(d, "a.sql", again, other);
    await Promise.resolve();
    expect([again.mock.calls.length, other.mock.calls.length]).toEqual([1, 1]);
  });

  it("valid UTF-8 as well: both readings", () => {
    const d = stopped({ samples: ["女"], utf8: ["Ů"] });
    askEncoding(d, "a.sql", () => {}, () => {});
    expect(asked[0].message).toContain("按 GBK 读，里面的文字是：女。");
    expect(asked[0].message).toContain("如果应该是：Ů，");
    setDict("en", en);
    askEncoding(d, "a.sql", () => {}, () => {});
    expect(asked[1].message).toMatch(/contains: 女\. Is that right\? If it should be Ů, /);
  });

  it("a GBK file with a few doubtful places: says so and shows those", () => {
    const d = stopped({ samples: ["涓枃", "臧矙"], nearly: true, times: 5000 });
    askEncoding(d, "a.sql", () => {}, () => {});
    expect(asked[0].message).toBe("这个文件几乎都是 GBK，只有这几处也可能是别的编码，一共出现 5000 次。按 GBK 读，它们是：涓枃、臧矙。对吗？");
    expect(asked[0].focusCancel).toBe(true);
    setDict("en", en);
    askEncoding(d, "a.sql", () => {}, () => {});
    expect(asked[1].message).toMatch(/^This file is almost all GBK .*, found 5000 times in all\. Read as GBK, they are: 涓枃, 臧矙\. Is that right\?$/);
    askEncoding(stopped({ samples: ["涓枃"], nearly: true, times: 1 }), "a.sql", () => {}, () => {});
    expect(asked[2].message).toContain("another encoding, found once. Read as GBK");
  });

  it("a short word isn't split across two lines, a long one may wrap", () => {
    const long = "张".repeat(30);
    askEncoding(stopped({ samples: ["鍚嶇О", long], nearly: true, times: 3 }), "a.sql", () => {}, () => {});
    expect(joined[0]).toContain("：鍚\u2060嶇\u2060О、" + long + "。");
    askEncoding(stopped({ samples: ["男", "女人"], utf8: ["Ů"] }), "a.sql", () => {}, () => {});
    expect(joined[1]).toContain("：男、女\u2060人。");
  });

  it("any other end of the job isn't asked about", () => {
    const d = { ...stopped({}), error: { kind: "query" as const, message: "x", code: "FILE_ENCODING" } };
    expect(askEncoding(d, "a.sql", () => {}, () => {})).toBe(false);
    expect(askEncoding({ ...d, ok: true, error: null }, "a.sql", () => {}, () => {})).toBe(false);
    expect(asked).toHaveLength(0);
  });
});
