export default {
  dbOrdersFindSortRuns: "db.orders.find({ status: \"paid\" }).sort({ _id: -1 })  —  ⌘↵ 执行光标所在语句",
  typeSQLRunsStatementCursor: "输入 SQL，⌘↵ 执行光标所在语句或选中的文本，⇧⌘↵ 全部执行",
} as const;
