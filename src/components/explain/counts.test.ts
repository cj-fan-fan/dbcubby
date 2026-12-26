// The plan's counts read right in English with 1 and with 2 ("Returned 1 row", "1 row filtered
// out", "1 parallel worker planned"), and Chinese reads as before.
import { afterAll, describe, expect, it } from "vitest";

import { nodeChips, returnedText } from "@/components/explain/bits";
import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { PlanNode } from "@/lib/explain";

afterAll(() => setDict("zh", zh));

function node(over: Partial<PlanNode>): PlanNode {
  const none = { removedRows: null, docsExamined: null, filter: null, spill: null, batches: null, filesort: false, tempTable: false, workersLaunched: null, workersPlanned: null };
  return { ...none, ...over } as unknown as PlanNode;
}
const chips = (over: Partial<PlanNode>) => nodeChips(node(over)).map((c) => c.text);

describe("plan counts", () => {
  it("en: singular for one", () => {
    setDict("en", en as never);
    expect([returnedText(1, false), returnedText(2, false), returnedText(1, true), returnedText(2, true)]).toEqual(["1 row", "2 rows", "1 document", "2 documents"]);
    expect(chips({ removedRows: 1 })).toEqual(["1 row filtered out"]);
    expect(chips({ removedRows: 2 })).toEqual(["2 rows filtered out"]);
    expect(chips({ removedRows: 1, docsExamined: 5 })).toEqual(["1 document filtered out"]);
    expect(chips({ removedRows: 2, docsExamined: 5 })).toEqual(["2 documents filtered out"]);
    expect(chips({ workersPlanned: 1 })).toEqual(["1 parallel worker planned"]);
    expect(chips({ workersPlanned: 2 })).toEqual(["2 parallel workers planned"]);
    expect(chips({ workersPlanned: 1, workersLaunched: 1 })).toEqual(["1/1 parallel worker"]);
    expect(chips({ workersPlanned: 2, workersLaunched: 1 })).toEqual(["1/2 parallel workers"]);
  });

  it("zh: as before", () => {
    setDict("zh", zh);
    expect([returnedText(1, false), returnedText(2, true)]).toEqual(["1 行", "2 份文档"]);
    expect(chips({ removedRows: 2 })).toEqual(["过滤掉 2 行"]);
    expect(chips({ removedRows: 2, docsExamined: 5 })).toEqual(["过滤掉 2 份文档"]);
    expect(chips({ workersPlanned: 2, workersLaunched: 1 })).toEqual(["1/2 个并行进程"]);
  });
});
