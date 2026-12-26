//! Texts of `edit`.

msgs! {
    EDIT_ADD_PRIMARY_KEY_EDIT_E: "加上主键后就能编辑，例如：ALTER TABLE {table} ADD PRIMARY KEY (列名);", "Add a primary key to edit it, e.g. ALTER TABLE {table} ADD PRIMARY KEY (column);";
    EDIT_ADD_PRIMARY_KEY_EDIT_E_G: "加上主键后就能编辑，例如：ALTER TABLE {table} ADD PRIMARY KEY ({id});", "Add a primary key to edit it, e.g. ALTER TABLE {table} ADD PRIMARY KEY ({id});";
    EDIT_ADD_PRIMARY_KEY_EDIT_SQLITE: "加上主键后就能编辑。SQLite 不能给已有的表加主键：建一张带 PRIMARY KEY 的新表，把数据复制过去再改名。", "Add a primary key to edit it. SQLite can’t add a primary key to an existing table: create a new table with a PRIMARY KEY, copy the data over, then rename it.";
    EDIT_BINARY_COLUMN_CAN_ONLY_VIEWED: "二进制列：只能以十六进制查看", "Binary column: can only be viewed as hex";
    EDIT_BINARY_VALUE_KEY_COLUMN_NAME: "键列 {name} 的二进制值太长，无法定位这一行", "The binary value of key column {name} is too long to locate the row";
    EDIT_CHANGE_DATA_OPEN_TABLES_BEHIND: "要修改数据，请打开视图背后的表。", "To change the data, open the tables behind the view.";
    EDIT_COLUMN_NAME_CANT_CHANGED_WHY: "列 {name} 不能修改：{why}", "Column {name} can’t be changed: {why}";
    EDIT_GENERATED_COLUMN_DATABASE_COMPUTES_VALUE: "生成列：值由数据库根据表达式计算，不能修改", "Generated column: the database computes the value from an expression, so it can’t be changed";
    EDIT_IDENTITY_COLUMN_GENERATED_ALWAYS_DATABASE: "标识列（GENERATED ALWAYS）：值由数据库生成，不能修改", "Identity column (GENERATED ALWAYS): the database generates the value, so it can’t be changed";
    EDIT_INVALID_ROWID: "rowid 不对", "Invalid rowid";
    EDIT_INVALID_ROWID_T: "rowid 不对：{t}", "Invalid rowid: {t}";
    EDIT_KEY_COLUMN_NAME_NULL_SO: "键列 {name} 的值是 NULL，无法定位这一行", "Key column {name} is NULL, so the row can’t be located";
    EDIT_MATERIALIZED_VIEW_CONTENT_SNAPSHOT_QUERY: "这是物化视图：内容是查询结果的快照，不能直接修改。", "This is a materialized view: its content is a snapshot of a query result and can’t be changed directly.";
    EDIT_MISSING_VALUE_KEY_COLUMN_NAME: "缺少键列 {name} 的值", "Missing the value of key column {name}";
    EDIT_REGENERATE_REFRESH_MATERIALIZED_VIEW_TABLE: "用 REFRESH MATERIALIZED VIEW {table} 重新生成。", "Regenerate it with REFRESH MATERIALIZED VIEW {table}.";
    EDIT_TABLE_HAS_NO_COLUMN_NAME: "表里没有列 {name}（表结构可能已经变了，请刷新）", "The table has no column {name} (its structure may have changed; refresh)";
    EDIT_TABLE_HAS_NO_KEY_LOCATE: "这张表没有可以定位行的键", "This table has no key to locate rows by";
    EDIT_TABLE_HAS_NO_PRIMARY_KEY: "这张表没有主键，也没有所有列都不为空的唯一索引，无法确定改的是哪一行，所以只能查看。", "This table has no primary key and no unique index whose columns are all NOT NULL, so there’s no way to tell which row an edit is for; it’s view-only.";
    EDIT_VIEW_DATA_COMES_QUERY_CANT: "这是视图：数据来自一条查询，不能在这里修改。", "This is a view: its data comes from a query and can’t be changed here.";
}
