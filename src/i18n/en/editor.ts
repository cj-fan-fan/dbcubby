import type zh from "../zh/editor";
import type { Strings } from "../types";

export default {
  dbOrdersFindSortRuns: "db.orders.find({ status: \"paid\" }).sort({ _id: -1 })  —  ⌘↵ runs the statement at the cursor",
  typeSQLRunsStatementCursor: "Type SQL. ⌘↵ runs the statement at the cursor or the selected text, ⇧⌘↵ runs all",
} satisfies Strings<typeof zh>;
