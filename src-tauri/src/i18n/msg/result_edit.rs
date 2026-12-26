//! Texts of `result_edit`.

msgs! {
    RESULT_EDIT_ADD_MISSING_SELECT_EDIT: "把 {missing} 加进 SELECT 就能编辑。", "Add {missing} to the SELECT to edit it.";
    RESULT_EDIT_ADD_ROWID_SELECT_LIKE_SELECT: "把 rowid 加进 SELECT（如 SELECT rowid, *）就能编辑。", "Add rowid to the SELECT (like SELECT rowid, *) to edit it.";
    RESULT_EDIT_ALL_EXPRESSIONS_NOT_TABLE: "都是表达式，不来自表", "all are expressions, not from a table";
    RESULT_EDIT_CHANGE_DATA_QUERY_TABLES_BEHIND: "要修改数据，请查询视图背后的表。", "To change the data, query the tables behind the view.";
    RESULT_EDIT_CHANGE_DATA_QUERY_TABLE_DIRECTLY: "要修改数据，请直接查询这张表。", "To change the data, query this table directly.";
    RESULT_EDIT_CLAUSE_SEP: "；", "; ";
    RESULT_EDIT_COLUMNS_TABLE_NAME_WERE_READ: "表 {name} 的列是经视图读出来的，视图里的数据不能在这里修改", "The columns of table {name} were read through a view; data in a view can’t be changed here";
    RESULT_EDIT_CONTAINS_AGGREGATION: "包含聚合", "contains aggregation";
    RESULT_EDIT_CONTAINS_UNION_ANOTHER_SET_OPERATION: "包含 UNION 等集合运算", "contains UNION or another set operation";
    RESULT_EDIT_COULDNT_CONFIRM_TABLE_NAME_USED: "无法确认表 {name} 在这条查询里只用到一次：{e}", "Couldn’t confirm that table {name} is used only once in this query: {e}";
    RESULT_EDIT_COULDNT_READ_STRUCTURE_NO_DETAIL: "读不到表 {name} 的结构", "Couldn’t read the structure of table {name}";
    RESULT_EDIT_COULDNT_READ_STRUCTURE_TABLE_NAME: "读不到表 {name} 的结构：{e}", "Couldn’t read the structure of table {name}: {e}";
    RESULT_EDIT_COULDNT_READ_TABLE_STRUCTURE: "读不到表结构", "Couldn’t read the table structure";
    RESULT_EDIT_LIST_SEP: "、", ", ";
    RESULT_EDIT_MISSING_WHAT: "缺少{what}", "no {what} in the results";
    RESULT_EDIT_NAME_HAS_NO_PRIMARY_KEY: "{name} 没有主键", "{name} has no primary key";
    RESULT_EDIT_NAME_USED_MORE_THAN_ONCE: "{name} 用到了不止一次", "{name} is used more than once";
    RESULT_EDIT_NOT_ORDINARY_COLUMN_TABLE_NAME: "不是表 {name} 的普通列，不能修改", "Not an ordinary column of table {name}; can’t be changed";
    RESULT_EDIT_NO_COLUMNS: "没有列", "no columns";
    RESULT_EDIT_NO_PRIMARY_KEY: "没有主键", "No primary key";
    RESULT_EDIT_PLAN_DOESNT_READ_TABLE_NAME: "执行计划里没有读表 {name}，无法确认这些列来自哪一行", "The plan doesn’t read table {name}, so there’s no telling which row these columns come from";
    RESULT_EDIT_PRIMARY_KEY_LIST: "主键 {list}", "primary key {list}";
    RESULT_EDIT_RESULT_AGGREGATE_FUNCTION_DOESNT_CORRESPOND: "聚合函数的结果，不对应表里的某一行，只读", "The result of an aggregate function doesn’t correspond to a row in a table; read-only";
    RESULT_EDIT_RESULT_COMBINED_UNION_EXCEPT_INTERSECT: "UNION / EXCEPT / INTERSECT 合并出来的结果，不对应某张表的一行，只读", "A result combined by UNION / EXCEPT / INTERSECT doesn’t correspond to a row of a table; read-only";
    RESULT_EDIT_RESULT_EXPRESSION_FUNCTION_CONSTANT_ISNT: "表达式、函数或常量的结果，不是表里的列，只读", "The result of an expression, function or constant isn’t a table column; read-only";
    RESULT_EDIT_RESULT_HAS_NO_WHAT_TABLE: "结果里没有表 {name} 的{what}，无法确定改的是哪一行", "The result has no {what} of table {name}, so there’s no telling which row an edit is for";
    RESULT_EDIT_ROWID_LOCATES_ROW_CANT_CHANGED: "rowid 用来定位这一行，不能修改", "rowid locates the row and can’t be changed";
    RESULT_EDIT_SOURCE_UNCLEAR: "无法确认来源", "Source unclear";
    RESULT_EDIT_SYSTEM_COLUMN_CANT_CHANGED: "系统列，不能修改", "System column; can’t be changed";
    RESULT_EDIT_TABLE_HAS_NO_KEY_LOCATE: "这张表没有可以定位行的键", "This table has no key to locate rows by";
    RESULT_EDIT_TABLE_NAME_USED_READS_TIMES: "表 {name} 在这条查询里用到了 {reads} 次（自连接或子查询），无法确定这些列来自哪一行", "Table {name} is used {reads, plural, one {# time} other {# times}} in this query (self-join or subquery), so there’s no telling which row these columns come from";
    RESULT_EDIT_THESE_COLUMNS_COME_VIEW_NAME: "这些列来自视图 {name}，视图里的数据不能在这里修改", "These columns come from view {name}; data in a view can’t be changed here";
    RESULT_EDIT_UNIQUE_KEY_LIST: "唯一键 {list}", "unique key {list}";
    RESULT_EDIT_USE_TABLE_ONLY_ONCE_QUERY: "查询里只用一次这张表就能编辑。", "Use the table only once in the query to edit it.";
    RESULT_EDIT_VIEW: "来自视图", "From a view";
    RESULT_EDIT_VIEW_NAME: "来自视图 {name}", "From view {name}";
}
