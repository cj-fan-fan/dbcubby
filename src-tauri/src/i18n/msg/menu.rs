//! The native menu bar (`menu.rs`). Title Case, like macOS's own menus.

msgs! {
    MENU_ABOUT: "关于 {name}", "About {name}";
    MENU_BUILD: "构建 {label}", "Build {label}";
    MENU_SETTINGS: "设置…", "Settings…";
    MENU_SERVICES: "服务", "Services";
    MENU_HIDE: "隐藏 {name}", "Hide {name}";
    MENU_HIDE_OTHERS: "隐藏其他", "Hide Others";
    MENU_SHOW_ALL: "全部显示", "Show All";
    MENU_QUIT: "退出 {name}", "Quit {name}";

    MENU_FILE: "文件", "File";
    MENU_NEW_CONNECTION: "新建连接…", "New Connection…";
    MENU_NEW_QUERY: "新建查询", "New Query";
    MENU_OPEN_PROJECT_FOLDER: "打开项目文件夹…", "Open Project Folder…";
    MENU_NEW_TABLE: "新建表…", "New Table…";
    MENU_DESIGN_TABLE: "设计表", "Design Table";
    MENU_ER_DIAGRAM: "ER 图", "ER Diagram";
    MENU_EXPORT: "导出…", "Export…";
    MENU_IMPORT_DATA: "导入数据…", "Import Data…";
    MENU_RUN_SQL_FILE: "执行 SQL 文件…", "Run SQL File…";
    MENU_DUMP_DATABASE: "转储数据库…", "Dump Database…";
    MENU_GENERATE_DATA: "生成测试数据…", "Generate Test Data…";
    MENU_IMPORT_CONNECTIONS: "导入连接…", "Import Connections…";
    MENU_EXPORT_CONNECTIONS: "导出连接…", "Export Connections…";
    MENU_CLOSE_TAB: "关闭标签页", "Close Tab";
    MENU_CLOSE_WINDOW: "关闭窗口", "Close Window";

    MENU_EDIT: "编辑", "Edit";
    MENU_UNDO: "撤销", "Undo";
    MENU_REDO: "重做", "Redo";
    MENU_CUT: "剪切", "Cut";
    MENU_COPY: "拷贝", "Copy";
    MENU_PASTE: "粘贴", "Paste";
    MENU_SELECT_ALL: "全选", "Select All";
    MENU_ADD_CURSOR_ABOVE: "添加光标到上一行", "Add Cursor Above";
    MENU_ADD_CURSOR_BELOW: "添加光标到下一行", "Add Cursor Below";
    MENU_SELECT_NEXT: "选中下一个相同的词", "Select Next Occurrence";
    MENU_SELECT_ALL_OCCURRENCES: "选中全部相同的词", "Select All Occurrences";
    MENU_RECT_SELECT_HINT: "按住 ⌥ 拖动：按列（矩形）选择", "⌥-Drag to Select a Column (Rectangle)";

    MENU_QUERY: "查询", "Query";
    MENU_RUN: "执行当前语句", "Run Statement";
    MENU_RUN_ALL: "全部执行", "Run All";
    MENU_EXPLAIN: "执行计划（估算）", "Explain (Estimate)";
    MENU_EXPLAIN_ANALYZE: "执行计划（实际执行）", "Explain Analyze (Runs It)";
    MENU_FORMAT_SQL: "格式化 SQL", "Format SQL";
    MENU_AI_ASK: "AI 写查询…（编辑器里 ⌘I）", "Ask AI to Write a Query… (⌘I in the Editor)";
    MENU_AI_EXPLAIN: "AI 解释这条语句", "Ask AI to Explain This Statement";
    MENU_AI_SLOW: "AI：为什么慢", "Ask AI Why It’s Slow";
    MENU_SQL_CHECK: "核对 SQL", "Check SQL";
    MENU_TX_COMMIT: "提交事务", "Commit Transaction";
    MENU_TX_ROLLBACK: "回滚事务", "Roll Back Transaction";
    MENU_TOGGLE_COMMIT_MODE: "切换自动 / 手动提交", "Switch Auto / Manual Commit";
    MENU_SAVE_FAVORITE: "收藏当前语句…", "Save Statement to Favorites…";
    MENU_COMMAND_PALETTE: "命令面板…", "Command Palette…";

    MENU_DATA: "数据", "Data";
    MENU_SAVE_EDITS: "保存改动", "Save Changes";
    MENU_PREVIEW_EDITS: "预览 SQL…", "Preview SQL…";
    MENU_DISCARD_EDITS: "放弃全部改动", "Discard All Changes";
    MENU_REFRESH: "刷新", "Refresh";
    MENU_ADD_ROW: "新增行", "Add Row";
    MENU_DUPLICATE_ROW: "复制行", "Duplicate Row";
    MENU_DELETE_ROWS: "删除所选行", "Delete Selected Rows";
    MENU_SET_NULL: "设为 NULL", "Set to NULL";
    MENU_SET_DEFAULT: "设为 DEFAULT", "Set to DEFAULT";
    MENU_FOLLOW_LINK: "跳到关联行", "Go to Linked Row";

    MENU_VIEW: "显示", "View";
    MENU_TOGGLE_SIDEBAR: "显示/隐藏侧边栏", "Show/Hide Sidebar";
    MENU_HISTORY: "查询历史", "Query History";
    MENU_FAVORITES: "收藏", "Favorites";
    MENU_TOGGLE_CHART: "表格 / 图表", "Grid / Chart";
    MENU_FULLSCREEN: "进入全屏幕", "Enter Full Screen";

    MENU_TOOLS: "工具", "Tools";
    MENU_SCHEMA_DIFF: "结构对比…", "Compare Schemas…";
    MENU_DATA_DIFF: "数据对比…", "Compare Data…";
    MENU_SAVE_SNAPSHOT: "保存结构快照…", "Save Schema Snapshot…";
    MENU_SNAPSHOTS: "结构快照", "Schema Snapshots";
    MENU_SERVER_STATUS: "服务器状态", "Server Status";
    MENU_USERS: "用户和权限", "Users & Privileges";
    MENU_SCHEDULES: "定时任务…", "Scheduled Tasks…";
    MENU_AGENT_ACTIVITY: "Agent 活动…", "Agent Activity…";
    MENU_DB_NOTES: "库的说明", "Database Notes";
    MENU_HEALTH_CHECK: "数据库体检", "Database Health Check";
    MENU_FIND_IN_DATABASE: "在库里查找…", "Find in Database…";
    MENU_HELP: "帮助", "Help";
    MENU_CHECK_UPDATES: "检查更新…", "Check for Updates…";
    MENU_REPORT_PROBLEM: "报告问题…", "Report a Problem…";
    MENU_OPEN_SOURCE: "开源组件", "Open-Source Components";
    MENU_QA: "问答", "Ask";

    MENU_WINDOW: "窗口", "Window";
    MENU_MINIMIZE: "最小化", "Minimize";
    MENU_ZOOM: "缩放", "Zoom";
    MENU_MORE: "更多", "More";
    MENU_SIMPLE_MODE: "简单模式", "Simple Mode";
    MENU_GLOSSARY: "术语表", "Glossary";
    MENU_BACKUP_RESTORE: "备份和恢复…", "Backup & Restore…";
}
