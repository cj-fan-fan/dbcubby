# 架构

轻、快优先：Rust 后端只做连接和数据搬运，前端只渲染当前需要的东西（表格用 canvas，树和标签页按需加载）。

## 目录

```
src-tauri/                 Rust 后端（Tauri 2）
  src/lib.rs               应用入口：插件、状态、菜单、命令注册
  src/platform/            只和系统有关的代码：mod.rs 是接口，unix.rs / macos.rs 是 Mac，windows/ 是 Windows，names.rs / paths.rs 是文件名和
                           路径的规则。别处没有 cfg，只调 platform::…（见 windows.md）
  src/store/vault.rs       Windows 的密码文件：AES-256-GCM 加密，主密钥在凭据管理器（windows.md「密码怎么存」）
  src/trace.rs             量性能用的时间线：只有设了 DB_CLIENT_TRACE=<文件> 才写（`<微秒时间戳> <标签>` 一行一条），前端经 trace_mark 命令写
  src/menu.rs              原生菜单；快捷键以 `menu` 事件转发给前端
  src/error.rs             DbError：{ kind, message, detail, hint, code, position }
  src/value.rs             传给前端的值（Cell / ColumnMeta / QueryResult）
  src/state.rs             活动连接：元数据连接 + 每个标签页的会话
  src/store/config.rs      连接配置 JSON（应用配置目录 / connections.json，无密码）
  src/store/secrets.rs     密码：release 所有连接合成一条钥匙串项目；debug 构建存 0600 本地文件（见 docs/development.md「签名与钥匙串」）。
                           槽位：`<id>` 数据库密码，`<id>#ssh` SSH 服务器密码 / 私钥口令，`<id>#jump<N>` 第 N 个跳板机，
                           `<id>#tls` 客户端私钥口令；一次保存只重写一次，删除连接时一起删
  src/store/history.rs     查询历史：数据目录里的 history.sqlite；写入在阻塞线程池里做，失败不影响执行；按条数 / 天数清理
  src/store/redact.rs      写入历史前把密码换成 ***（SQL / Redis / mongo shell 各一个小分词器，按位置找密码；注释里的文字放进一份等长副本、注释以外换成空格再走一遍同样的规则，相邻的行注释连起来看，结果只留在各自那段注释里；MySQL 的 /*!…*/ 当语句读，PostgreSQL 的块注释可以嵌套）
  src/store/favorites.rs   收藏：数据目录里的 favorites.json，导出 / 导入 JSON
  src/store/settings.rs    设置：数据目录里的 settings.json（历史保留条数 / 天数）
  src/store/er_layouts.rs  ER 图拖过的位置和显示选项：数据目录里的 er_layouts.json，按连接 / 库 / schema（/ 中心表）存，最多 300 张图
  src/store/virtual_relations.rs ER 图的虚拟关系和忽略的建议：数据目录里的 virtual_relations.json，按连接 → 库存（PostgreSQL 的
                           各 schema 共用一份，关系里写 schema）；从不写数据库；删除连接时一起删，.dbconn 可以带上
  src/notes/                库的说明（1.8.0）：模型、存储、Markdown、合并、事实收集、agent 的建议、写回注释（见下面「1.8.0：库的说明」）
  src/store/connfile.rs    连接的导出和导入（.dbconn）：文件格式和加密、收集要导出的、预览（冲突、缺的文件）、
                           计划（跳过 / 覆盖 / 两个都留）和全有或全无的写入（见下面「连接的导出和导入」）
  src/transaction.rs       手动提交模式：哪些语句前要先 BEGIN（事务状态本身来自数据库，不靠解析 SQL）
  src/edit.rs              表格编辑：表结构 → 每列的编辑器和是否可改、怎样找到一行；一批改动 → 带绑定参数的语句（方言相关的 SQL 都在这里，有单元测试）
  src/transfer/            导入、导出、转储、执行 SQL 文件（不依赖 Tauri，集成测试直接调用；见下面「导入导出」）
    job.rs                 进度、停止、出错时提问（SQL 文件），Summary
    export.rs              关系型导出：查询结果 / 表 / 多张表 → CSV、TSV、Excel、JSON、JSON Lines、SQL INSERT
    import.rs              文件 → 表：批量多行 INSERT（绑定参数），追加 / 清空 / 按主键更新，全部回滚或跳过（错误文件）
    source.rs, encoding.rs 要导入的文件：流式读取 CSV / TSV / Excel / JSON / JSON Lines，编码识别（BOM、UTF-8、GB18030、Windows-1252），预览
    infer.rs               新表的列类型推断、日期格式
    csv.rs, xlsx.rs, json.rs, sqlgen.rs  各格式的读写（xlsx 用 rust_xlsxwriter 写、calamine 读；sqlgen 按方言生成 CREATE TABLE / INSERT）
    dump.rs                转储成 .sql（MySQL SHOW CREATE，PostgreSQL 从系统目录生成，SQLite 取 sqlite_master）
    sqlfile.rs, splitter.rs  执行 .sql 文件：流式切分语句（src/lib/sql.ts 的 Rust 版），出错时问跳过 / 中止
    mongo.rs               MongoDB 导出（游标 → Extended JSON / JSON Lines / CSV）和导入
    copy.rs                “复制为”：表格里已有的格子 → CSV / TSV / JSON / SQL INSERT / Markdown
  src/design/              表结构设计（不依赖 Tauri，集成测试 tests/design.rs 直接调用；见下面「表结构设计」）
    model.rs               TableDesign：列、主键、索引、唯一 / 检查约束、外键、表选项；每一项带稳定的 id
    types.rs               各方言的类型列表（下拉框）、类型分类、整数范围，类型 + 长度 + 精度 → SQL
    read.rs                从系统目录读成 TableDesign（PostgreSQL pg_catalog、MySQL information_schema、SQLite sqlite_master + PRAGMA），行数估计和大小，目录（类型、引擎、字符集、排序规则、可引用的表）
    sqlite_parse.rs        SQLite 的 CREATE TABLE / CREATE INDEX 小解析器（PRAGMA 读不到的：约束名、AUTOINCREMENT、生成列表达式、索引的 WHERE）
    ddl.rs                 两个 TableDesign 的差异 → DDL（按 id 对比，改名就是 RENAME）；每种方言的 ALTER、SQLite 的 12 步重建，危险改动和说明
    check.rs               保存前查数据：会被截断 / 转不过去 / 违反新约束的行数和示例
    apply.rs               执行：PostgreSQL / SQLite 一个事务、出错全部回滚；MySQL 逐条执行、出错停下，报告每条的状态
    ops.rs                 侧栏的重命名、复制（仅结构 / 结构和数据）、清空、删除，表的完整 DDL
  src/schema_diff/         结构对比和同步（不依赖 Tauri，集成测试 tests/schema_diff.rs 经 commands::schema_diff 调用；见下面「结构对比和同步」）
    read.rs                一边的全部结构：表经设计器的读取（TableDesign）、视图、PostgreSQL 序列和枚举、函数 / 过程 / 触发器；查询条数固定，和表数无关
    normalize.rs           规范化：表达式、类型别名、默认值、排序规则……意思一样就比较相等（纯函数，单元测试）
    compare.rs             按名字配对表和列，按作用配对索引和约束；改名标记；四组结果和每个对象的两边 DDL
    sync.rs                同步脚本：每张表描述成要变成的样子，交给设计器的 ddl::plan，分阶段排顺序；风险标记、预检结果标到语句上
    sqlfile.rs             .sql 文件 → 临时库：逐行过滤（psql 元命令、COPY 数据块）、展开 MySQL 的 /*!NNNNN … */、按语句改写
                           （文件自己的库名 / schema 名换成临时的，数据和管理语句跳过，指向别的库报错）、逐条执行、出错指出行号
  src/store/schema_snapshots.rs 结构快照的存储：数据目录 schema_snapshots/ 下一份一个 JSON（格式名 + 版本 + 元数据 + Snapshot）
                           和 index.json；读时按版本迁移、缺字段用默认值；自动快照每个库留 20 份；导出 / 导入同一个格式
  src/commands/schema_snapshot.rs 保存 / 列表 / 改名 / 删除 / 导出 / 导入；自动快照（auto_before）；.sql 文件读成 Snapshot
                           （SQLite 内存库；PostgreSQL / MySQL 在执行用的连接上建 dbclient_tmp_ 临时库，最后总是删掉）
  src/datagen/             生成测试数据（不依赖 Tauri，集成测试 tests/datagen.rs 经 commands::datagen 调用；见下面「1.4.0：生成测试数据」）：
                           rng.rs 带种子的随机数和 Feistel 置换，words.rs 中英文词表，gen.rs 生成器（Gen → Compiled），checks.rs CHECK 解析，
                           plan.rs 读表结构并按列名 / 类型给建议，rows.rs 按批产生行，sql.rs / mongo.rs / redis.rs 三种写入
  src/store/datagen_prefs.rs 每个连接、每张表 / 集合 / Redis 库记住的生成设置（datagen.json；删连接时一起删）
  src/users/               用户和权限（不依赖 Tauri，集成测试 tests/users.rs 经 commands::users 的 *_in 调用；见下面「1.5.0：用户和权限」）：
                           mod.rs 共用的模型（Principal、ObjectCatalog、Change、Plan）、实际权限的合并、密码遮盖（scrub_error），
                           pg.rs / mysql.rs / mongo.rs / redis.rs 各自读取用户、权限和生成语句
  src/commands/users.rs    users_open / list / catalog / columns / effective / plan / apply / drop_check / acl_save / dry_run / close；
                           每个打开的页面一条自己的连接（UserPages），关标签页时断开；执行的语句记进查询历史
  src/schedule/            定时任务（不依赖 Tauri 的部分；集成测试 tests/schedule.rs；见下面「1.6.0：定时任务」）：
                           time.rs 本地时区（libc localtime_r）和本地时间 → UTC（夏令时跳过 / 重复），cron.rs cron 解析，
                           plan.rs 时间设置、下一次 / 前 N 次、错过的次数、到点判断，files.rs 文件名模板和保留规则，
                           model.rs 任务、运行记录和存储（schedules.json + schedules/<id>.json），run.rs 执行一次，
                           engine.rs 调度器（一个 tokio 任务，睡到下一个到点时间）
  src/commands/schedule.rs schedule_list / detail / save / delete / set_enabled / run_now / cancel / running / missed /
                           answer_missed / preview / name_preview / script / reconfirm；AppHost 把调度器接到 Tauri（事件、通知）
  src/data_diff/           数据对比和同步（不依赖 Tauri，集成测试 tests/data_diff.rs 经 commands::data_diff 调用；见下面「数据对比和同步」）
    plan.rs                哪些表能比（键：主键或非空唯一键，两边要一样）、比哪些列（共同列，去掉生成列和忽略的列）、按键排序的 SELECT
    value.rs               每列的类别（Cat）、值的规范形式（Canon）、键的顺序（KeyMode，和 ORDER BY 一致）、写回去的 SQL 字面量
    json.rs                JSON 的规范形式（键排序、数字按值）
    merge.rs               两边按键有序，一遍归并：只在源 / 只在目标 / 不同，计数和进度
    store.rs               有差异的行写进临时 SQLite 文件（每次对比一个，关闭或下次启动时删除）；分页、勾选（按行 / 按类 / 整表）
    script.rs              同步语句：按外键排序（Tarjan 找环，环内按 NOT NULL 外键排）、分批的 INSERT / 只写变了的列的 UPDATE / DELETE、
                           环的处理、identity 和序列、MySQL ON UPDATE 列
    run.rs                 在活连接上对比（流式读、批量写进 store）和执行同步（一个事务、分批、取消、出错的那一行）
  src/server_status/       服务器状态（不依赖 Tauri，集成测试 tests/server_status.rs 经 commands::server_status 调用；见下面「服务器状态」）
    mod.rs                 Snapshot（指标、累计值、会话、锁等待、慢日志、提示）、Sizes、OwnConnections（本应用的连接按服务器 id 标出来）、
                           snapshot / sizes / kill 按库分派；没权限时的提示（Notice，写明要什么权限）
    pg.rs / mysql.rs / mongo.rs / redis.rs / sqlite.rs  各库的查询和解析；sqlite.rs 另有完整性检查、ANALYZE、VACUUM
  src/commands/server_status.rs  status_open / _snapshot / _sizes / _kill / _sqlite / _close；Monitors 是打开着的状态页的连接
  src/store/diff_prefs.rs  按源 → 目标记住的选项和上次的一对：结构对比是数据目录里的 schema_diff.json，数据对比是 data_diff.json，各最多 100 对
  src/explain/             执行计划（不依赖 Tauri，集成测试 tests/explain.rs 直接调用；见下面「执行计划」）
    mod.rs                 Plan：统一的节点树（估算 / 实际的行数、时间、循环、缓冲、过滤、索引）、摘要（总耗时、读了多少行、用到的表和索引）
    pg.rs                  PostgreSQL EXPLAIN (FORMAT JSON)：CTE、InitPlan / SubPlan、并行 worker、Append 和分区、未执行的节点
    mysql.rs               MySQL：FORMAT=JSON v1（估算）、EXPLAIN ANALYZE FORMAT=JSON v2（8.3+）、TREE 文本（8.0.18–8.2）、老服务器的表格
    sqlite.rs              SQLite EXPLAIN QUERY PLAN 的 id / parent → 树（字节码只在原始视图里）
    mongo.rs               MongoDB explain：find / aggregate，经典阶段树、SBE（按 planNodeId 对回查询计划）、带 $lookup 的管道
    issues.rs              问题检测：大表全表扫描、估算偏差 10 倍以上、排序 / 哈希落盘、循环很多次、过滤掉大部分行、Mongo 读的远多于返回的；索引建议
    predicate.rs           只够给索引建议用的 SQL 阅读：条件里哪些列和常量比较（等值在前、范围在后）、WHERE、表别名
    statement.rs           语句是什么：会不会改数据、数据库能不能 EXPLAIN、发出去的 EXPLAIN 文本、PostgreSQL 出错位置换算回原语句
    run.rs                 在标签页自己的会话上取计划：事务 / 保存点、回滚、MyISAM 拒绝、时间限制、补表的行数和索引
    fixtures/              各库真实的计划输出，给单元测试用
  src/er/                  ER 图的模型（不依赖 Tauri，集成测试 tests/er.rs 经 commands::er::er_model_in 调用；见下面「ER 图」）
    model.rs               ErModel：表（列、PK / FK / UQ 标记、注释、是否在范围外）、关系（列对、一对一 / 一对多、可选 / 必须、ON DELETE / UPDATE、是否推断）
    read.rs                几条目录查询读整个库 / schema（不是每张表一条，300 张表和 3 张差不多快）；外键指到范围外的表一起带上，标 external
    relations.rs           外键 → 关系：引用列自己唯一（主键或唯一约束在它们里面）是一对一，有可为空的列是可选
    infer.rs               按列名推断没声明的关系（`<名>_id` → 表名单复数、前缀、parent_id 自引用；类型要同类；目标是主键或唯一的 id）
    links.rs               表和表之间的连接（1.0.0）：声明的外键 + 没被外键盖住的虚拟关系 → Link（列对、是否虚拟、备注）；
                           给 SQL 编辑器的 JOIN 补全和表格的“跳到关联行”用（命令 er_links，见下面「1.0.0：启动、按需加载、关联行、格式化」）
  src/macos.rs             接管 NSApplication 的 applicationShouldTerminate（程序坞退出、注销、关机）：有未提交事务或没保存的改动时先取消、交给前端问
  src/connect.rs           打开连接的公共入口：凭据 → SSH 隧道（需要时）→ 驱动 connect；分步“测试连接”（TestReport）
  src/tls.rs               rustls（只用 ring）：sslmode → 校验方式，CA / 客户端证书 / 加密私钥，证书错误翻译成人话
  src/ssh/                 SSH 隧道（russh，不调用系统 ssh）
    client.rs              多跳会话（每跳是上一跳 direct-tcpip 通道上的完整 SSH 会话）、认证、主机密钥校验
    tunnel.rs              TunnelManager：每个连接一个会话 + 127.0.0.1 随机端口，保活、睡眠唤醒检测、退避重连、状态事件
    known_hosts.rs         读 ~/.ssh/known_hosts（只读，支持 hashed、[host]:port、通配、@revoked）+ 应用自己的 known_hosts
    config.rs              只读解析 ~/.ssh/config：Host 别名、Include、ProxyJump、IdentityFile、IdentityAgent
    agent.rs               找 ssh-agent：IdentityAgent → SSH_AUTH_SOCK → launchctl getenv（Finder 启动时）
  src/commands/            Tauri 命令（前端 src/lib/api.ts 一一对应）；query.rs 里有 execute / tx_end / tx_status，
                           library.rs 是历史、收藏、设置、已信任的主机、有未提交事务 / 没保存的改动时退出；
                           edit.rs 是表格编辑的 table_meta / table_preview / table_save / table_cell_hex；
                           transfer.rs 是导入导出的任务（开始、停止、回答、预览、复制为、在 Finder 中显示）；
                           design.rs 是表结构设计（读取、目录、DDL 预览、预检、保存、侧栏的表操作）；
                           connfile.rs 是连接的导出和导入（conn_export、conn_import_open / apply / cancel、缺的文件）；
                           explain.rs 是执行计划（explain / mongo_explain、保存原始文本）；
                           er.rs 是 ER 图（模型、表的 DDL、布局的读 / 存 / 重置、导出写文件）
  src/drivers/mod.rs       驱动 trait 与分层
  src/drivers/sqlite.rs    SQLite（rusqlite，bundled，spawn_blocking）
  src/drivers/postgres.rs  PostgreSQL（tokio-postgres，simple_query 文本值）
  src/drivers/pg_wire.rs   在协议编解码器下面旁听服务器消息：ReadyForQuery 的事务状态（I / T / E）和列类型 OID，一个字节都不改
  src/drivers/mysql.rs     MySQL（mysql_async，文本协议；每条连接一个任务持有 Conn）
  src/drivers/document.rs  文档型的请求 / 结果类型（FindRequest、DocPage、DocResult）
  src/drivers/keyvalue.rs  键值型的请求 / 结果类型（KvBytes、ScanRequest、ReadRequest、WriteOp、Resp）
  src/drivers/mongodb/     MongoDB（官方 mongodb crate，只开 rustls + dns-resolver）
    mod.rs                 连接、集合页的 find / count / 增删改、执行 shell 语句、取消；结果能不能编辑（DocResult.source / read_only）
    shell.rs               mongo shell 语法的小解析器：语句、链式调用、构造函数 → BSON
    edit.rs                文档编辑：待保存的改动 → updateOne / insertOne / deleteOne（$set / $unset 只含改过的字段，
                           条件带原值）、逐条执行、冲突检测、按 _id 重读；shell 写法的打印；结果能不能编辑的规则
  src/drivers/redis/       Redis（redis crate，tokio；TLS 用 tls.rs 自己握手后交给 MultiplexedConnection）
    mod.rs                 KeyValueConnection 的实现：树、key 页、编辑、控制台；按拓扑把命令交给下面三种之一
    node.rs                连一个节点（直连 / TLS / 经 SSH 隧道的 direct-tcpip 通道）
    cluster.rs             集群：CLUSTER SLOTS、CRC16 槽位、每节点一条连接、MOVED / ASK / TRYAGAIN / CLUSTERDOWN、
                           合并 SCAN、跨槽提示、节点列表
    sentinel.rs            哨兵：找主节点、ROLE 确认、出错时重连、后台每 2 秒检查一次、切换通知（Tauri 事件 redis://failover）
    dump.rs                key 的导出 / 导入记录：JSON（按类型）和 DUMP / RESTORE 两种
  src/transfer/redis.rs    key 导出导入的任务：.jsonl 文件头和记录、SCAN 分批、进度、停止、跳过 / 覆盖
  tests/                   集成测试（sample.sqlite；PostgreSQL 需 TEST_PG_URL，MySQL 需 TEST_MYSQL_URL，
                           Redis 需 TEST_REDIS_URL（redis_cluster.rs 另需 TEST_REDIS_CLUSTER / TEST_REDIS_CLUSTER_OWN / TEST_REDIS_SENTINEL；带搜索、JSON、时间序列模块的 TEST_REDIS_MODULES_URL 给 agent.rs 用），MongoDB 需 TEST_MONGO_URL；ssh_tls.rs 需 TEST_SSH / TEST_SSH_JUMP / TEST_TLS（1.2.0 起含经隧道的 Redis 集群和哨兵：redis-cluster-ssh / redis-sentinel-ssh 两个服务只在 dbnet 上，节点报告 dbnet 地址，只有经 SSH 才连得上）；
                           transfer.rs 是导入导出，perf_transfer 默认忽略；design.rs 是表结构设计；
                           explain.rs 是执行计划，四种库各自由环境变量开启，SQLite 用副本；
                           er.rs 是 ER 图的模型，er_perf_pg_300_tables 默认忽略；
                           schema_diff.rs 是结构对比和同步（SQLite 总是跑，PostgreSQL 要 TEST_PG_URL，MySQL 要 TEST_MYSQL_ROOT_URL），perf_* 默认忽略；
                           data_diff.rs 是数据对比和同步（同上），perf_* 是 100 万行的对比，默认忽略；
                           conn_transfer.rs 是连接的导出 → 清空 → 导入 → 真的连上，各库由各自的环境变量开启；
                           server_status.rs 是服务器状态，SQLite 总是跑（用副本），其余各由环境变量开启，建的角色 / 用户 / 库跑完删掉；
                           mongo_edit.rs 是 MongoDB 文档编辑，要 TEST_MONGO_URL，库叫 dbclient_edit_<随机>，跑完删掉）
src/                       前端（React + TS + Vite + Tailwind + shadcn/ui）
  lib/api.ts, lib/types.ts IPC 封装与类型
  lib/sql.ts               语句切分（MySQL DELIMITER、PG $$ / BEGIN ATOMIC、SQLite 触发器）、光标所在语句；sql.test.ts 是 vitest 测试
  lib/sqlJoin.ts           JOIN 补全（1.0.0）：轻量分词找出 FROM / JOIN 里已有的表和别名、光标在 JOIN 后还是 ON 后，按 Link 给出“表 别名 ON 条件”；sqlJoin.test.ts
  lib/format.ts            格式化 SQL（1.0.0）：按 lib/sql.ts 切成语句逐条交给 sql-formatter，带 BEGIN … END / $$ 的和解析失败的原样留着；按需加载；format.test.ts
  lib/fkJump.ts            跳到关联行（1.0.0）：一张表的 Link → 每列往外 / 往里的目标、筛选条件（复合键用 AND，NULL 不能跳）、带箭头的列；1.1.0 起 resultFollow 给查询结果用（只认 certain 的来源）；fkJump.test.ts
  lib/sqlTokens.ts         SQL 分词（1.1.0）：按方言认字符串、注释、引号标识符、$$ 体、占位符、MySQL @变量；JOIN 补全、CTE 补全、危险语句、占位符共用
  lib/sqlDanger.ts         危险语句（1.1.0）：没有 WHERE / 恒为真的 UPDATE、DELETE，TRUNCATE，DROP TABLE / DATABASE / SCHEMA；sqlDanger.test.ts
  lib/sqlParams.ts         参数占位符（1.1.0）：找 :name / ? / $1，按驱动改写成 $n 或 ?，值的检查，每个连接记住上次的值；sqlParams.test.ts
  lib/sqlScope.ts          CTE 和子查询的列补全（1.1.0）：WITH 列表、FROM (…) s、SELECT * 展开、任意层嵌套；sqlScope.test.ts
  lib/resultDiff.ts        结果对比（1.1.0）：按配对列或整行（多重集）对比两个结果，值的规范化同数据对比，分片让出主线程；resultDiff.test.ts
  components/run/          执行前的检查（1.1.0，按需加载）：runCheck.ts（占位符 → 危险语句确认）、ParamsDialog.tsx
  components/compare/      结果对比对话框（1.1.0，按需加载）
  components/grid/DiffGrid.tsx  差异行的表格（数据对比和结果对比共用）
  lib/trace.ts             前端的 traceMark：没开 DB_CLIENT_TRACE 时只问一次后端就不再做事；页面加载各阶段和滚动帧率的探针
  lib/library.ts           把历史 / 收藏里的语句插入、执行、在新标签页打开
  lib/historyBus.ts        执行完通知历史面板刷新
  lib/mongo.ts             shell 语句切分、光标所在语句、补全（集合名 / 方法 / $ 操作符）
  lib/docEdit.ts           文档编辑的纯函数：按 _id 记的改动（改字段 / 删字段 / 整条替换 / 新增 / 删除）、→ DocChange、
                           保存后合并、BSON 类型的判断和按类型解析输入；docEdit.test.ts
  stores/docEdits.ts       文档编辑的状态（每个集合页 / 每个查询结果一份）：撤销重做、预览、风险和生产确认、保存、冲突后刷新 / 强制覆盖；
                           和 tabs 之间用 docEditHooks 连起来（⌘S、⌘Z、关标签页时的“未保存”），本身按需加载
  lib/ejson.ts             relaxed Extended JSON → 表格列、单元格文本、shell 写法的显示
  lib/redis.ts             key 分组、类型标签、字节 ⇄ 文本 / 十六进制
  lib/commands.ts          快捷键 / 菜单 / 命令面板共用的命令
  lib/transfer.ts          导入导出的请求类型、默认文件名、按扩展名认格式；transfer.test.ts
  lib/design.ts            表结构设计的前端部分：TableDesign 类型、各方言能做什么、对草稿的编辑（删列连带删引用、主键、移动列）、比较；design.test.ts
  lib/designable.ts        哪些连接有表结构设计（MySQL / PostgreSQL / SQLite），单独一个文件，主包不带设计器的其余代码
  lib/explain.ts           执行计划的前端部分：Plan 类型、行数缩写、估算偏差、热度、可见行（折叠）、问题按节点分组、两个计划的比较；explain.test.ts
  lib/er.ts                ER 图的前端部分：类型、显示哪些表和列（模式、孤立的表、中心表的层数、推断开关）、方框尺寸、类型缩写、Mermaid；er.test.ts
  lib/erLayout.ts          ER 图的自动布局（分层和往邻居挪、长边的占位点、数交叉的中位数排序和相邻交换、按 schema 分组、打包）；只被 ER 标签页用到；
                           erRoute.test.ts 里量 50 / 200 张表的交叉数和排版时间
  lib/erRoute.ts           ER 图的正交绕线：选边、同侧端口错开、稀疏网格上的 A*、并排线段分开、拖动时增量重走（Router）；erRoute.test.ts
  lib/connfile.ts          连接导出 / 导入对话框的纯逻辑：口令检查、按环境分组勾选、默认文件名、冲突的默认选择、计数、结果文字；connfile.test.ts
  lib/tableEdit.ts         表格编辑的前端部分：改动记录（按行键）、撤销 / 重做、值检查、改动 → Change、TSV 解析和生成；tableEdit.test.ts
  stores/                  Zustand：connections（配置+树）、tabs（标签页+会话+事务状态）、favorites、ui
  components/              sidebar、tabs、editor（CodeMirror 6）、grid（Glide Data Grid）…
  components/library/      右侧的查询历史 / 收藏面板、收藏对话框
  components/settings/     设置（⌘,）：查询历史、已信任的主机
  components/tabs/TxChoiceDialog.tsx  有未提交事务时的“提交 / 回滚 / 取消”
  components/tabs/TableTabView.tsx    数据标签页：工具栏（提交方式、新增行、撤销、N 处改动、预览、放弃、保存）、筛选、分页、只读 / 保存失败横幅
  components/tabs/UnsavedDialog.tsx   有没保存的改动时的“保存 / 放弃 / 取消”；SqlPreviewDialog.tsx 预览 SQL 和生产确认；TxControls.tsx 提交方式和提交 / 回滚按钮
  components/grid/EditGrid.tsx        可编辑的表格（Glide Data Grid），数据标签页和查询结果共用：改动的颜色、右键菜单、复制粘贴、行命令；
                                      TableGrid.tsx / QueryResultGrid.tsx 把各自的数据变成 EditModel；cellEditors.tsx 各类型的编辑器和大编辑框
  components/grid/fields.ts           App.tsx（主包）判断快捷键时要知道的表格编辑框标记，单独一个小文件，主包不用带上表格
  lib/resultEdit.ts        查询结果编辑的前端部分：ResultEditInfo → EditModel（每行的键、重复的键）、改动 → 每张表一组 SaveGroup、保存后把重读的行放回去；resultEdit.test.ts
  components/transfer/     导出对话框、导入向导、转储、执行 SQL 文件、“复制为”子菜单；TransferHost 按需加载这些对话框（不进主包），
                           TransferPanel 是右下角的任务面板（进度、停止、出错时的提问、完成摘要）；stores/transfers.ts 记任务
  components/design/       表结构设计标签页（DesignTabView：列 / 索引 / 外键 / 约束 / 选项 / DDL 预览）、对话框（预检、确认、执行结果、DDL）、
                           小部件（可输入的下拉框、选列）；都按需加载，不进主包。stores/design.ts 是每个设计标签页的草稿、撤销、DDL 预览和保存，
                           stores/tableOps.ts 是侧栏的表操作（也按需加载）
  components/explain/      执行计划面板（PlanPanel：摘要、树 / 图 / 原始、节点详情、问题、对比），PlanTree 虚拟化的树，
                           PlanGraph 图（再单独按需加载），run.ts 取计划、确认、停止；都按需加载，不进主包。
                           components/tabs/ExplainButton.tsx 是工具栏上的按钮（估算 / 实际执行、时间限制），在主包里
  components/er/           ER 图标签页（ErTabView：读模型和布局、平移缩放、拖动、选中、搜索、小地图、右键菜单、工具栏），
                           ErScene 画方框、连线、乌鸦脚、schema 框，erExport 导出 PNG / SVG / Mermaid；都按需加载，不进主包
  components/schemaDiff/   结构对比标签页；shared.tsx 是和数据对比共用的源 / 目标选择、提示条；DiffSidePicker.tsx 是一边的选择
                           （在线库 / 快照 / .sql 文件和执行用的连接）；SnapshotsTabView.tsx 快照列表、SaveSnapshotDialog.tsx 保存快照，都按需加载
  lib/dataDiff.ts          数据对比的前端部分：类型、invoke 封装、表的选择和记住的选项、差异行 → 表格行、计数；dataDiff.test.ts
  components/dataDiff/     数据对比标签页（DataDiffTabView：选表和选项、进度、总览、一张表的差异行、脚本、执行结果），按需加载
  lib/serverStatus.ts      服务器状态的前端部分：类型、invoke 封装、记住的选项、速率、筛选排序、锁链、结束前的提示；serverStatus.test.ts
  components/status/       服务器状态标签页（ServerStatusTabView：指标、会话 / 锁等待 / 慢日志 / 大小、会话详情、SQLite 维护），按需加载
  components/mongo/        集合页、文档编辑框、查询标签页
    edit/                  按需加载的编辑部分：DocEditGrid（Glide 表格，一个顶层字段一列）、CellEditor（类型 + 值，嵌套的转 JSON）、
                           EditableDocs（工具栏、JSON 卡片、保存失败的提示条）
  components/grid/useGridTyping.tsx  在选中的单元格上直接打字（含中文输入法）：SQL 表格和文档表格共用
  components/redis/        key 查看 / 编辑、新建 key、控制台
  components/connection/   新建 / 编辑连接：ConnectionDialog（常规 / SSH / SSL / 高级，找不到的文件在顶部提示）、SshTab、SslTab、
                           HostKeyDialog（未知主机确认、密钥不一致警告）、TestReportView（分步测试结果）；
                           ConnTransfer.tsx 是导出连接、导入连接（口令、预览和冲突、结果）两个对话框，按需加载
examples/                  sample.sqlite 及生成脚本；postgres/、mysql/ 是 docker-compose 的初始化 SQL；
                           mongodb/01-sample.js 是初始化脚本，redis/seed.sh 由 redis-seed 服务跑一次
scripts/tauri.sh           `npm run tauri` 的入口：打包时选签名身份（Apple Development 证书 / 临时签名）
scripts/release.sh         `npm run release`：aarch64 的 .app → dmg（hdiutil，不经 Finder），dmg/ 里是放进 dmg 的说明文字
scripts/gen-test-secrets.sh  SSH / TLS 测试环境的一次性密钥和证书 → docker/secrets/（git 忽略）
scripts/third-party-notices.mjs  生成 THIRD-PARTY-NOTICES.txt：第三方许可说明，程序里的「开源组件」（2.0.0）
docker-compose.ssh-tls.yml 叠加在 docker-compose.yml 上：四个库开 TLS，跳板机 + 内网 SSH 服务器；docker/ssh、docker/postgres 是它的文件
```

## 驱动分层

```
Driver（工厂）── connect() ──► AnyConnection
                                 ├─ Relational(Arc<dyn RelationalConnection>)  SQLite / PostgreSQL / MySQL
                                 ├─ Document(Arc<dyn DocumentConnection>)      MongoDB
                                 └─ KeyValue(Arc<dyn KeyValueConnection>)      Redis

DatabaseConnection（公共）：server_version / ping / list_databases / close
RelationalConnection : DatabaseConnection
    list_schemas / list_tables / list_columns / completion_schema
    fetch_page / count_rows / execute(sql, max_rows) → Vec<QueryResult> / fetch_more(max_rows) / cancel()
DocumentConnection : DatabaseConnection
    list_collections / find / count / insert / replace / delete
    execute(shell 语句, max_docs) → DocResult / fetch_more(max_docs) / cancel()
KeyValueConnection : DatabaseConnection
    databases / scan / key_info / read（按类型分页）/ write
    check_command（危险 / 写命令判断）/ command（控制台，返回 RESP）/ cancel()
```

- 一个连接对象 = 一条物理连接。`state.rs` 为每个保存的连接开一条**元数据连接**（PostgreSQL 按数据库各一条），只给左侧树、补全、命令面板用；每个标签页打开时再开一条**独占会话**，查询、游标和事务互不影响。会话带上标签页选的数据库：PostgreSQL 连到那个库，MySQL 把它设为默认库（未限定的表名在这里找）。会话出现连接级错误（服务器断开等）时会被关闭，标签页下一次请求自动重开。可以安全重复的读取（树、补全、表数据分页、行数）在“已经打开的连接”上遇到连接级错误时，会换一条新连接自动重试一次，所以数据库重启后刷新不会先报一次错；用户执行的语句从不自动重试。
- `execute` 返回每个结果集一项（MySQL `CALL` 可能返回多个；PostgreSQL 一串语句一条一项）；前端把选中的多条语句的结果也合在一起，用子标签显示。只有最后一项可以“加载更多”。
- `cancel` 不经过连接本身的锁：PostgreSQL 用 cancel token，MySQL 另开一条短连接发 `KILL QUERY <线程 id>`，SQLite 用 `InterruptHandle`。只有语句正在执行（或正在读行）时才发，避免误杀下一条。
- **同一个会话上，会发事务控制语句的请求一件做完才做下一件**（2.0.0，`SessionInfo::take_turn`）。驱动的锁只管一条语句，两件事在同一个会话上会在语句之间穿插：一件的 `SAVEPOINT` / `BEGIN` … `ROLLBACK` 撤掉另一件夹在中间的语句，另一件的 `COMMIT` 把这一件要回滚的改动提交掉。界面上有几处能在一件事没完时再发一件（AI 接受后的估算、危险语句确认框后面还在数行的备份计划、保存前的预览、保存时看执行计划、表格保存时筛选、排序和刷新），所以这件事放在后端管：
  - 从头到尾拿着会话的 `turn`（tokio 的 `Mutex`，先来先做）：`execute_inner`（执行语句和它前后的备份）、`save_groups_with`（表格和查询结果的保存）、`explain_in`（执行计划）、`tx_end_in`（提交 / 回滚）、`backup_plan_in` 和 `backup_plan_rows_in`（算要备份哪些行；PostgreSQL 在保存点或只读事务里数外键连带的行）、表结构设计器的 `apply_with`。`before = tx_status()` 拿到 turn 以后才取。
  - 读也等这个 turn，只是等（`SessionInfo::wait_turn`）：`fetch_page`、`fetch_more`、`count_rows`、`table_meta`、`table_preview`、`table_cell_hex`，表结构设计器的 `design_load`、`design_catalog`、`design_ref_columns`、`design_plan`、`design_precheck`、`design_ddl`。夹在别的请求中间的读会落进那件事的事务：PostgreSQL 上读出错（筛选写错、除以零、语句超时）整个事务就失败了，最后的 COMMIT 被服务器换成回滚。读不看“停止”，不回“已停止”，排在前面的那件被停止以后照样读；读自己正在跑、卡在锁上时，按“停止”一直取消到它放弃（`until_stopped`）。
  - 不拿：正在做事时也得马上过去的 `cancel`、`close_session`、`tx_status`、`page_started`，要不然“停止”和关标签页得排在正在做的事后面。`result_edit_info`、`result_preview`、`result_cell_hex` 走元数据连接或缓存，不碰标签页的会话。MongoDB、Redis 的请求不走这里。
  - 顺序：`take_turn` 先记下 `stops`，再 `stop_landed`（拿一下 stopping 就放，等还在路上的取消落地），然后等 turn；拿着 stopping 时（`hold_stop`、`stop_with`）从不等 turn。拿 turn 的命令和读互相不调用：它们自己要读什么直接调驱动，不会自己等自己。
  - 排队时按了“停止”，这件事不做：`stop_with` 一进来就给 `stops` 加一，不等前一件放开 `hold_stop`，然后才拿 stopping、记下停止、发取消；`take_turn` 拿到 turn 后看 `stops` 变了没有，变了就返回“已停止”和当时的事务状态（取消给了排在前面的那件）。前一件拿着 `hold_stop` 时（比如正在 COMMIT）也一样：那件照样做完，排着的这件不做。后面再发的照常做。
  - 备份计划卡在别的会话的锁上（`ALTER TABLE`、`TRUNCATE`、`LOCK TABLE`）时也能停：计划包在 `until_stopped` 里，按“停止”一直取消到它放弃，两条语句（两张表）之间看到停止就不再往下算，回“已停止”。PostgreSQL 在用户开着的事务里先开一个保存点，停止或计划里的查询出错以后退回去，事务和原来一样。
  - 提交以前看一眼：表格保存的 RELEASE / COMMIT、带备份的语句自己开的事务的 COMMIT、设计器的 COMMIT 以前，服务器说事务已经失败的，按失败处理：撤回、报错，不说已保存（PostgreSQL 在失败的事务上收到 COMMIT 不报错，回的是 ROLLBACK）。PostgreSQL 驱动在扩展协议的请求出错以后，等读到服务器随后的 `ReadyForQuery` 才返回（发一条空查询），所以紧接着取的 `tx_status` 是最新的。有一处例外：带参数的语句结果没读完、后来接着加载更多（`fetch_more` 读到 `read_rows`）时出的错，不发空查询，事务状态可能晚一步才变；隔着人手点“加载更多”的时间，界面上碰不到。
  - PostgreSQL 驱动在没开事务时先 `prepare` 一下拿列类型。`prepare` 被取消（“停止”、语句超时）或等锁超时，就按这个错返回，不再发语句本身：别的会话拿着表锁时 `prepare` 就在等锁，以前取消落在它上面、错被吞掉，同一条语句接着发出去，锁一放照样执行。
  - 前端也挡一层：
    - 保存没做完时不开始看执行计划（`components/explain/run.ts` 的 `busy`，两个确认框关上后各再看一次），AI 接受后的估算在标签页正忙（包括正在保存）时不做。
    - 表格标签页正在保存时不读表：不翻页、不排序、不筛选、不刷新、不改每页行数（`stores/tabs.ts`，筛选框、列头、翻页按钮也禁用）；导入、生成测试数据以后的刷新等保存完再做（`reloadAfterChange`）。
    - 关标签页、关窗口、退出、断开连接时问未保存改动的弹框开着，保存做完了：数目跟着变；都保存了，弹框自己关掉，接着做原来的事；保存失败就留着。点“保存”时那个标签页还在保存，就等它做完再看还剩什么。
- 值的约定（`value.rs`）：非 NULL 标量一律字符串（BIGINT / NUMERIC 不丢精度）；NULL 是 `null`，和 `""` 区分；BLOB 是 `{ blob: { len, hex } }`（前 32 字节十六进制）。
- `execute` 默认最多取 1000 行，`has_more` 表示还有；`fetch_more` 接着读：
  - PostgreSQL：保留未读完的结果流，tokio-postgres 有背压，服务器会等待；换语句时先读完或取消。
  - SQLite：不在两次调用之间占着语句（会锁住其他标签页的写），而是记住只读语句，下次重新执行并跳过已返回的行。
  - MySQL：mysql_async 的结果流借用连接，所以每条连接由一个任务独占 `Conn`，命令通过 channel 发过去；结果没读完时这个任务一边持有结果流一边等“加载更多”。收到别的请求、10 分钟没人加载更多、或关闭连接时丢弃剩余结果：150 ms 读不完就先 `KILL QUERY`。会话把 `net_write_timeout` 调到比 10 分钟稍长，免得服务器先断开。
- 错误带 SQLSTATE / 位置，前端据此显示“第 N 行第 M 列”并在编辑器里标红。

### MongoDB

- 文档以 relaxed Extended JSON 字符串传给前端（`DocPage.docs` / `DocResult.docs`），Int64 例外，一律保留 `{"$numberLong": "…"}`，超过 2^53 也不丢精度。前端 `lib/ejson.ts` 解析后按 shell 的写法显示；编辑时把 Extended JSON 原样写回，类型不变。
- 集合页的筛选 / 排序 / 投影和查询标签页都经过 `shell.rs`：不加引号的键、单引号、`ObjectId()`、`ISODate()`、`NumberLong()`、`NumberDecimal()`、`UUID()` 等都转成 BSON。查询标签页一次执行一条语句（前端按光标切出来），`find` / `aggregate` 的游标留在连接里供“加载更多”。
- 每个请求带一个随机 `comment`。`cancel` 先唤醒等待中的请求（立即返回“执行被手动停止”），再用 `$currentOp` 按 comment 找到服务器上的操作并 `killOp`。写入（insert / update / replace / delete / createIndex，和 `runCommand` 里的这些命令）从 1.18.0 起也带 `comment`，以前停不住：答复了“被停止”，服务器上还在改。写入被停止时不马上返回，反复 `killOp`、等服务器上真的结束，最多 4 秒；还没结束就报 `NOT_STOPPED`，写明服务器上可能还在继续改。写入命令的 `comment` 是 MongoDB 4.4 才有的（4.2 报 40415）；`mongodb` 库本来就不连 4.4 以前的服务器，所以不用分版本。`runCommand` 里打标记的是 `WRITE_COMMANDS` 这几个，`bulkWrite`、`mapReduce` 也在里面；主人自己写了 `comment` 的不动，那一条就停不住。
- **服务器不认识 `comment` 时，写入照样能做**（1.18.0，`MongoConnection::marked`）。只说 MongoDB 协议的服务不一定认得这个字段，1.17.0 没有给写入加过，所以不能因为它写不了。服务器在读命令的时候就答复不认识 `comment` 这个字段（`refuses_comment`：是命令错误，点名的是这个字段或者 `<命令>.comment`，并且说的是不认识、不支持），什么都还没有做，才去掉它再发一次，这条连接以后也不再加。别的错误一律不重发。做到一半才报的错会引用主人的数据，正好凑齐 `comment`、`unknown`、`field` 几个词时很像不认识这个字段：错误码 11000 和带 `:: caused by ::` 的都不算。MongoDB 4.4 的聚合做到一半报错时两样都没有（`Failed to parse number '…'`，241；5.0 到 8 都有），而带 `$merge`、`$out` 的聚合和 `mapReduce` 是整条报错、却已经做了一部分的命令，所以这几条再问一次（`reading_only`）：同样的命令带上 `comment`，最多读一份文档，问的是一个随机名字、不存在的集合（`__dbc_comment_…`）。不问原来的集合：源头是视图时，问一次也要过视图的管道，4.4 上第一份文档照样报出那几个词，于是被当成不认识 `comment`，整条又发一遍，`$merge` 做了两遍。`runCommand` 里的 `findAndModify` 也这样问（2.0.0）：它找到的那份文档改不了时，4.4 照原样报错，引用文档的 `_id`、字段名和值，同样可能凑齐那几个词，前面又没有 `:: caused by ::`。问的是 `{findAndModify: <随机名字>, query: {_id: {$in: []}}, remove: true, comment}`：集合不存在，条件也对不上任何文档，什么都不会删（`tests/mongodb.rs` 的 `a_find_and_modify_that_failed_on_a_document_is_not_sent_again`，4.4、7、8 上试过）。不认识这个字段的服务器在读命令时就拒绝，还没去找集合，所以对不存在的集合也照样拒绝；认识的不拒绝（4.4、8 和 `picky` 上的 `aggregate`、`mapReduce` 都试过，`tests/mongodb.rs` 的 `the_question_is_about_a_collection_that_is_not_there`）。不拒绝就把原来的错误照实答复，标记也接着加。`insertMany` 会分成几条命令，第一份文档带着 `_id`，在主节点上查过它不在里面才重发。再发以前重新看有没有被叫停、AI 工具的写入还准不准做（`halt()`）。去掉以后停不住，答复照实说“可能还在继续改”。用这个驱动试过 FerretDB 1.24.0 和 2.7.0：两个都认 `comment`，写入一次就成；它们没有 `killOp`，所以同样停不住。测试：`tests/mongodb.rs`、`tests/agent.rs` 用一个会拒绝这个字段的转发（`tests/common/picky.rs`）。查询（`find`、`aggregate`）1.17.0 就带着，没有变。
- **分片集群上只有 readWrite 的账号停不住自己的写入**：它在 `$currentOp` 里看不到分片上的操作，答复是“可能还在继续改”。不要改成用 `localOps` 去找：那样前面的 mongos 马上说停了，后面的分片还在改完，会说假话。
- 普通请求 10 秒超时；树上的 `estimatedDocumentCount` 每个集合最多等 5 秒，超时就不显示数字。
- URI 里的密码在保存前拿出来放进密码存储，配置文件里只存去掉密码的 URI。

### Redis

- 树和 key 列表只用 `SCAN`，不用 `KEYS`。前端每批要 500 个，后端用 `COUNT max(要的个数, 100)` 循环扫，凑够或扫满 800 ms 就带着游标返回，“加载更多”接着扫；过滤框的内容就是 `MATCH` 模式。每个文件夹最多列 1000 个 key，多了提示用过滤缩小范围。
- `key_info` 用 `TYPE`、`TTL`、长度命令（`STRLEN` / `HLEN` / `LLEN` / …）、`MEMORY USAGE`、`OBJECT ENCODING`；后两个可能被 ACL 拒绝，各自单独发，失败就不显示。
- 大 key 从不整体读：hash / set 用 `HSCAN` / `SSCAN`，list / zset 按下标分页（`LRANGE` / `ZRANGE … WITHSCORES`），stream 用 `XRANGE` 按 ID 往后翻，每页 200 条；string 超过 512 KB 只用 `GETRANGE` 读前面一段，且不能编辑。
- key 和值都按字节传（`KvBytes`：合法 UTF-8 是文本，否则是十六进制）。
- 树和查看器的请求 30 秒超时；控制台的命令不设超时（`BLPOP 0` 会一直等），由“停止”结束：Redis 没有取消单条命令的办法，所以停止会丢掉这条连接，下一条命令重新连上。控制台回复最多展开 1 万个值。
- `check_command` 在发送前判断命令：`FLUSHALL`、`KEYS`、`CONFIG SET` 等危险命令要确认；生产环境的写命令要确认；`SUBSCRIBE`、`MONITOR`、`MULTI` 等会占住连接的命令直接拒绝。

#### 集群和哨兵（0.8.0）

- 拓扑在 `ConnectionConfig.redis`（`mode`：standalone / cluster / sentinel，`nodes`，`masterName`）；哨兵密码放在密码存储的 `<连接 id>#sentinel`。
- **集群路由自己写**，没用 `redis` crate 的 `cluster-async` 功能：那个功能自己建连接，接不上本应用的 TLS（自己用 rustls 握手、翻译证书错误）和 SSH 隧道（每个节点一条 direct-tcpip 通道），还会多带一些依赖。自己写的部分不大：`CLUSTER SLOTS` 建 16384 项的槽位表；每条命令按第一个 key 算槽位（认 `{hash tag}`）找到主节点；`SlotConn` 实现 `ConnectionLike`，所以树、key 页、编辑、导出导入的代码和单机完全一样。
- 重定向：`MOVED` → 重读槽位表（并发的调用只读一次）再发；`ASK` → 对那个节点先发 `ASKING`。管道遇到 ASK 时整个管道发到目标节点，每条命令前都加 `ASKING`（ASKING 只对紧跟的一条命令有效），回复取偶数位。`TRYAGAIN`（迁移中的多 key 命令）和 `CLUSTERDOWN` 等一会儿重试，最多几次。重读槽位表、读 `CLUSTER NODES` 时，每个主节点只等连接设置里的超时（2.0.0，`about_cluster`；以前按一次请求的 30 秒等，连得上却不答的还换新连接再等一次，一个卡住的主节点要等 60 秒），不答就不再换连接重问（`NO_ANSWER`），直接问下一个；连接时问种子节点也用这个超时。测试：`tests/redis_cluster.rs` 的 `reading_the_node_table_moves_on_from_a_master_that_doesnt_answer`（`TEST_REDIS_CLUSTER_NOPASS`）。
- **只连这个集群自己的节点**（2.0.0，`Cluster::member`）：连一个节点就要用这个连接的密码登录，而控制台的 `@主机:端口` 可能来自别人给的一段命令，`MOVED` / `ASK` 脚本也能报。所以这两种地址先在已知的节点里找（槽位表、种子、上一次 `CLUSTER NODES` 列出的，`known`），找不到就重读一次槽位表，再问一次 `CLUSTER NODES`（刚加进来、还没有 slot 的节点只在这里，slot 正往它那里搬时就会收到指向它的 `ASK`），还找不到就报错，什么都不连。读取、改动、导入、AI 工具的读写都一样。地址按 `node_key` 比（主机名不分大小写，IP 写法统一），名字和 IP 不互相换算，所以只报主机名的集群、TLS、SSH 隧道照常能用。测试：`tests/redis_cluster.rs` 的 `cluster_console_reaches_only_the_cluster_s_nodes`、`cluster_follows_moved_only_to_the_cluster_s_nodes`、`cluster_reads_and_imports_follow_moved_only_to_the_cluster_s_nodes`、`cluster_reaches_a_node_that_just_joined`；不是节点的地址上放一个记下谁来过的假服务器（`tests/common/stranger.rs`）。已知限制：集群和哨兵自己报出来的节点地址（槽位表、`CLUSTER NODES`、`SENTINEL REPLICAS`）照单全收，同一个节点换一种写法的地址当成不认识，也不做 NAT 那样的地址换算。
- **改动只发一次**（1.18.0，`Once`、`change_conn`）：控制台命令、批准的写入、表格里的修改、导入。断线时服务器可能已经做了，所以不再发，AI 工具听到“可能已经改了一部分”，主人看到断线的错误；读取照旧换一条连接再发一次。控制台命令算不算读取问服务器（`COMMAND INFO` 里有 `readonly`，也不是脚本），问不到就当成改动。
  - 闲着的时候连接可能早被服务器断开了，所以发之前先对**要发去的那个节点** `PING`（`awake`），断了在这时重连，重连不上就重新读槽位表找新的主节点；`MOVED`、`ASK` 换到的节点一样。新开的连接也问（2.0.0）：没有密码时连上以后什么都不发，节点连得上却不答话（卡住了，或者正忙着很慢的命令）时，改动会从新连接发出去，一直等到它忙完。PING 在连接设置的超时内没有答复，就丢掉这条连接，答复“这个节点没有答复，没有发出去”（`no_answer`）。`begun()` 的 PING 问的是第一个主节点，不算数。
  - **一次改动里每个节点只问一次**（2.0.0，`Once::heard`）：一次删很多 key 按 slot 分成很多条 `UNLINK`，以前每条都先 PING，远的集群上时间翻倍。“一次”是一次批量删除、控制台的一条命令；导入按每批、每个 key 算。节点答的话（PING 的，或者改动本身的答复）只在 1 秒内算数（`ANSWERED_LATELY`）：别的节点做得久，再轮到它时连接可能已经断了或者卡住了。集群回了 `MOVED`、`ASK`、`TRYAGAIN`、`CLUSTERDOWN`，或者原来的节点没了、改发给别的节点，所有节点都重新问；任何一条连接被丢掉以后（`forget` 给 `Cluster::lost` 加一），之前听到的都不算，因为那个节点可能已经换了新连接。控制台的每条命令照旧先问一次，多一个来回：两条命令之间连接可能已经闲了几个小时，而命令发出去以后就分不清到没到了。测试：`a_bulk_delete_asks_each_node_once`、`a_node_is_asked_again_after_a_redirect`、`a_node_is_asked_again_a_second_after_its_last_answer`；不答话的节点是 `a_change_for_a_node_that_doesnt_answer_ends_in_time`（要一个没有密码的集群，`TEST_REDIS_CLUSTER_NOPASS`）。
  - 每次发出去以前（换节点以后也是）再看一次 `halted`：主人在 PING 的时候暂停了，就不发，答复“没有执行”。
  - 集群自己拒绝的（`MOVED`、`ASK`、`TRYAGAIN`、`CLUSTERDOWN`）什么都没有做，才跟着换节点或者等一会儿。脚本可以用同样的名字报自己的错，那时它可能已经改了东西，所以要连后面的文字一起认（`from_cluster`）。`TRYAGAIN` 有两句：`Multiple keys …` 和 Redis 8.4 起的 `Slot is being trimmed`。
  - 不带 `MULTI` 的一串改动一条一条发：slot 在中间搬走时，前面做过的不再做，只有被拒绝的去新节点。带 `MULTI` 的有一条被拒绝，整个事务就没有做，去新节点重来；slot 正搬到一半、key 已经过去的（`ASK`），事务跟不过去，会报错，什么都没有改。
  - 导入先按节点成批发（`restore_steps`），一个 key 搬走时记下做到第几条，剩下的跟着 key 去新节点接着做（`restore_rest`）。接手的节点可能没有收到前一半（`CLUSTER FAILOVER TAKEOVER`、网络分成两半时强行换的主节点），所以跳过时先看 key 在不在，不在就从头做；覆盖时总是从头做，它的第一步就是删掉这个 key。
  - **写了一半的 key**（2.0.0，`Outcome::PartlyWritten`）：一个 key 要写好几条命令（大的 hash、list、stream，最后的 `PEXPIRE`），中间一条失败时，前后几条可能已经做了。再用 `EXISTS` 问一次 key 在不在（`mark_partly`，不看各条的答复：`PEXPIRE` 一个不在的 key 也只答 0），在、或者问不了，就算“可能只写了一部分”。导入结果里列出这些 key，提醒再导入时“已存在的 key”选“覆盖”：选“跳过”会把它们当成已经导入过。跟不过去的重定向让整个导入停下时，前面已经写过这个 key 的一部分，错误里就写出 key 的名字（`partly_written`）。单机、哨兵一样。导入和生成测试数据的总结里，写了一部分的单独说一句，“没有导入”“没写”只数真的没写的，不重复算（2.0.0）。备份恢复的结果（`TableDone.lost_keys`，最多列 100 个，`lost_key_count` 是总数）每个 key 记下名字（`key_name`：不是文字的显示成十六进制，太长的截短）、是没有恢复还是可能只写了一部分、服务器的答复，三样分开放；恢复完成的卡片这时不是绿色，列出这些 key，并说可以撤销这次恢复，或者解决原因以后再恢复一次。以前错误文字放在名字的位置，卡片也不显示。卡片同时列出恢复以后没能建回来的触发器、外键、全文搜索索引（`lost`），这些以前也只在恢复以前的预览里说；撤销的结果一样。恢复的结果只给界面，不存盘。测试：`tests/redis_cluster.rs` 的 `a_key_written_only_in_part_is_named`，`tests/datagen.rs` 的 `redis_keys_written_in_part_are_told_apart`，`tests/backup.rs` 的 `redis_keys_not_restored_or_written_in_part_are_named`（用一个只能写一部分 key、不能设过期时间的 ACL 账号真的恢复一次），`previewCard.render.test.tsx`，`dump.rs` 里的单元测试。
  - **覆盖时原来的 key 没了**（2.0.0，`Outcome::Lost`）：覆盖一个不是字符串的 key 是先 `DEL` 再分几条写（`deletes_first`；字符串是一条 `SET`，`DUMP` 格式是 `RESTORE … REPLACE`，都是一条命令，要么换掉要么原样不动）。`DEL` 答 1（原来确实在）、后面的写被拒绝（内存满、账号不能写这种类型），再问 `EXISTS` 答 0，这个 key 就是“原来的已经删掉，新的没写进去，现在库里没有”，和“没有写进去”分开说：以前一样说成“没有恢复”“没有导入”，读起来像原样没动。凭据缺一样就不这么说：`DEL` 答 0（本来就没有）还是没写进去；`EXISTS` 问不到（断线、账号不能问）照旧算“可能只写了一部分”。槽位搬走以后接着写（`restore_rest`）时带上前一个节点的 `DEL` 答了什么（`Restored::From` 的第二项）。写进去的命令、顺序、批次都没变，只多看 `DEL` 的答复。备份恢复和撤销的卡片给它单独一句（`LostKey.gone`），并写明原来的值在哪：恢复时在这次恢复之前自动做的那份“恢复之前”（`Outcome.before_created_ms`，列表里按时间找；撤销这次恢复也能放回去）；撤销时在它要撤销的那份“恢复之前”里（撤销自己又做了一份，同一秒时说“较早的那份”）。说到列表里哪一份时都写到秒（`formatTime(…, true)`）：连着导入两次、恢复断开以后再试一次，同一分钟会有两份同名的；列表里同一分钟、同一个名字的几行也写到秒（`secondsShown`），只有一份的照旧写到分钟。撤销失败以后那份还在列表里，从列表恢复、再撤销一次都能放回去（撤销的按钮不再出现，所以卡片只说从列表恢复）。没了的 key 另外数一个数（`TableDone.gone_key_count`，0 时不输出），恢复和撤销的卡片标题写“N 个 key 没能照备份放回去，其中 M 个现在库里没有了”，下一步那句也看这个数，不看列表。列表按“没了 → 可能只写了一部分 → 没写进去”排，同一种按来的先后（`lose_key` 插到同一种的最后）；只有 100 个，装满以后再来更要紧的，挤掉列表最后一个。这样前面 100 个没写进去的字符串（原来的值还在）占满列表时，后面没了的 hash 也排在最前面。导入和生成测试数据的总结里单独数、单独列（`KeyTally`），也按这个顺序说（`import_notes`、`key_notes`）。导入选“覆盖”时，之前自动做了一份整库的备份（设置开着，也没选不备份）：有 key 没了时总结带上这份备份（`Summary.before`，`BackupName`：时间、从哪来、哪个库），卡片照备份列表的叫法写出是哪一份，先解决原因再从列表恢复（`transfer.keysGoneBackup`）；没做这份备份的（设置关了、选了不备份、备份没做成但选了继续）不写。生成测试数据没有备份，没了的那句说原来的值也没有备份。以后改成 `MULTI` / `EXEC` 一次写完，就不会删了没写回去。测试：`dump.rs` 的 `an_overwrite_refused_after_its_delete_says_the_old_key_is_gone`、`a_key_deleted_before_its_slot_moved_is_said_to_be_gone`；`tests/redis_cluster.rs` 的 `an_overwrite_refused_after_the_delete_says_the_key_is_gone`（内存满时覆盖六种类型）、`an_account_that_may_delete_but_not_write_says_the_key_is_gone`、`an_import_counts_skipped_failed_and_gone_keys_apart`（单机、哨兵、集群各一遍，`TEST_REDIS_OWN_URL`、`TEST_REDIS_SENTINEL_OWN`、`TEST_REDIS_CLUSTER_OWN`）；`tests/backup.rs` 的 `redis_keys_deleted_and_not_written_again_are_said_to_be_gone`、`redis_keys_an_import_left_gone_name_the_backup_made_before_it`（照总结说的从列表恢复那份，值回来）；`tests/datagen.rs` 的 `redis_overwritten_keys_the_server_wont_write_again_are_said_to_be_gone`；`backup/restore.rs` 的 `keys_gone_after_a_full_list_of_keys_not_written_are_listed_and_counted`；`previewCard.render.test.tsx`（数比列表多时，中英各一遍）；`partlyWritten.render.test.tsx`（有备份、没备份）。
  - **写到一半连接断开**（1.18.0 就有，2.0.0 加了提示，写法没变）：一批 key 发出去以后连接断了（或者答复超时），这批里有的可能已经改了；覆盖、恢复时有的可能已经删掉、新的还没写进去。`restore_batch` 和集群的 `restore_keys` 给这种错误标上 `data.partBatch`（`part_batch`，带上是不是覆盖；服务器答的错误不标）。集群记着这批发没发出去（`Once::sent`、`told`），没发出去的记成没有执行，不标（发之前先 PING 那个节点，断了重连以后接着做）；单机、哨兵分不清这一批发没发出去，还没发出去就断开的也标，提示照样说“可能”。恢复、撤销、导入再带上刚做的那份备份（`data.before`），界面在错误后面说断的是连接（或者服务器没有响应）、这批可能怎样了、原来的值在列表里哪一份（`partBatchText`，服务器原话后面补上句号）；没做备份的导入不说后半句，生成测试数据说没有备份。恢复的那句还说：再试一次以后，那次的“撤销”只回到断开以后的样子，要回到恢复之前还是恢复说的那份；撤销的那句说的是撤销自己做的那份。前面已经写完的批次里没了、可能只写了一部分的 key 也带上（`data.earlier`，`dump::Earlier`：个数、前 5 个名字、第一个的服务器原话；导入和生成测试数据记在 `KeyTally.earlier`，恢复、撤销在 `redis_restore` 里记），界面照做完时那样说出来，再说恢复那份备份以后会怎样：没了的 key 和原来就有的 key 回到原来的样子，原来没有的 key 还留着、可能只写了一部分（备份里没有它们：恢复的“恢复之前”只记要改的 key，导入的那份是整库的，可是从列表恢复默认不删新的 key）；撤销写回的都是原来就有的 key，说它们都会回来（`partBatchText` 按 `of` 分开）；没有备份的说找不回来；前面没有这两种 key 时不多说。选“跳过”的导入和生成测试数据，后面说照原样再来一次不会补上写了一半的 key，要补完整得选“覆盖”（导入之前就有的也会被覆盖），和做完时总结里那句一样。哨兵重新连上主节点时，这种错误不再说“这次操作可能没有执行”（`reconnected`）。以后改成 `MULTI` / `EXEC` 一次写完，就不会写一半。测试：`dump.rs` 的 `a_batch_the_connection_dropped_in_says_it_may_be_done_in_part`，`drivers/redis/mod.rs` 的 `a_reconnect_in_a_batch_doesnt_say_the_operation_may_not_have_run`，`tests/backup.rs` 的 `redis_a_batch_the_connection_dropped_in_names_the_backup_with_the_old_values`（中间放一条看到 `HSET` 就断开的线，恢复、导入、生成测试数据各一次；生成测试数据再断在第 2 批；单机、哨兵、集群上第 1 批的 list 没了、第 2 批开头一个超过 `proto-max-bulk-len` 的值让服务器断开，导入有备份、没备份、恢复各一次），`dump.rs` 的 `keys_earlier_batches_left_gone_go_with_a_batch_the_connection_dropped_in`，`partlyWritten.render.test.tsx`，`backup.test.ts`，`backupTab.render.test.tsx`（同一分钟同名的写到秒）。
  - **最后删 key 时出错**（2.0.0 才有写回的结果，发出去的命令没变）：撤销先写回（`restore_with`），再删恢复新建的 key（`drop_made`）。删的时候出错（连接断开，或者服务器不让删），写回得到的结果里有没写进去的（`TableDone.lost_key_count`，不分哪种库）时，不再说“恢复改过的那些已经回到恢复之前的样子”，改说有几个没有写回去、前 5 个名字（没了的在前）、第一个的服务器原话（`not_written_back`），这句放在最后，错误带上被撤销的那份“恢复之前”（`data.notBack.from`），界面接着说原来的值在列表里哪一份，时间写到秒（`restoreErrorText`）。删的时候整个被拒绝（关系库一次删几张表）那条路说法一样（`kept_said`）。全都写回去了的照旧说原来那句。带“删掉新的 key”的 Redis 恢复，在最后删备份里没有的 key（`redis_restore` 最后那个循环）时出错，错误带上 `data.deleteNew`（哪个库、要删几个、删掉了几个、出错时正在删的那批几个；`cut`：连接断开、那批可能已经删掉，判断和 `part_batch` 一样，`dump::maybe_done`；还没开始恢复的库 `notYet`）、`data.before` 和 `data.earlier`（`Earlier::added`，不要求 `partBatch`），界面说这个库里备份中的 key 都写过了、删到哪了（说到出错时正在删的那批：连接断开的可能已经删掉；别的错误可能删掉了一部分，集群一个槽一条 `UNLINK`，前面的槽删掉以后后面的节点才答错）、原来的值在哪份（连接断开的照“写到一半”那句，说再试一次以后撤销会怎样）、前面没写进去的 key（`deleteNewText`）。测试：`tests/backup.rs` 的 `redis_undo_cut_while_deleting_what_the_restore_made_names_the_keys_not_written_back`、`redis_restore_cut_while_deleting_new_keys_says_how_far_it_got`（中间放一条看到 `UNLINK` 就断开的线，内存满时写回、写入的 hash 和 list 没了），`commands/backup.rs` 的 `an_undo_refused_after_keys_not_written_back_names_them`，`backup.test.ts`。
  - **备份列表里的名字**：没有 key 名的 Redis 备份（导入覆盖、AI 工具的写入）用库名代替“几张表”，比如“导入覆盖 db11 之前”（`sourceText`，只改显示，以前做的备份也这样显示）。
  - **导入和生成测试数据的总结**（2.0.0）：“跳过”只数本来就有、按设置没动的 key；没写进去的、可能只写了一部分的、原来的没了的各数各的（`Summary.failed`、`partly`、`lost`，0 时不输出），以前没写进去的也算在“跳过”里。各列前几个（导入 5 个，生成 10 个），列不完写“还有 N 个没有列出来”。服务器原话末尾有句号时，后面不再加我们的分隔号或句号（`Listed::text`、`stop_after`）。有这三种时卡片用黄色的提醒图标，一个都没写成时标题写“没有一个 key 导入成功”（英文把用时放在前面，“Finished in 2 s: no keys were imported”，不然读成“一秒内没有导入”）；只有跳过的照旧绿勾，和以前一模一样。英文按单复数（`keys` 标记，`transfer.keysCount`）。运行中的计数里，出错的写“出错”，不再写成“跳过”。测试：`partlyWritten.render.test.tsx`，`transfer/redis.rs`、`datagen/redis.rs` 里的单元测试（中英各一遍）。
  - `FLUSHDB`、`FLUSHALL` 先确认每个主节点都在，再一个一个清；清了几个以后才出错的，算“可能已经改了一部分”。前一个主节点清了超过 1 秒的，轮到下一个时再问一次，连接断了先重连。
  - 测试：`tests/redis_cluster.rs` 的 `cluster_changes_*`、`cluster_import_goes_on_where_a_slot_moved`、`cluster_flush_says_when_only_a_part_is_empty`（要一个没有别人用的集群，`TEST_REDIS_CLUSTER_OWN`），应用和每个节点之间放一条可以看、可以断的线（`tests/common/cluster.rs`）；批准的写入在 `tests/agent.rs` 的 `an_approved_write_on_a_redis_cluster_goes_out_once`。
- SCAN：每个主节点各自一个游标，前端看到的游标是 `地址=游标|地址=游标…`，扫完的节点去掉。每批要的个数平均分给还没扫完的节点，并发扫。
  - **游标出过这个程序**（窗口、AI 工具），回来时写的可能是任何地址，而连一个节点就要用这个连接的密码登录（1.18.0）。所以里面的每个地址都要是节点表里的主节点，不是就先重读一次节点表，还不是就在连接以前拒绝，请它从头扫。游标的数字部分只许数字（`scan_cursor`，`HSCAN`、`SSCAN` 也用），一个地址不许写两遍。
  - 连接被关过的，像别的读取一样重连再问（`ask_node`）。主从切换以后（连不上，或者查 key 的类型时有节点说 `MOVED`）重读节点表：从头扫的重扫一遍；带着游标的请人从头扫，因为游标只对原来那台有意义。
- 控制台：`COMMAND GETKEYS` 取 key（不认识的命令当作没有 key），多个 key 不在同一槽位时不发，直接返回写明每个 key 的槽位和节点的说明；`DBSIZE`、`KEYS`、`FLUSHDB`、`FLUSHALL` 发给每个主节点再合并；其余没有 key 的发给第一个主节点；`@主机:端口 命令` 发给指定节点，只限这个集群自己的节点（见上面「只连这个集群自己的节点」；只有主人能这样写，AI 工具的在 `guard::redis::command_name` 就拒绝了）。
  - 账号的 ACL 里没有 `COMMAND` 时问不出哪个是 key（`command_keys` 返回 `None`），命令照旧发给第一个主节点。key 正好在别的节点上、回的是 `MOVED` / `ASK` 时，换成一句说明（2.0.0，`DRIVERS_NO_COMMAND_KEYS_ELSEWHERE`）：这个账号没有 COMMAND 权限，找不到 key 在哪个节点，命令没有执行，给账号加上 `+command|getkeys` 就好。只回一句 `MOVED …` 的话，主人看不出是权限的缘故。测试：`an_account_without_command_is_told_why_the_key_was_not_found`。
- 命令名和子命令名里有控制字符的不执行（`hidden_in_name`，1.18.0；单机、哨兵一样）：Redis 按哈希找命令、用 `strcasecmp` 比名字，两个都可能只看 `\x00` 前面的部分，所以 `CONFIG\x00<几个字符>` 碰巧能跑成 `CONFIG`，而这边不认识它，不会提醒。key 和值里的 `\x00` 是平常的（Java 序列化的 key 就有），不管。
- 哨兵：依次问每个哨兵 `SENTINEL GET-MASTER-ADDR-BY-NAME`，对拿到的地址发 `ROLE`，是 master 才用（`ROLE` 被 ACL 拒绝时相信哨兵）；不是时每 300 ms 再问一次，直到超时（切换刚开始的几秒里哨兵给的可能还是旧主）。命令遇到连接错误、`READONLY`、`MASTERDOWN`、`LOADING` 时重新找主节点并重发一次。另有一个全局的后台任务，对所有活着的哨兵连接每 2 秒问一次主节点地址（`Weak` 引用，连接关了就不再问），变了就切过去。`note_master` 保证每次切换只通知一次，不管是命令先发现还是后台先发现。
- 节点列表 `redis_nodes`：集群用 `CLUSTER NODES` 加每个节点的 `INFO memory` / `INFO keyspace`（每个节点最多等 3 秒）；哨兵用 `SENTINEL MASTER / REPLICAS / SENTINELS`，状态是哨兵眼里的（`s_down` / `o_down` / `disconnected`、`master-link-status`）。
- 导出文件：第一行文件头 `{"dbClientRedisExport":1,"mode":"json"|"dump",…}`，之后每行一个 key（`key`、`type`、`ttlMs`，JSON 模式是 `value`，DUMP 模式是 `dump`）。字节是合法 UTF-8 就写字符串，否则 `{"base64": …}`。导入一行一行读，每 500 个 key 一批：跳过模式用 `EXISTS` 先筛，再按类型写（先 `DEL` 再写，hash / zset / list 分批）或 `RESTORE … REPLACE`，最后 `PEXPIRE`；集群里每条命令按自己的 key 路由。进度按读过的字节数算。
- stream（1.2.0）：JSON 模式写全部消息、`lastId`、`entriesAdded`、`maxDeletedId`，每个消费组写 `lastDeliveredId`、`entriesRead`、`consumers` 和 `pending: [[id, 消费者, 投递次数, 空闲毫秒], …]`（`XINFO GROUPS` / `XINFO CONSUMERS`，`XPENDING` 扩展形式分页读）。导入：`XADD` 全部消息 → `XGROUP CREATE … MKSTREAM ENTRIESREAD` → `XSETID … ENTRIESADDED … MAXDELETEDID`（消息数不少于 entries-added 时）→ `XGROUP CREATECONSUMER` → 每条未确认消息 `XCLAIM key group consumer 0 id IDLE ms RETRYCOUNT n FORCE JUSTID`。空闲时间是导出那一刻的值，消费者的 seen-time 是导入时间，已删掉的消息的未确认记录放不回去：这些写进导入报告（`StreamTally`）和对话框说明。文件版本号不变（还是 1），没有这些字段的旧文件照样能导入（只恢复组名和位置）。

## SSH 隧道与 TLS

```
ConnectionDialog ──test_connection / save_connection(config, password, secrets)──► commands/connections.rs
                                                                                    │
state.open(cfg) ── credentials(cfg)（只读用到的槽位）──► connect::open
                    │
                    ├─ cfg.ssh 开启：TunnelManager.ensure(conn_id)
                    │     └─ Tunnel：client::connect（本机 → 跳板机… → SSH 服务器）
                    │               └─ 127.0.0.1:<随机端口> ──每个 TCP 连接一个 direct-tcpip 通道──► 数据库主机:端口
                    └─ driver.connect(ConnectParams { endpoint: Some(127.0.0.1:端口), … })
```

- 驱动只看 `ConnectParams`：`address()` 是实际连的地址（有隧道时是 127.0.0.1:本地端口），`host()` 是「常规」里填的数据库主机，TLS 的主机名校验和 SNI 一律用后者。PostgreSQL 用 `hostaddr` + `host`；MySQL 用 `SslOpts::with_danger_tls_hostname_override`（VERIFY_CA 时第一次握手拿到证书上的名字，再用它重连：名字检查必然通过，实际只校验证书链）；Redis 自己用 rustls 握手；MongoDB 经隧道时由隧道做 TLS（驱动看到的是明文的 127.0.0.1），直连时用驱动自带的 TLS，同时并行做一次 rustls 握手，只为拿到能翻译的证书错误。
- 同一连接的元数据连接和所有标签页会话共用一个隧道；断开连接或删除连接时关掉隧道（等任务结束，端口确实释放）。
- 隧道状态（up / reconnecting / down / closed）通过 Tauri 事件 `tunnel` 推给前端（`TunnelEvent { connId, state, message, chain, localPort }`），前端在侧栏和状态栏显示；前端启动晚于隧道时用 `tunnel_states` 补一次。
- 主机密钥：未知 → 错误码 `SSH_HOST_KEY_UNKNOWN`，`data` 里有指纹和一次性 token；前端确认后 `trust_host_key(token)` 追加到应用自己的 known_hosts，再重试（多跳时逐跳确认）。不一致 / 吊销 → `SSH_HOST_KEY_CHANGED`，`data` 里有现在和记录的指纹、文件、行号、是否应用自己的文件（`appFile`）；主区域显示警告卡片，不提供接受的入口。应用自己的文件可以在设置 › 已信任的主机里删条目（`known_hosts_remove(line, fingerprint)`，按行号和指纹双重核对），`~/.ssh/known_hosts` 只读。
- 测试连接返回 `TestReport { ok, stages[], serverVersion, elapsedMs, error }`：SSH 连接、SSH 认证（每跳各一项）、隧道、数据库连接、数据库认证；失败步骤之后的标为“未执行”。TLS 握手错误归到“数据库连接”这一步。

## 事务

```
QueryTabView ──execute(sessionId, sql, { manualCommit })──► commands/query.rs
                                                              │ manualCommit 且没有事务且 opens_transaction(sql)：先发 BEGIN
                                                              │ 执行语句
                                                              └─ 返回 { results, tx: TxInfo }（出错时 DbError.data.tx）
```

- `TxInfo { status: idle | active | failed, statements, startedAt }`。`status` 一律取自数据库：PostgreSQL 从 `pg_wire::Sniffer` 旁听到的 ReadyForQuery（tokio-postgres 不公开它；出错后会把流读完，拿到错误之后那条 ReadyForQuery 再返回），MySQL 是 OK 包里的 `SERVER_STATUS_IN_TRANS`，SQLite 是 `sqlite3_get_autocommit`。所以自动提交模式下手写 `BEGIN` / `COMMIT`、DDL 隐式提交、`SET autocommit = 0` 都能如实反映。`statements` 和 `startedAt` 由会话自己记（事务开始时清零）。
- 提交 / 回滚走 `tx_end`；PostgreSQL 事务中止时 `COMMIT` 实际是回滚，返回 `rolledBack: true`，界面照实说“提交变成了回滚，事务里的修改都没有保存”。
- 前端每 15 秒对有事务的标签页 `tx_status(probe)` 一次；连接断了就把标签页标成“事务已丢失”，不会在新连接上接着执行。SSH 隧道进入重连时同样处理（新隧道上是新连接，旧事务已经没了）。
- 关标签页、切库、断开 / 删除 / 修改连接、退出前，`tabs.resolveOpenTx` 列出有事务的标签页，问“提交 / 回滚 / 取消”。退出：菜单的“退出”和关窗口在有事务时只发 `quit-requested` 事件，前端处理完再调 `quit_app`。

## 表格编辑

```
TableTabView / TableGrid ── 改动记在 TableTab.edits（tabs.ts）
   │ ⌘S
   ├─ buildChanges(edits) ─► Change[]（insert / update / delete，带打开时看到的值）
   ├─ 生产或设置里打开了预览：table_preview ─► SqlPreviewDialog ─► 确认
   └─ table_save(sessionId, table, changes, manualCommit) ─► commands/edit.rs::save_in
                                                              │ edit::plan：语句 + 绑定参数 + 可读的写法
                                                              │ BEGIN（已在事务里时用 SAVEPOINT）
                                                              │ 逐条执行；UPDATE / DELETE 影响的行数 ≠ 1 → 整批回滚，EDIT_CONFLICT
                                                              │ 自动提交：COMMIT；手动提交：留在事务里
                                                              └─ 按行键重读保存的行 ─► SaveOutcome { rows, tx }
```

- **表结构**（`table_meta`）：驱动读目录表（`RawColumn`、唯一索引），`edit::classify` 给每列定编辑器（文本、整数、小数、浮点、布尔、BIT、日期时间、JSON、ENUM / SET、二进制）和绑定方式（`Bind`），生成列、identity（PostgreSQL `GENERATED ALWAYS`）、二进制列等标为只读并附原因。行键：主键 → 列全是 NOT NULL 的唯一索引 → SQLite rowid；都没有则整表只读，`add_key_hint` 给出 `ALTER TABLE … ADD PRIMARY KEY` 示例。视图只读。PostgreSQL 不用 ctid（VACUUM、UPDATE 都会让它变）。
- **语句**（`edit::plan`）：值一律是参数（PostgreSQL `$n`，以文本格式发送、由服务器按列类型解析；MySQL / SQLite `?`），BIGINT / DECIMAL / NUMERIC 从界面到驱动都是字符串。UPDATE 的 WHERE 是行键加“改的列仍等于打开时的值”（NULL 用 `IS NULL`；浮点、二进制和 PostgreSQL 里没有 `=` 的类型跳过；JSON 在 PostgreSQL 按 `::text` 比，MySQL 按 `CAST(… AS JSON)` 比），别人同时改了或删了这一行时匹配 0 行。UPDATE 里的 DEFAULT 写成 `DEFAULT` 关键字（SQLite 不支持，换成列定义里的默认值表达式）；新行里留空的自增 / 默认列不出现在 INSERT 里（全空时 `DEFAULT VALUES`，MySQL `() VALUES ()`）。每条语句还有一份把值写进去的可读形式，给预览和查询历史用（历史写入前照样过 `redact`）。
- **影响行数**：PostgreSQL / SQLite 是实际改动的行数；MySQL 数据标签页的会话（`open_session_with(…, edit: true)`）开了 `CLIENT_FOUND_ROWS`，按匹配到的行数算（值没变也是 1），所以“改回原值”不会被当成冲突。
- **失败**：任何一条出错或影响行数不对，`ROLLBACK`（手动提交、事务里已有前一次保存时是 `ROLLBACK TO SAVEPOINT`，前面的语句不受影响），错误里带出错的是第几个 Change；前端用 `describeRow` 写成“修改的行（id = 4）”，改动原样保留，可以“定位”，冲突时提示用右键“还原修改”去掉这一行再保存其余的。
- **重读**：保存后按行键（PostgreSQL / SQLite 的 INSERT 用 `RETURNING` 键列，MySQL 用填的值或 `LAST_INSERT_ID`）把行再读一遍（最多 500 行），默认值、触发器改的值、生成列都以数据库为准。
- **前端状态**：`TableTab.edits` 按行键记 updates / deletes，新行单独一组；每次修改前把旧的 edits 压进撤销栈（粘贴、删除多行都是一步）。翻页不清改动；筛选、排序、刷新、关标签页、退出前 `resolveUnsaved` 问“保存 / 放弃 / 取消”。没保存的改动数同步给后端（`set_unsaved_edits`），退出时和未提交事务一起判断。
- **稳定分页**：`PageRequest.key` 是行键列，驱动把它们接在排序列后面（`PageRequest::order_by`），没有排序时也按行键排，OFFSET 分页不会因为行的物理顺序变化而重复或漏行。
- **Glide Data Grid**：编辑器由 `provideEditor` 给出（小的在格子上，JSON / 长文本 / 二进制开大编辑框）；Glide 自带的复制粘贴关掉，改用应用自己的两个剪贴板命令（`commands/clipboard.rs`，`arboard`；避免 WebKit 的粘贴确认），TSV 和 Excel / Numbers 互通。剪贴板只读纯文本，只在用户在表格里粘贴（⌘V / 菜单「粘贴」）时读；读的命令只给主窗口，一次最多 4 MB，超过就提示“太大，没有粘贴”。其他地方（新建连接里粘贴连接串等）只用浏览器的粘贴事件，不调用这个命令；行号列可点，用来选整行。
- **退出**：⌘Q 和关窗口走 `library::request_quit`；程序坞、注销、关机由 AppKit 直接问 `applicationShouldTerminate`，`macos.rs` 在那里有未提交事务或没保存的改动时返回“取消”并发 `quit-requested`，前端问完再调 `quit_app`。

## 查询结果编辑

```
run 完成 ─► result_edit_info(sessionId, sql, columns+origin)          commands/result_edit.rs
              │ PostgreSQL：表 OID / 列号 → 名字（元数据连接查 pg_class / pg_attribute）
              │ 每张表的 table_meta（元数据连接，AppState 里按连接缓存 5 分钟）
              │ PostgreSQL / SQLite：query_shape(sql)（元数据连接上 EXPLAIN）：集合运算、每张表被读了几次、是否经过视图
              └─ result_edit::analyze ─► ResultEditInfo { sources（每次用到的表、键在结果里的位置、只读原因）, columns, rows }
QueryResultGrid / EditGrid ── 改动记在 QueryTab.resultEdits[i].edits（每个 source 一份 Edits）
   │ ⌘S
   ├─ buildGroups ─► SaveGroup[]（每张表一组：table、分析时的键、Change[]，UPDATE 的 old 是这张表所有已加载的列）
   └─ result_save ─► commands/edit.rs::save_groups_in（和数据标签页同一个保存：一个事务，逐条 = 1 行，失败整批回滚，
                     错误里多一个 data.group；每组先在会话里重读表结构，键变了就拒绝；按组重读保存的行）
```

- **列来源**（`ColumnMeta.origin`）：PostgreSQL 从 RowDescription 里取表 OID 和列号（`pg_wire` 本来就在看这些消息）；MySQL 是列定义里的 schema / org_table / org_name，`table` 是查询里的别名；SQLite 是 `sqlite3_column_database_name / table_name / origin_name`（rusqlite 的 `column_metadata` 特性，`hooks` 给 EXPLAIN 时的授权回调用；.app 多了约 128 KiB）。不解析 SQL。
- **为什么要看执行计划**：列来源说不出“同一张表用了两次”（自连接，两边报同一个 OID / 表名）、视图（SQLite 报的是视图底下的表）、UNION（SQLite 报最左边的表）。PostgreSQL 在元数据连接上跑 `EXPLAIN (VERBOSE, FORMAT JSON)`，数每张表被扫描几次（分区表的各分区算回父表，Append 的子节点取最大）；SQLite 看 `EXPLAIN QUERY PLAN` 里的复合查询标记、`EXPLAIN` 字节码里打开的游标（索引游标配对到表），授权回调看有没有经过视图读的表。MySQL 的列定义已经按别名分开，不需要。扩展协议 / `prepare` 只接受一条语句，EXPLAIN 后面接不了别的。算不出来时那张表只读（“无法确认来源”），宁可不能改，也不能改错行。
- **规则**（`result_edit::analyze`，有单元测试）：一张表的一次使用，行键全在结果里才能改；视图、没有键的表、读了不止一次、来源不明的只读；表达式 / 聚合 / 系统列 / rowid 列本身只读。只有一个可改的来源、且是单表时能新增删除行。前端再加一条：已加载的行里同一张表的同一个键出现不止一次（JOIN 展开），这张表只读。
- **保存**：在查询标签页自己的会话里执行，按它的提交方式。会话里没读完的结果会被结束（`has_more` 置为 false 并写明）。保存后只把改过的行里这张表的列换成重读的值。
- **还没做**：Redis 的查询结果（MongoDB 见下面“MongoDB 文档编辑”）；PostgreSQL / SQLite 里一条语句返回多个结果时这些结果只读（拿不到单条语句做 EXPLAIN）。

## MongoDB 文档编辑

```
集合页（find_documents）/ 查询标签页（mongo_run）
   │ DocPage.read_only / DocResult.source | read_only：能不能编辑、为什么
   ▼
EditableDocs（按需加载）── 表格 DocEditGrid / JSON 卡片 ── stores/docEdits.ts：DocEdits（updates 按 _id、inserts、deletes）
   │ ⌘S / ⌥⌘P
   ├─ buildDocChanges ─► DocChange[]（update：original + edited + force；insert；delete）
   ├─ mongo_doc_preview ─► edit::plan ─► 每条命令的 shell 写法（预览、风险、生产确认）
   └─ mongo_doc_save ─► edit::plan + edit::apply：逐条执行，每条要正好 1 个文档；记进历史；
                        按 _id 重读改过 / 新增的文档 ─► DocSaveOutcome { applied, statements }
```

- **定位**：只按 `_id`。没有 `_id` 的结果（投影去掉了 `_id`、`$group` 之类）只读，写明原因。`_id` 本身不能在表格里改（改 `_id` 等于删掉再插入），整条 JSON 里改了 `_id` 会被拒绝。
- **只写改过的**：`edit::diff` 比较原文档和改过的文档，相同的跳过；嵌套文档往里走、长度不变的数组按下标往里走，得到 `"a.b.c"`、`"arr.3.q"` 这样的路径，只 `$set` / `$unset` 这些路径。别人同时改了同一文档的其他字段，不会被覆盖。比较区分类型：Int32 的 5 和 Int64 的 5、Double 5.0 是不同的值，所以“只改类型”也是一处改动。
- **冲突**：`updateOne` 的条件是 `{_id, 每个改动路径: 原值}`（原来没有的字段用 `$exists: false`，原来是 null 用 `$type: "null"`，正则和带 `$` 键的文档用 `$eq`）。MongoDB 的数字跨类型按值相等（Int32 的 5 等于 Double 的 5.0），所以 1.2.0 起数字的条件是 `{ $eq: 原值, $type: "int" | "long" | "double" | "decimal" }`；嵌套文档和数组里的数字另加 `路径.下标: { $type }`（最多 256 个，键名里有 `.` 或 `$` 时取不到路径就不加）。匹配 0 个：再按 `_id` 查一次，文档还在就是 `DOC_CONFLICT`（别人改过），不在就是 `DOC_GONE`。提示条上“刷新”放下这条文档的改动、重读这一页（⌘Z 能找回），“强制覆盖”去掉原值条件只按 `_id` 写改过的字段。`deleteOne` 只按 `_id`，删 0 个是 `DOC_GONE`。
- **没有事务**：单机 MongoDB 不支持事务，所以逐条执行，出错停在那一条，前面的已经生效；错误里带 `applied`（已生效的那些和重读的文档），前端把它们从待保存里拿掉，剩下的留着。
- **类型**：前端用 Extended JSON 的 `JVal`（数字保留原文）。表格里每格有类型下拉：String、Int32、Int64、Double、Decimal128、Boolean、Date、ObjectId、Null；换类型就是按新类型写回（Int64 用 `$numberLong` 字符串，超过 2^53 不丢精度）；Binary、Timestamp、正则等不在下拉里，只能在 JSON 里改。嵌套文档 / 数组在 JSON 编辑框里改，写法和 shell 一样（`ObjectId()`、`ISODate()`、`NumberLong()`…），由 `mongo_normalize` 经 `shell.rs` 转成 BSON 再转回 Extended JSON，出错时带位置，编辑框里标出“第 N 行第 M 列”。
- **结果能不能编辑**（`edit::result_editable`）：`find` 可以，带投影时投影只能是 0 / 1（有表达式的投影只读），保存后那一行仍只显示投影里的字段；`aggregate` 只有 `$match`、`$sort`、`$limit`、`$skip`、`$sample` 组成的管道可以编辑（这些阶段不改文档，每个结果都是集合里原样的一个文档），有 `$project`、`$group`、`$lookup`、`$unwind` 等就只读并写明是哪个阶段；视图、时间序列集合、不存在的集合只读。为什么 aggregate 默认只读：大多数阶段会改变文档的形状或把多个文档合成一个，按 `_id` 写回会写错文档或写进不存在的字段；只放开不改文档的阶段，判断简单、不会错。
- **复用**：撤销重做、预览、风险确认（删文档、删字段）、生产确认用的是 SQL 那一套（`SqlPreviewDialog` 加了 Mongo 的说法，`EditActions`）；单元格直接打字（含中文输入法）用 `useGridTyping`，和 SQL 表格同一份代码；每条命令记进查询历史（同样先过 `redact`）。

## 导入导出

```
ExportDialog / ImportWizard / DumpDialog / SqlFileDialog ──*_start(request)──► commands/transfer.rs
                                                                    │ 为任务单独开一条连接（不占标签页的会话，也不带它没提交的改动）
                                                                    │ Jobs 登记 → 返回 jobId；任务在 tokio 里跑
                                                                    ├─ transfer://progress  每秒几次：阶段、行数、字节、跳过数
                                                                    ├─ transfer://ask       SQL 文件某条语句出错 → transfer_answer(jobId, 跳过 / 全部跳过 / 中止)
                                                                    └─ transfer://done      Summary（行数、跳过、用时、文件、说明）或错误；停止 = transfer_cancel
```

- **导出**：驱动的 `RelationalConnection::stream_rows` 把行经有界 channel 交给阻塞线程上的写入器；数据库只按文件写入的速度读，所以多少行内存都是平的（100 万行 CSV / Excel 峰值和 10 万行几乎一样）。查询结果的导出是把这条语句重新执行一遍、读全部行。停止或失败时删掉写了一半的文件。值一律按 `value.rs` 的约定以字符串进出，BIGINT / DECIMAL 不经过浮点；Excel 里超过 15 位有效数字的写成文本（Excel 的数字只有 15 位精度），JSON 默认写成字符串。
- **导入**：文件在阻塞线程上流式读成文本字段（`source.rs`，`None` 是 NULL），按批交给写入端；每批一条多行 INSERT（绑定参数，按各库的参数上限算每批行数，最多 1000 行），整个导入在一个事务里。“全部回滚”遇到第一行错误就回滚（MySQL 新建的表 DDL 回滚不了，会再删掉）；“跳过”每批套一个 SAVEPOINT，失败的批逐行重试，失败的行连同原因写进 `<文件名>.errors.csv`。“清空”用 `DELETE`（不是 `TRUNCATE`），所以也能回滚；按主键更新用 `ON CONFLICT … DO UPDATE`（PostgreSQL / SQLite）/ `ON DUPLICATE KEY UPDATE`（MySQL）。字段文本转参数和表格编辑一样（`edit::assign_param`），布尔、日期时间（按向导里选的日期格式规范化）和 `0x…` 写法的二进制另外处理。
- **新表的类型**：`infer.rs` 看预览读到的样本（小文件是全部行），只看了一部分时留余量：整数一律 BIGINT、小数放宽精度、文本放宽长度，免得后面的行放不下。
- **编码**（`encoding.rs`）：
  - 预览只看开头 64 KB：BOM → 合法 UTF-8（或有真正的 UTF-8 文字）→ GB18030（能无错解码时）→ Windows-1252。预览里读不出的字节显示成 U+FFFD。
  - 写入任何东西之前，`settle` 把整个文件读一遍，定下编码。所有导入都走这里：关系库、MongoDB、Redis、SQL 文件、定时任务的脚本、结构对比。顺序是：用户选的 → BOM → 预览里已经显示过非英文字的编码（整个文件都读得出才算）→ 整个文件是合法 UTF-8 → 确定是简体中文的 GB18030。其他情况报 `FILE_ENCODING`，什么都不写。
  - “预览里已经显示过”按预览真正显示的行（前 50 行）和列名算（`encodingSeen`），不是按读过的 64 KB 算。
  - “真正的 UTF-8 文字”：一段连续的非 ASCII 字节整段合法，含 3 字节或 F0 开头的 4 字节的字，而且按 GBK 读不成中文（多出一个字节，或大多是没人写的字）。GBK 里“虔敬”“穹顶”“臧可玥”这类碰巧也是合法 UTF-8 的段，两边都不算。名字里有两个生僻字的段只算弱证据，多于非法段的千分之一才算数。只要有一段确定是 UTF-8，整个文件就不会按 GB18030 或 Windows-1252 读；对 Windows-1252 只排除法文 `é »` 这种字母加标点的段。
  - GB18030 几乎什么双字节都能解开，所以还要看解出来的像不像简体中文：没有 UTF-8 文字；不同的非法段不少于不同的、碰巧合法的段；不同的字 90% 以上在 GB2312 里；首字节 ≥ C9 的至少 10%（排除 EUC-KR）；假名按不同的字算和按次数算都不超过 10%（排除 EUC-JP）。按不同的字算，因为一列“男”“女”重复多少次都一样。
  - 拿不准时问人：不同的字不满 20 个，或者没有假名、首字节 ≥ D0 的又不到 10%（日文人名表）；还有整个文件是合法 UTF-8，但只有几个 2 字节的字，按 GBK 也读得通（“女”就是 `Ů`）。`settle(…, ask: true)` 报 `FILE_ENCODING_CONFIRM`，`data.samples` 是最多 5 段文字，界面（`encodingQuestion.ts`）给用户看一眼，点继续就按用户选了 GB18030 重新开始。没人可问的（定时任务、结构对比）按 GB18030（或 UTF-8）读，结果里写明。
  - 很大的 GBK 文件里总有几段碰巧像 UTF-8 文字（生僻字的名字），也可能真混进一行 UTF-8。同时满足这几条时不报“混合编码”：整个文件能按 GB18030 解开，像简体中文（上面的判断得“是”），像 UTF-8 的不同段不超过 20 种、而且不到全部不同段的千分之一（非法段最多记 20,001 种）。有人看着时报 `FILE_ENCODING_CONFIRM`，`data.nearly` 为真，`data.samples` 是这几段所在的词（按 GBK 读，最多 5 个，确定是 UTF-8 的排前面），`data.times` 是这些段一共出现几次。没人看着的，只有总次数也很少（不超过 20 次，并且不到全部段的千分之一）才按 GB18030 读，否则报混合编码：同一行 UTF-8 重复多少遍都只算一种段。预览（`detect`）和预览里看过 GBK 的情形同样处理。二进制不像简体中文，过不了这一关。
  - 之后流式解码，遇到非法字节就报错，从不替换（检查之后文件又变了也不会写坏）。
- **转储**（`dump.rs`）：MySQL 用 `SHOW CREATE …`（去掉 DEFINER）、数据前关外键检查、时间戳按 UTC，表和数据之后依次是函数和存储过程、视图、触发器（函数在视图前面，和 mysqldump 一样：调用自建函数的视图要等函数建好才建得成，函数体建的时候不检查；2.0.0 以前视图在前，这样的视图载不回去）；SQLite 取 `sqlite_master` 里存的语句，放在一个事务里；PostgreSQL 从系统目录生成：枚举、序列、表、数据、序列当前值、索引，外键和触发器放在数据之后（载入顺序无关、载入时不触发），视图、函数、注释。没导出的对象写在文件开头。转储不是 `pg_dump` / `mysqldump` 的替代品。
- **执行 SQL 文件**（`sqlfile.rs`）：`splitter.rs` 是 `src/lib/sql.ts` 切分规则的流式版本（引号、注释、`$tag$`、触发器体、MySQL `DELIMITER`），从磁盘边读边切，不经过编辑器。自动提交逐条执行；出错时 `job.ask` 先推一次进度（面板上的行数和出错的那条对得上），再等前端回答。
- **MongoDB**（`mongo.rs`）：导出从游标流式写 Extended JSON（Relaxed / Canonical）、JSON Lines 或 CSV（顶层字段各一列，先看前 1000 个文档，更多时用 `$objectToArray` 聚合要全部字段名）；导入 JSON / JSON Lines 时每个对象原样作为文档，CSV / Excel 按向导里每个字段的类型转换。单机 MongoDB 没有事务，“全部回滚”是删掉本次插入的文档；清空和按 `_id` 替换无法撤销，向导里事先写明。拒绝含 `$out` / `$merge` 的 aggregate 导出。
- **前端**：对话框都是 `React.lazy`，第一次打开才加载；任务状态在 `stores/transfers.ts`，面板订阅三种事件。退出时有任务在跑，先问，确认后停止所有任务再退出。

## 表结构设计

MySQL / PostgreSQL / SQLite。侧栏右键表“设计表”（⌥⌘T）、数据库或 schema“新建表…”（⇧⌘N），⌘K 里也有；设计器是一个标签页。

- **读**（`design/read.rs`）：从系统目录读成 `TableDesign`，每一项带稳定的 id（列 `c<attnum>` / `c<序号>`，索引 `i<n>`……；界面新加的是 `new:<随机>`）。主键、索引、约束里引用列都用 id，所以改列名会自动带到所有引用它的地方。读不准的东西（PostgreSQL 排他约束、表达式里用到的函数等）写进 notes 显示在顶部，不会被悄悄改掉。
  - 默认值读成“值”还是“表达式”，以写回去和原来一字不差为准：SQLite 的 `TEXT DEFAULT 0`、没有类型的 `DEFAULT '0'`、`DEFAULT 0x10`、`DEFAULT NULL` 按值写回会变成 `'0'` / `0` / `(0x10)` / 没有默认值，所以读成表达式原样写回；SQLite 的 `id INTEGER PRIMARY KEY` 记下是写在列上的（`PrimaryKey.inline`），重建时照样写在列上。MySQL 的表达式默认值和生成列在 information_schema 里按字符串内部转义（`\'`、`\\`），读的时候还原。
- **比较**（`design/ddl.rs` 的 `plan`）：原来的和编辑后的 `TableDesign` 按 id 对比，名字变了是 RENAME，没变就一条语句也没有（集成测试对每个读回来的表断言 `plan(读到的, 读到的)` 为空）。改名有环（a ↔ b）时经过 `__dbclient_tmp_N`。
  - PostgreSQL：一个事务；类型改动没有隐式转换（查 `pg_cast`）时要写 `USING`，界面给出建议；不能调整已有列的顺序（界面上灰掉并说明）；`CREATE INDEX CONCURRENTLY` 在事务提交后单独执行，失败时删掉留下的无效索引。
  - MySQL：DDL 会隐式提交，逐条执行，出错停下，报告哪些已执行、哪些没有；能 INSTANT / INPLACE 的加 `ALGORITHM=…`，服务器不接受（1845/1846/1847/4092）时去掉提示再执行一次；列顺序用 FIRST / AFTER，按最长递增子序列只移动最少的列（移动的列用 MODIFY COLUMN 整列重写，默认值、ON UPDATE 原样带上）。TEXT / BLOB / JSON / GEOMETRY 的默认值只能写成 `DEFAULT ('…')`，而且只能用 MODIFY COLUMN 设（`ALTER COLUMN … SET DEFAULT` 会被拒绝，DROP DEFAULT 可以）。
  - SQLite：能直接 ALTER 的（加列、改名、删列、索引）直接做；其他按官方 12 步重建整张表（没改的列按 `sqlite_master` 里原来的样子写回，集成测试逐列比较重建前后的定义和值）：关外键检查（开着时）→ 事务 → 新表 `_dbclient_new_<表>` → 拷数据（没有 INTEGER PRIMARY KEY 时连 rowid 一起拷）→ 删旧表 → 改名（`legacy_alter_table` 打开，视图不会报错）→ 建索引、恢复触发器和 `sqlite_sequence` → 检查视图还能用 → `foreign_key_check` 没有新的违反 → 提交。预览里写明“整张表会重建”。
  - 会丢数据的改动（删列、缩短、改类型、去掉枚举值、删约束和索引以外的东西）标红；超过 100 万行的表上会重写整张表的语句标“大表”并在说明里提醒；DDL 等别的会话的锁最多 10 秒（`lock_timeout` / `lock_wait_timeout`），等不到就报错并说明原因，不会一直卡住。
- **预检**（`design/check.rs`）：保存前按改动查数据：要删的列有多少非空值、改 NOT NULL 时有多少 NULL、缩短 / 改类型 / 去掉枚举值会坏多少行、新主键 / 唯一约束有多少重复、新检查约束有多少行不满足、新外键有多少行对不上被引用的表。给出行数和最多 5 行示例，由用户决定改回去还是继续。
- **保存**（`design/apply.rs`）：生产连接、有危险改动、MySQL（不能回滚）、SQLite 重建时都先确认；生产连接上的危险改动要输入表名。每条语句记进查询历史。保存后重新读表结构，刷新侧栏和补全缓存，打开着的数据标签页重新读列（有没保存的改动先问）。
- **前端**：`stores/design.ts` 每个设计标签页一份草稿（撤销 / 重做，同一个输入框连续输入合成一步）、草稿变了 250 ms 后向后端要一次 DDL 预览（`design_plan`，不执行任何东西）。保存（`saveDesign`）点下去就标成正在保存，再向服务器要这一次的计划：远处的库上算计划要一会儿，这时再点一下或再按 ⌘S 不会再存一遍；正在保存时草稿、撤销、USING 都不改，计划、确认框和执行用的是同一个请求；没算出计划、计划有错误、没有要执行的语句都在 `finally` 里放回来（2.0.0）。设计器、它的对话框和侧栏的表操作都按需加载，主包只多了菜单和命令（`lib/designable.ts`）。

## 执行计划

MySQL / PostgreSQL / SQLite / MongoDB。查询标签页工具栏“执行计划”、⌘E（估算）、⌃⌘E（实际执行），⌘K 里也有；对象是光标所在的语句，结果在编辑器下面的面板里。

```
ExplainButton / ⌘E / ⌃⌘E ──► components/explain/run.ts ──explain(sessionId, sql, mode, timeoutMs, allowProdWrite)──► commands/explain.rs
   │ 生产连接实际执行先确认                                     │ 标签页自己的会话（search_path、USE、SET 都生效；“停止”就是平常的 cancel）
   │ 写语句在生产上要输入确认后带 allowProdWrite 重试               ├─ explain::run：EXPLAIN 文本 → 执行 → 各库的解析器 → Plan
   ▼                                                              ├─ 补表的行数和索引（最多 3 秒）→ issues 找问题
PlanPanel（按需加载）◄──────────── ExplainOutcome { plan, tx } ◄────┘ 记进查询历史，标 EXPLAIN / ANALYZE
```

- **实际执行一律回滚**（`explain/run.rs`），SELECT 也一样（函数可能写数据）：
  - 标签页没有打开的事务：`BEGIN` … `ROLLBACK`。
  - 用户自己开着事务：`SAVEPOINT dbclient_explain` … `ROLLBACK TO SAVEPOINT` / `RELEASE`，用户的事务和里面之前的改动都保留（计划也看得到这些没提交的改动）；MySQL 的行锁要到用户的事务结束才释放。PostgreSQL 在用户事务里的估算也套一个保存点（EXPLAIN 出错不会让用户的事务失败）。
  - PostgreSQL 已经失败的事务拒绝（`TX_FAILED`，里面只能 ROLLBACK）。
  - MySQL 写到没有事务的表（MyISAM、MEMORY…）拒绝（`EXPLAIN_NON_TRANSACTIONAL`），列出是哪些表；序列 / AUTO_INCREMENT 回滚后照样前进，计划里注明。
  - MongoDB 单机没有事务：`executionStats` 本身不写数据；含 `$out` / `$merge` 的 aggregate 拒绝实际执行（`EXPLAIN_WRITES`）。
- **生产连接**：实际执行前确认；写语句后端先返回 `EXPLAIN_PROD_WRITE`，前端要求输入确认后带 `allowProdWrite` 再来一次，确认框开着时不显示“正在执行”。
- **时间限制和停止**：时间到了在服务器上取消语句并等它结束（`EXPLAIN_TIMEOUT`）；MySQL EXPLAIN ANALYZE 被取消时会带回已执行部分的计划，标成“已停止”，说明实际数字只统计到停止时。
- **解析**：每种格式一个解析器，都变成同一棵 `Plan` 树；PostgreSQL 的时间按每次循环给，乘以 loops，并行节点再除以 worker 数；位图索引扫描只找位置，“读了多少行”不重复计。`fixtures/` 里是各库真实的输出。
- **问题**（`explain/issues.rs`）：中文说明哪里慢、为什么；索引建议只说“可能有帮助”，“去建索引”打开设计器的索引页并预填（MongoDB 是把 `createIndex` 插进编辑器），什么都不执行。
- **前端**：面板、树、图、原始视图、对比都是 `React.lazy`，主包只多了按钮和命令；图再单独一个 chunk。树按可见行虚拟化，5000 个节点折叠 / 展开也不卡。“固定”一个计划后再取一次就能左右对比，问题按种类 + 表对上（不按数字），看得出解决了哪些、新出现哪些。

## ER 图

MySQL / PostgreSQL / SQLite。侧栏右键库 / schema / 表、⌥⌘R、⌘K 打开；每张图一个标签页（`ErTab`：连接、库、schema、中心表）。

```
ErTabView（按需加载）──er_model(connId, database, schema)──► commands/er.rs ──meta_read!──► er::read（几条目录查询）
   │                                                                              ├─ relations：一对一 / 一对多、可选 / 必须
   │                                                                              └─ infer：按列名推断（单独一组，前端开关）
   ├─ er_layout_get / save / reset ──► store/er_layouts.rs（er_layouts.json）
   ├─ er_vrel_get / save / delete / dismiss ──► store/virtual_relations.rs（virtual_relations.json）
   ├─ lib/er.ts viewOf：模式、孤立的表、中心表的层数、虚拟关系 → 方框 → lib/erLayout.ts layoutEr → 拖过的位置覆盖自动位置
   ├─ lib/erRoute.ts Router：方框位置 → 每条关系一条正交折线（拖动时只重走受影响的）
   └─ ErScene：一个 SVG；平移缩放改外层 div 的 transform（不经 React），停下 160 ms 后才按新缩放重画（文字清楚）
```

- **读模型**：走连接的元数据连接（和侧栏一样，不占标签页的会话），一次读整个库或 schema：表、列、主键 / 唯一约束、外键（列对按顺序、ON DELETE / UPDATE）、注释；视图不在图里，只报个数。外键指到范围外（PostgreSQL 别的 schema、MySQL 别的库）的表也读进来，标 `external`。300 张表读模型约 30 ms（release，`er_perf_pg_300_tables`）。
- **关系**（`er/relations.rs`）：引用列自己就唯一时一对一，否则一对多；有可为空的引用列时可选（MATCH SIMPLE 下含 NULL 的行不引用任何行）。推断的关系（`er/infer.rs`）单独返回，只在打开开关时画，规则写在文件开头。
- **布局**（`lib/erLayout.ts`，自己写的，不引第三方库）：按 schema 分组；组内按连通分量，分量里按引用方向分层（最长路径，环在 id 最小处断开；1.2.0 起每张表再往邻居层的中位数挪，不越过父表和子表）、中位数法排序几轮（留交叉最少的一轮）后相邻交换去交叉、太高的层拆成几列（只连左边的放左列、连右边的放右列）、竖直方向靠近邻居且不重叠；再把分量和孤立的表按目标宽高比打包。输入一样结果就一样（只按 id 排序，不用随机数）。
- **绕线**（`lib/erRoute.ts`，自己写的）：每条关系先按两张表的相对位置选出口的边（左右为主，上下叠着时走同一侧），同一张表同一侧同一行的几条线按另一端的高低排开、错开几个像素；然后在由方框边缘（外扩 12 px）和端口坐标组成的稀疏网格上做 A*（代价 = 长度 + 转弯罚分 + 和已有线重叠的罚分），先在附近精确找，找不到再放宽成贪心；最后把并排走的竖段 / 横段在可用的通道里分开。两张表面对面挨得很近（< 28 px）时直接走一个 Z 形。拖动时 `Router.update` 只重走端点在被拖的表上、或者旧路径穿过它新位置的线，其余的线不动；松手后整体重走一遍（端口和并排分开要看全局）。100 张表 150 条关系：整体约 80 ms，拖动每帧中位约 7 ms、p95 约 22 ms（erRoute.test.ts 打印）。为什么不用 elkjs：它压缩后约 1.4 MB（.app 会再大 1 MiB 多，要按需加载），而且正交连线是整张图排版的一部分，拖一张表时要么整体重排（太慢、其他表会动）要么不能用；这里只需要“位置给定、绕开方框”的线，自己写约 800 行就够了。
- **虚拟关系**：前端 `lib/er.ts` 的 `virtualRelations` 把存着的关系变成和外键一样的 `Link`（`kind: "virtual"`，一对一 / 一对多按引用列是否唯一，表或列不在了的单独列出），参与布局、绕线和导出；`suggestions` 是后端推断的关系去掉已经声明、已经加过、已经忽略的。拖线（⌥ 或列旁的圆点）用 `linkDirection` 判断方向，再弹 `VirtualDialog` 确认。保存经 `er_vrel_save`，后端检查列数、备注长度、每库上限，写文件用临时文件 + rename。
- **画**：方框和连线都在一个 SVG 里，`TableBox` / `EdgeView` 是 memo 组件，拖动一个方框只重画它和它的连线（rAF 合并）；缩小到看不清字（< 42%）时只画轮廓。25 张表及以上有小地图，视口框直接改 SVG 属性。
- **存位置**：拖过、改过选项才存（防抖），键是 连接␟库␟schema␟中心表；开发版和 release 版的数据目录不同，各存各的。“重置布局”删掉这一条。
- **刷新**：`stores/connections` 的 `onSchemaRefresh` 通知结构变了（设计器保存、表操作、查询标签页里的 DDL、侧栏刷新），同一连接、相关库 / schema 的 ER 图防抖后重新读模型（拖过的位置保留）。
- **导出**（`components/er/erExport.ts`）：克隆 SVG、去掉命中区和 data 属性、加背景，浅色、无选中地重画一次；PNG 在 canvas 上按 2 倍画（最长边不超过 16384、面积不超过 6400 万像素），SVG 原样，Mermaid 由 `lib/er.ts` 生成；都经保存面板选路径，后端 `er_export_save` 写文件。

## 结构对比和同步

MySQL / PostgreSQL / SQLite，同类型之间。菜单「工具 › 结构对比…」（⇧⌘M）、⌘K、侧栏右键库 / schema「与…对比结构」；一个标签页，选源和目标（连接、库、schema）。

```
SchemaDiffTabView（按需加载）──schema_diff_compare(source, target, options, renames)──► commands/schema_diff.rs
   │                                                     两边并行 schema_diff::read（各自的元数据连接）→ compare → 存进 SchemaDiffs[id]
   ├─ schema_diff_refresh(id, options, renames)  只改选项 / 改名标记：用存着的快照重新比较，不再读库
   ├─ schema_diff_script(id, selection)  ──► sync::script：选中的对象 → 分阶段的语句 + 预检（design/check）→ Script
   ├─ schema_diff_confirm_name(target)   生产连接要输入的库 / schema 名
   ├─ schema_diff_apply(request)         ──► 执行（design/apply 的执行器）→ 记历史 → 重新读两边再比较 → SyncOutcome
   └─ schema_diff_prefs_get / save       ──► store/diff_prefs.rs（schema_diff.json）
```

- **读**（`schema_diff/read.rs`）：表走设计器的读取，得到和设计器一样的 `TableDesign`，同步脚本因此能直接用设计器的 DDL。查询条数固定：PostgreSQL 一个 simple-query 消息（开头 `SET LOCAL search_path`，只对这几条有效，名字按不带 schema 打印，两个不同名的 schema 读出来一样）；MySQL 几条 information_schema；SQLite 用表值 pragma 函数。两份 500 张表（带索引和外键）的对比，release 下 PostgreSQL 约 0.3 秒，MySQL 第一次约 0.5 秒、之后约 65 ms，SQLite 约 45 ms（`perf_*` 测试打印）。
- **不误报**（`normalize.rs`）：比较前每个值都规范化：表达式分词、关键字和不带引号的名字小写、去掉多余的引号和括号、PostgreSQL 的 `::type`、MySQL 的字符集前缀；类型别名（`int4` = `integer`）、MySQL 的显示宽度和默认精度；`'0'` 和 `0`、`DEFAULT NULL` 和没有默认值；MySQL 实际生效的排序规则；PostgreSQL `nextval` 不看序列名。集成测试：自己和自己比、同样的 DDL 建两遍、用应用的“导出 SQL”转储再载入空库，都必须没有差异。
- **配对**（`compare.rs`）：表和列按名字；索引和约束按作用（列、唯一、条件……），只是名字不同单独列出，默认不改。列改名由用户标记（`renames`），标记后按源的名字看待目标的列，所以这一列上的索引、约束、外键也对得上，同步时是 RENAME 而不是删了再加。结果分四组：只在源、只在目标、不同、相同；每个对象带两边的 DDL（左右对照）。
- **脚本**（`sync.rs`）：每张要改的表描述成它要变成的 `TableDesign`（已经一样的部分保留目标自己的 id 和写法），交给设计器的 `ddl::plan`，所以同步改一张表和在设计器里保存完全一样（SQLite 重建、MySQL 表达式默认值都一样）。跨表的顺序分阶段：删视图 → 删外键 → 建枚举 / 序列 → 建 / 改 / 删表 → 新索引 → 加外键 → 建视图 → 删枚举 / 序列。只在目标里的对象默认不勾选，也就不删。会丢数据的语句标红；预检（`design/check.rs`）查出有行会出问题的（重复值、NULL、截断……）也标到对应语句上并说明行数。函数、过程、触发器只列出差异，不生成脚本。
- **执行**：PostgreSQL 一个事务，出错整体回滚；SQLite 一个事务（期间关外键检查，提交前 `foreign_key_check`）；MySQL 逐条执行，出错停下，列出已执行 / 失败 / 未执行。生产连接要输入库（schema）名才能执行，有标红的再提醒一次。权限不够、锁等不到时错误里给出原因（`design::apply_hint`）。每条语句记进查询历史；执行后重新对比，刷新侧栏、补全缓存和打开着的标签页。
- **前端**：`SchemaDiffTabView` 和它用的 `lib/schemaDiff.ts`（分组、过滤、选择、DDL 行对齐）是一个按需加载的 chunk，主包只多了菜单、命令和标签页类型。改了源或目标后结果过期：显示提醒，不能再生成或执行脚本，要重新对比。

### 结构快照和 .sql 文件

`Side` 除了 连接 + 库 +（schema）还可以带 `snapshot`（快照 id）或 `sqlFile`（路径 + 执行用的连接，SQLite 为 null）。`commands/schema_diff.rs` 的 `read_side` 把三种都变成同一个 `schema_diff::Snapshot`，之后的对比、脚本、执行没有分支：

```
在线库   ──► read_live（schema_diff::read）
快照     ──► SnapshotStore::load（版本迁移 → serde，缺字段用默认值）
.sql 文件 ──► sql_snapshot：SQLite 内存库执行；PG / MySQL 建临时库（名字 dbclient_tmp_<秒>_<随机>）
              → sqlfile::run 逐条执行 → read 读结构 → 删掉临时库（成功、出错、取消都走同一个出口）
```

- **为什么执行而不是解析**：解析器要覆盖各家的 DDL 方言（函数体、触发器、`DELIMITER`、MySQL 的版本注释、扩展），读出来的模型还要和在线库读出来的完全一致，否则“结构相同”会误报。在真的数据库里执行再用同一个 `read` 读，两边走同一条路，规范化不用再适配一种来源。代价：PostgreSQL / MySQL 需要一个能建临时库的非生产连接，大文件要真的执行 DDL（500 张表 PostgreSQL 约 4 秒、MySQL 约 7 秒）。
- **改写**（`sqlfile.rs`）：按 token 处理每条语句。PostgreSQL 默认建的是临时**数据库**，文件原样执行（里面的 schema 原样建出来），读的时候取和另一边同名的 schema，没有就取唯一一个有对象的。MySQL 和 PostgreSQL 的临时 schema 模式要改名：文件自己的库 / schema（来自 `CREATE DATABASE`、`USE`、`CREATE SCHEMA`、`SET search_path`，都没有就用另一边的名字）改成临时的；`\connect` 到文件里建的库跳过；限定到别的已有库 / schema 的语句报错；数据语句（INSERT / COPY 数据 / `SELECT setval`…）和管理语句（GRANT、OWNER TO、CREATE ROLE、SET GLOBAL…）跳过并计数；ATTACH 报错。PostgreSQL 没有 CREATEDB 时退回当前库里的临时 schema（这时把文件的 schema 改成临时 schema）。删除失败会用新连接再试（PostgreSQL 先 ROLLBACK，`DROP DATABASE … WITH (FORCE)` 不支持时去掉 FORCE）。
- **生产保护**：执行用的连接是生产的直接拒绝；临时库名不是 `dbclient_tmp_` 开头的不删。目标是快照或文件时 `schema_diff_script` 只给出脚本（不做目标上的预检），`schema_diff_apply` 拒绝执行。
- **取消**：`schema_diff_compare` 带 `run_id` 时登记一个 `Job`，`schema_diff_cancel` 让执行文件的循环停下，然后照常删临时库。
- **自动快照**（`schema_snapshot::auto_before`）：结构同步执行前（对目标）、设计器保存前（对那个库）读一次在线结构存下来；设置里可以关；失败只返回一句提示，不挡住修改；每个 连接 + 库（+ schema）只留最近 20 份自动快照。
- **文件格式**：`{"format":"dbclient-schema-snapshot","version":1,"meta":{…},"snapshot":{…}}`。模型加字段时给它 `#[serde(default)]`，旧文件照读；要改字段含义时升版本号、在 `migrate` 里转换。比当前版本新的文件拒绝读。`tests/fixtures/schema_snapshot_v1.json` 是第一版的样例，测试保证它一直能读、和在线库对比没有差异。

## 数据对比和同步

MySQL / PostgreSQL / SQLite，同类型之间。菜单「工具 › 数据对比…」（⌥⇧⌘M）、⌘K、侧栏右键库 / schema / 表「与…对比数据」、结构对比结果里的「接着对比数据」；一个标签页。

```
DataDiffTabView（按需加载）
   ├─ data_diff_tables(source, target, tables?) ──► 两边的表结构（设计器的读取）→ plan：能比的表、怎么配对行、共同列、不能比的原因
   │     tables 是手动的配对（表名、列名、键列），配对过的目标表不再单独列出
   ├─ data_diff_compare(request)           ──► 每张表：两边各一个新连接，SELECT … ORDER BY 键 流式读 → merge → store
   │     进度事件 data-diff://progress（第几张表、行数、发现的差异）；data_diff_cancel 停止
   ├─ data_diff_rows(id, table, kinds, page) 一页差异行（从 store 读，不碰数据库）
   ├─ data_diff_pick(id, table?, op)       勾选：整表、一类（插入 / 更新 / 删除）、某几行
   ├─ data_diff_script(id)                 ──► script：写进临时 .sql 文件，返回开头 256 KB、计数、说明和提醒
   │     data_diff_script_save / _text     保存为 .sql、在查询标签页打开（4 MiB 以内）
   ├─ data_diff_confirm_name(target)       生产连接要输入的库名
   ├─ data_diff_apply(id, confirm)         ──► run：一个事务、分批执行、可取消 → 记一行历史 → 重新对比同步过的表
   ├─ data_diff_close(id)                  删掉临时文件
   └─ data_diff_prefs_get / save           ──► store/diff_prefs.rs（data_diff.json）
```

- **不误报**（`value.rs`、`json.rs`）：两边都读成文本，再按列的类别规范化：整数和定点数按十进制值（不四舍五入、不丢位数，`1.50` = `1.5`），浮点数解析成同一个双精度值，布尔，带时区的时间换成 UTC（会话也设成 UTC；PostgreSQL 另设 ISO 日期格式、`extra_float_digits = 3`、bytea hex），JSON 键排序，UUID 和十六进制小写，PostgreSQL `char(n)` 去掉补的空格、数组逐个元素，其余（枚举、interval、网络类型…）比较服务器输出的文本。NULL 和 `''` 不同。两边类型不同的列按文本比较并写进说明。
- **怎么配对行**（`plan.rs` 的 `MatchBy`，1.2.0）：主键 → 两边都有的非空唯一约束 / 唯一索引（`candidate_keys`，只算普通列）→ 用户勾的键列（`TableOptions.key`）→ 整行。名字不同的表和列由 `TableOptions.target` / `columns` 配对（`Columns` 把源列名换成目标列名，键的比较也经过它）；同一张目标表只能配一张源表。前端按 源 → 目标 这一对把配对和其余选项一起存进 `data_diff.json`，“清除手动配对”只去掉配对。
- **整行**（`run.rs` 的 `compare_rows`）：没有键就不能有序归并，改成读两遍。第一遍两边并发流式读（不带 ORDER BY），每行把规范化后的值喂给两个固定 key 的 SipHasher，得到 128 位哈希；两边的哈希各自排序、数出每个哈希的个数，个数一样的算相同，多出来的就是只在源 / 只在目标（重复行按个数算）。第二遍只重读有差异的那一边，把哈希命中的行（按多出的个数）写进 store。内存每行 16 字节：100 万行约 32 MB。同步时每条 DELETE / UPDATE 只动一行（`script.rs` 的 `delete_one`：MySQL `LIMIT 1`，PostgreSQL `ctid = (SELECT ctid … LIMIT 1)`，SQLite `rowid = (SELECT rowid … LIMIT 1)`），条件里 NULL 写成 `IS NULL`，PostgreSQL 的 JSON 和其他不能直接 `=` 的类型按 `::text` 比，MySQL 文本按二进制比（不受排序规则影响）。整行时“不同”永远是 0：改过的行是一行只在源、一行只在目标。
- **配对**（`merge.rs`）：两边按键有序地读，一遍归并，内存只有当前一行和一批待写的差异。键的顺序必须和数据库的 `ORDER BY` 一致：文本键用二进制排序（PostgreSQL `COLLATE "C"`，MySQL 按 UTF-8 字节），数字按值，SQLite 按存储类型的顺序；`order_expr` 生成 ORDER BY，`key_cmp` 按同样的规则比较。
- **存**（`store.rs`）：只有差异写进临时目录里的 SQLite 文件（不写日志、不 fsync，批量事务；启动时删掉上次崩溃留下的文件），表格分页、勾选、生成脚本都从这里读。100 万行对 100 万行、几百行不同：release 下 PostgreSQL / MySQL 约 0.75 秒，SQLite 约 1.5 秒，进程内存峰值 17–29 MiB；没有键按整行比 PostgreSQL 3.2 秒、MySQL 2.5 秒、SQLite 1.5 秒（`perf_*` 测试里的 `big_nokey`）。
- **脚本**（`script.rs`）：表按外键排顺序（先插父表、先删子表）。强连通分量（Tarjan）就是外键环：环内按 NOT NULL 外键排；PostgreSQL 把可空的环上外键先插 NULL、最后补上（Relink），删除前先把它们置空（Nullify）；SQLite `PRAGMA defer_foreign_keys = ON`；MySQL 有环时临时关 `FOREIGN_KEY_CHECKS`。顺序：插入 → 补外键 → 序列 → 更新 → 置空 → 删除（倒序）。UPDATE 只写变了的列；identity ALWAYS 用 `OVERRIDING SYSTEM VALUE`，自增序列调到最大值之后；生成列不写；MySQL `ON UPDATE CURRENT_TIMESTAMP` 的列写源的值。只在目标的行默认不勾选；删除父表行而引用它的表还有没勾删除的只在目标的行时，提醒可能失败。
- **执行**（`run.rs`）：一个事务，每批几百行，批与批之间看取消；出错或取消就回滚，报出失败的语句和那一行的键。MySQL 不支持事务的表（MyISAM 等）执行前提示。生产连接要输入库名。执行后只重新对比同步过的表（用同一个任务，进度照常显示），历史里记一行摘要（插入 / 更新 / 删除多少、几张表）。
- **前端**：`DataDiffTabView` 和 `lib/dataDiff.ts` 是一个按需加载的 chunk；差异行用 Glide Data Grid，源和目标各一行，不同的格子用主题色高亮。源 / 目标的选择和结构对比共用 `schemaDiff/shared.tsx`。换了源或目标后结果过期，状态栏也不再显示旧结果。

## 服务器状态

五种数据库。侧栏右键连接「服务器状态」、菜单「工具 › 服务器状态」（⌥⌘A）、⌘K；每个连接一个标签页。

```
ServerStatusTabView（按需加载）
   ├─ status_open(connId)          ──► AppState::open_dedicated：状态页自己的连接（不借用查询标签页的会话），记在 Monitors 里
   ├─ status_snapshot(id)          ──► server_status::snapshot：会话、锁等待、指标和累计值、慢日志；本应用的连接按服务器 id 标出来
   │     连接级的错误重连一次再试
   ├─ status_sizes(id, database?)  ──► 各库大小、最大的 20 张表 / 集合（只在打开“大小”时读）
   ├─ status_kill(id, target, mode) ──► 取消查询 / 结束会话；元数据连接和状态页自己的连接拒绝
   ├─ status_sqlite(id, action)    ──► 完整性检查、ANALYZE、VACUUM
   └─ status_close(id)             关标签页、断开连接时放掉连接
```

- **认出本应用的连接**：不多一次往返。PostgreSQL 的 pid 从启动时的 BackendKeyData（'K' 消息，`pg_wire.rs`）里取；MySQL 是 `thread_id`；Redis 连接时和 `INFO server`、`CONFIG GET` 一起并发发 `CLIENT ID`；MongoDB 的连接带每个进程不同的 appName（“DBCubby xxxx”），按它认出本应用的操作。`AppState::own_connections` 列出元数据连接和各标签页会话的服务器 id。
- **轻**：PostgreSQL 一条 `pg_stat_activity`，`pg_blocking_pids` 只对在等锁的会话调用；MySQL 是 PROCESSLIST、InnoDB 事务和锁等待（8.0 `performance_schema.data_lock_waits`，5.7 退回 `INNODB_LOCK_WAITS`）、元数据锁、`SHOW GLOBAL STATUS`；MongoDB `currentOp` 加去掉重的部分的 `serverStatus`（不排除 `metrics`：MongoDB 8 排除它时 `mem` 也没了）；Redis `INFO`、`CLIENT LIST`、`SLOWLOG GET 50` 在复用连接上并发。大小只在点开时读：PostgreSQL 别的库用一个短连接；MongoDB `$collStats` 并发 8 个、最多 300 个集合。测试库上一次刷新 2–5 ms。
- **前端**：只在标签页显示、窗口可见时按选的间隔刷新；每秒多少由两次快照的累计值相减得出（计数器变小就当重启，不显示）。锁链从不被别人阻塞的持锁会话开始往下排，环（死锁检测前的一瞬）也能画出来。结束前确认，生产连接用 `confirmAction` 的 `typeToConfirm` 要输入库名。

## 连接的导出和导入

```
ExportDialog ──conn_export({ids, passphrase?, path})──► connfile::collect（配置 + 存着的密码 + 应用 known_hosts 里这些主机的指纹）
                                                         → encode（Argon2id → AES-256-GCM）→ write_file（0600，临时文件 + rename）
ImportDialog ──conn_import_open(path, passphrase?)───► decode → preview（冲突、缺的文件）；解开的内容留在 PendingImports[token]
             ◄── 缺口令 / 口令不对 / 被改过：错误码，什么都不留
             ──conn_import_apply(token, choices)─────► plan（按选择算出新的连接列表、要写的密码、要加的指纹）→ apply（全有或全无）
             ──conn_import_cancel(token)──────────────► 丢掉 PendingImports[token]
```

**文件**（`.dbconn`，一个 JSON 对象，`format: "db-client-connections"`，`version: 1`）：

- 不含密码：明文，`exportedAt`、`exportedBy`、`connections: [{config}]`（connections.json 里的那一项）、`knownHosts: [{host, port, key}]`。读的时候即使手改进了 `secrets` 也丢掉。
- 含密码：只有一个小文件头是明文：

  ```json
  { "format": "db-client-connections", "version": 1,
    "encryption": { "kdf": "argon2id", "memoryKiB": 65536, "iterations": 3, "parallelism": 4,
                    "salt": "<16 字节 base64>", "cipher": "aes-256-gcm", "nonce": "<12 字节>", "check": "<16 字节>" },
    "data": "<base64：密文 ‖ 16 字节标签>" }
  ```

  `data` 解开是上面明文格式的内容，每个连接多一个 `secrets`，键是密码槽位：`password`（数据库）、`ssh`、`jump<N>`、`tls`（对应 `secrets.rs` 的 `<id>`、`<id>#ssh`、`<id>#jump<N>`、`<id>#tls`）。主机名、用户名也在密文里。
- 密钥：Argon2id(口令, salt) 派生 48 字节，前 32 字节是 AES-256 密钥，后 16 字节就是 `check`。口令不对时 `check` 对不上，报“口令不对”（`CONN_FILE_BAD_PASSPHRASE`）；`check` 对上了但 GCM 认证失败，说明内容被改过（`CONN_FILE_TAMPERED`）。文件头重新序列化后作为 GCM 的关联数据，改文件头里任何一项（包括 KDF 参数）也会认证失败。`check` 是 Argon2id 的输出，不比密钥本身泄露更多。
- 参数：默认 64 MiB、3 遍、4 路（RFC 9106 给内存受限场景的推荐值），开发机（M5 Pro）上导出 7 个连接连同 Argon2id 共约 0.11 秒（tests/conn_transfer.rs 打印）；单元测试用 64 KiB / 1 遍。读文件时参数限制在 1–16 路、1–32 遍、内存不超过 1 GiB，做坏的文件头不能把内存吃光。文件大于 16 MiB 直接拒绝。
- 版本：`version` 不是 1、或者 `kdf` / `cipher` 不认识，报 `CONN_FILE_VERSION`（版本更高时提示先更新应用）。不是 JSON、没有 `format` 报 `CONN_FILE_INVALID`。
- 清零：口令（`Zeroizing<String>` 进命令，用完清零）、派生的 48 字节、明文 JSON（一次分配到最终大小，不留下扩容时的旧缓冲区）、解开的 `secrets`（`SecretMap` 的 Drop）都会清零。JS 那边的口令只在对话框的 state 里，导出后置空。
- 依赖：`argon2` 和 `aes-gcm`（RustCrypto），关掉默认 feature；ssh-key 和 pkcs5 已经把它们带进了依赖树，所以几乎不增加体积。

**导出什么**：选中连接的配置；“包含密码”时，加上存储里实际有的密码（`connect::slot::wanted` 列出这个连接会用到的槽位，只读这些；只在这次运行里输入、没保存的不导出）；这些连接的 SSH 服务器和跳板机在**应用自己的** known_hosts 里记的指纹（`~/.ssh/known_hosts` 不读不写，那边有的新机器上也会有）。私钥、证书、SQLite 文件只有路径。历史、收藏、ER 图布局不导出。勾了“包含虚拟关系”时，每个连接带上它的虚拟关系和忽略的建议（`connections[].virtualRelations`，键是库名，值是 `{relations, dismissed}`，加密时在密文里）；导入时按连接写进 virtual_relations.json（跳过的连接不写；“覆盖”时合并进本机那个连接已有的，“两个都留”跟着新 id），和其他写入一起全有或全无。

**导入**：

- 预览：每个连接的名字、类型、地址、经哪些 SSH 主机、带几个密码；和已有连接 id 相同或名字相同的标冲突（设置完全一样的另外标出）；路径在这台机器上找不到的文件（SQLite 文件；启用 SSH 时私钥认证的私钥；TLS 开着时的 CA、证书、私钥）。
- 冲突默认“跳过”。“覆盖”保留本机的 id（标签页、历史还对得上），配置换成文件里的；文件加密时密码也完全换成文件里的，文件没加密时保留还在用的密码、删掉不再用的槽位。“两个都留”：id 被占用就换新 id，名字被占用就改成“名字 (2)”“名字 (3)”。没有冲突的保留原 id。
- 写入顺序：密码（一次写入，`Secrets::update_with_undo` 返回撤销用的改动）→ connections.json（`ConfigStore::replace_all`，先核对连接列表还是预览时的样子，否则报“连接列表刚刚被修改过”）→ 应用 known_hosts（临时文件 + rename）。后面一步失败就撤销前面的，所以要么全部导入，要么什么都没变；失败后同一个 token 还能再试，不用重新输口令。
- 主机指纹：本机没有记录的加进去；已经一样的跳过；本机记着另一个指纹（或吊销了）的不动，在结果里列出来，连接时照常警告。
- 被覆盖的连接：先问是否断开（和保存连接设置一样），导入后断开、忘掉这次运行里输入过的密码。
- 缺的文件：导入后 `connection_missing_files` 在启动、重新读取连接、窗口重新获得焦点时检查一遍，侧栏连接名后显示 ⚠，点它打开编辑连接、切到对应标签；编辑连接对话框顶部列出找不到的文件（`missing_files_of`，随路径修改防抖重查）。

**为什么不导出收藏**：收藏里的语句和连接 id 绑在一起（或者按数据库类型通用），换了机器后多数还能用，但收藏本身已经有自己的导出 / 导入（收藏面板 › 导出），格式简单，也不含敏感信息；放进 .dbconn 会让一个只想搬连接的文件变大、还要处理收藏的重名。需要时两个文件各导一次即可。

## 1.0.0：启动、按需加载、关联行、格式化

```
启动：main ─► 插件 ─► 建窗口（隐藏，底色按系统深浅色 set_background）─► 页面脚本 ─► React 第一次渲染提交 ─► show
                                                                         （不等 requestAnimationFrame）
主包：App、侧栏、标签栏、对话框入口 ── React.lazy ──► QueryTabView / TableTabView / CollectionView / MongoQueryView /
                                                       RedisKeyView / RedisConsoleView（各自再带 SqlEditor、表格）
JOIN 补全 / 跳到关联行：stores/connections.loadLinks(conn, db) ──er_links──► commands/er.rs ──► er::read + 虚拟关系 ──► er::links
                         （按连接 + 库缓存，刷新库、改了虚拟关系时清掉）──► lib/sqlJoin.ts、lib/fkJump.ts
```

- **启动**：原来窗口先隐藏，前端在 `requestAnimationFrame` 回调里才调 `show`；WebKit 不给隐藏的窗口跑帧，所以每次都等 3 秒的兜底。现在 `App.tsx` 在第一次渲染进了 DOM 之后直接调 `show`。窗口底色（`--background` 的值）在 Rust 里按主题先设好，主题变了跟着变，所以显示时不闪白。原生菜单在 `Builder::menu` 里只建一次。
- **按需加载**：查询、表数据、MongoDB、Redis 标签页从主包里拿出来，主包从 1.5 MB 变成约 0.6 MB（未压缩）。SQL 编辑器（CodeMirror 和各方言）和表格（Glide Data Grid）分别是单独的文件，第一个用到它们的标签页打开时加载，之后共用。主包里还要用到的一点点表格知识（哪个元素是编辑框）放在 `components/grid/fields.ts`。后台标签页仍是 `visibility: hidden`（保留滚动位置、编辑状态和 CodeMirror 的撤销历史）。
- **全部加载**：`stores/tabs.loadMore(id, all)` 每次向会话要 5 万行，直到读完、到 100 万行，或者按了停止（当前这一批读完后停）。行都在 web view 的内存里，所以有上限。
- **关联行**：`er::links` 复用 ER 图读模型的那几条目录查询（走元数据连接），返回声明的外键，再加上同一对列没有外键的虚拟关系。前端按“连接 + 库”缓存。表格打开时（以及每页数据到了、之前没读到时）读一次，读到后用 `updateCells` 只重画有箭头的列。箭头画在单元格文字的另一侧，点它或 ⌘J 打开目标表的数据标签页并带上筛选（`fkJump.keyFilter`，值按方言加引号）。查询结果里 1.1.0 起也有，见下面 1.1.0 一节。
- **JOIN 补全**：`sqlJoin.ts` 不解析完整 SQL，只用一个认得字符串、注释、引号标识符的小分词器，找出当前语句 FROM / JOIN 里的表和别名，再按 Link 列出能接上的表（别名取表名各个单词的首字母，`order_items` → `oi`，和已有的重了就加数字）。是 CodeMirror 的一个补全源，排在表名补全前面。
- **格式化**：`sql-formatter`（约 88 KB）只在第一次 ⌥⌘L 时加载。逐条格式化，保留语句之间的原文（注释、空行、`DELIMITER`）；带过程体的语句（`BEGIN … END`、`$$`）和格式化器报错的语句原样留着。改动作为一次 `userEvent: "format"` 的事务提交，所以 ⌘Z 一步撤销。
- **量性能**：`DB_CLIENT_TRACE=<文件>` 打开时间线（`src/trace.rs`、`src/lib/trace.ts`），Rust 的启动各阶段和界面的“列表显示”“页显示”“结果显示”、滚动时每秒的帧率都写进去。`Cargo.toml` 的 `relperf` 配置是 release 优化加 debug 断言：用开发版的数据目录和密码文件，量性能时不碰钥匙串和正式版的连接。步骤见 docs/performance.md。

## 1.1.0：危险语句、参数、CTE 补全、多光标、结果钉住和对比

```
⌘↵ ─► stores/tabs.run ──import()──► components/run/runCheck.prepareRun
         │                              ├─ 占位符（设置里能关）：sqlParams.findPlaceholders ─► ParamsDialog ─► bindStatement
         │                              └─ 生产连接或“所有连接都确认”：sqlDanger.findDangers ─► table_row_estimates（统计信息）─► confirmAction
         └─► execute(sql = 驱动的 $n / ?, params, source = 原语句) ─► execute_bound ─► RelationalConnection::execute_params
                                                                   └─► 历史：statement = 原语句，params 单独一列
```

- **危险语句**：在前端判断（`lib/sqlDanger.ts`，用共用的 `sqlTokens.ts` 分词，所以注释、字符串里的 WHERE 不算；子查询里的 WHERE 不是外层的，只认括号深度 0 的）。认的有：没有 WHERE 的 UPDATE / DELETE（含 MySQL 多表 `UPDATE a JOIN b`、`DELETE a FROM …`，PostgreSQL `UPDATE … FROM`、`DELETE … USING`，SQLite `UPDATE OR …`）、WHERE 恒为真（`1=1`、`true`、`'a'='a'`、`x = x`、`LIKE '%'`、OR 里有一项恒真、`NOT false`）、TRUNCATE、DROP TABLE / DATABASE / SCHEMA（不含 TEMPORARY、INDEX、VIEW）。WITH 里的 CTE 体也查（PostgreSQL 的 data-modifying CTE），`EXPLAIN ANALYZE` 也算（它会真的执行）。一次执行多条时全部列出来、确认一次。行数用统计信息估（PostgreSQL `reltuples`、MySQL `TABLE_ROWS`、SQLite `sqlite_stat1`），1.5 秒拿不到就不写，绝不 `COUNT(*)`。MongoDB（`check_statement`）和 Redis（`check_command`）在 Rust 里判断，返回原因，前端用同一个确认框；非生产连接以前一律确认，现在和 SQL 一样只在生产或打开设置时确认。
- **参数**：占位符在前端找（`sqlParams.findPlaceholders`），按方言：MySQL / SQLite `:name`、`?`，PostgreSQL `:name`、`$1`（`?` 是 jsonb 运算符）；`::type`、`:=`、`@var`、`$$` 体、字符串和注释里的不算；`PREPARE`、`CREATE FUNCTION` 这类语句整条跳过。执行时改写成驱动的写法（PostgreSQL 同名的用同一个 `$n`，MySQL / SQLite 每处一个 `?`），值走驱动的参数绑定：PostgreSQL `prepare` + `query_raw`（类型推不出来时按值的类型 `prepare_typed` 重试，结果按二进制格式解码成和文本协议一样的字符串，`drivers/pg_binary.rs`），MySQL `exec_iter`（二进制协议，`Res::Bin`），SQLite `params_from_iter`。“加载更多”沿用同一个游标 / 预备语句。数字能放进 i64 的按整数，其余 PostgreSQL 按文本（让服务器按列类型解析，不丢位数）、MySQL / SQLite 按 double；布尔 PostgreSQL 是 `true/false`，其余 1 / 0。带参数的结果不能“重新执行导出全部”。上次的值按“连接 + 名字”存在 localStorage（`param-values:<连接 id>`，删连接时清掉）。
- **结果里的关联行**：`result_edit::analyze` 的每个来源多了 `certain`：普通表、不是视图、计划里正好读了一次（MySQL 有 org_table 时总是确定）。`QueryResultGrid` 只对 `certain` 来源的列找 Link（按来源所在的库各读一次 `loadLinks`），值取同一来源的列；判断不了的列没有箭头。
- **CTE / 子查询补全**：`sqlScope.ts` 只对当前语句分词（语句切分已缓存），找出包住光标的各层括号，从外到内收集 WITH 定义，从内到外找 `限定名.` 指的 FROM 项：CTE（显式列表优先，否则第一个 SELECT 的列；递归 CTE 自然就是第一个 SELECT）、派生表（`(…) s(a, b)` 的列表优先）、表（补全用的表结构）。`SELECT *` / `t.*` 递归展开，引用自己的会被挡住不死循环。返回的选项和 lang-sql 的列补全同形，同名不会出现两次。2000 行的一条语句约 5 ms。
- **多光标**：`SqlEditor.multiCursor()`（Mongo 编辑器也用）：`allowMultipleSelections`、`rectangularSelection`（⌥ 拖）、`crosshairCursor`（按住 ⌥ 时十字光标）。CodeMirror 默认键里已有 ⌥⌘↑/↓、⌘D、⇧⌘L，但多选区没开所以以前不起作用。编辑菜单里的四项走 `runCommand`：`shortcutFor` 认出键，`App` 只在焦点在编辑器里时拦下（同一个键菜单和 web view 都会收到，150 ms 去重），再交给注册了的编辑器（`registerEditor`，按 `.cm-editor` 元素）。⌘D 在数据菜单里是“复制行”，所以菜单里“选中下一个相同的词”用 ⌃G（DataGrip 的键），编辑器里 ⌘D 照旧。
- **钉住和对比**：钉住把结果从 `results` 挪到 `pinned`（只读快照，没读完的只留已加载的行），再执行只替换 `results`。对比在前端做（`lib/resultDiff.ts`）：两边的列按名字配对，按配对列（或整行）建 Map，重复的按先后配对、计数；值的规范化和数据对比一样（数字按值不丢位数、布尔、JSON 键顺序、日期的 `T`、NULL ≠ `''`）。每 12 ms 让出一次主线程，10 万对 10 万约 0.13–0.16 秒。表格是从数据对比里拆出来的 `DiffGrid`。

## 1.3.0：图表

```
QueryTabView / MongoQueryView / TableTabView / CollectionView
  └─ ChartToggle（表格 / 图表，⌥⌘C 经 registerChartToggle）
       └─ lazy.tsx：LazyChart ──import()──► components/chart/ChartView.tsx
                                               ├─ lib/chart/data.ts   classify → resolveSpec / autoSpec → build（Float64Array 列、聚合、分桶、前 N 个、LTTB）
                                               ├─ lib/chart/format.ts  数字 / 时间的解析和刻度
                                               └─ components/chart/draw.ts  drawChart(Painter)：CanvasPainter（屏幕、PNG）/ SvgPainter（SVG）
图表设置：stores/tabs 里每个标签页 charts[结果键]（r<i>、p:<钉住 id>、t）─► lib/chartState（按需加载）─► 收藏的 chart 字段（favorites.json）
```

- **为什么自己画**：要的图只有七种，ECharts 完整包约 1 MB（gzip 约 330 kB），按需只引入这几种图和 canvas 渲染也有 gzip 100 多 kB，还要再适配深浅色和导出；自己写的数据整理 + 画图一起 57 kB（gzip 21.5 kB），而且屏幕、PNG、SVG 走同一个 `drawChart`，导出的图和看到的一样。整个图表在一个按需加载的文件里；主脚本里只有切换按钮、`lazy.tsx` 和标签页上的状态。
- **列的类型**：先看驱动给的列类型（`ValueKind`、类型名），再抽样看值（前 32 行和均匀取的 32 行）：时间、数值、分类。数值按类型决定格式（整数、DECIMAL 的小数位）。时间一律解析成“墙上时间”的毫秒数（按 UTC 取年月日），带时区的值按这一列第一个值的时区换算，所以分桶、刻度和显示都不受本机时区和夏令时影响。驱动给的各种写法由 `src-tauri/tests/chart_values.rs` 在真库上检查，结果写进 `target/chart-fixtures/` 给 vitest 画。
- **自动选图**：`autoSpec`：时间 + 数值 → 折线（再加最多 3 列量级相近的数值列，差 10 倍以上的不加，免得一条线压扁另一条）；同一时间有多行、只有一列数值时，找一列取值不超过 8 个的分类作分组；分类 + 数值 → 柱；两列数值 → 散点；只有分类或时间 → 计数。分组的顺序按名字排（`Intl.Collator`，数字按大小），颜色跟着名字走，不跟着行的顺序变。
- **整理数据**：`build` 一遍扫描：X 和每个 Y 先转成 `Float64Array`（按结果对象缓存，换图类型、改设置不再解析），同一个 X（和分组）的值进同一个累加器（和、个数、最小、最大），分桶在这之前把时间截到桶的开始（周从周一算）。柱和饼图按合计排出前 N 个，其余合并进“其他”；分组超过 8 个也一样。折线超过 4000 个点用 LTTB 抽样，并保证每段的最大值和最小值在里面；放大时只对放大的范围重新抽样。10 万行两列 11–17 ms。
- **画**：`Painter` 只有几个方法（矩形、折线、带状区域、点、线、文字、环形扇区、裁剪），canvas 和 SVG 各实现一遍。`drawChart` 返回这次画的比例尺、柱的位置和饼的角度（`Frame`），悬停直接用它换算，不再单独排版。屏幕上的图例是 HTML（点了隐藏 / 显示），导出时画进图里。拖动放大时只重画，不重新整理数据（每次重画 2–4 ms）；松手后按新范围重新抽样一次。
- **设置存在哪**：每个标签页的 `charts` 按结果键存 `{ show, spec }`，结果换了但列还对得上时继续用；收藏执行时按规范化后的语句（空白合并、去掉末尾分号）和连接找到收藏，把它的 chart 带进标签页；图表设置改了 500 ms 后写回那条收藏。Rust 端收藏只多一个可选的 `chart` 字段（原样存 JSON），旧的收藏文件照样读。
- **表格命令不挡编辑器**：结果表格以前用 `registerTabActions` 注册自己的命令，会把查询标签页编辑器注册的“当前语句”“执行”等覆盖掉（所以在结果表格有焦点后 ⇧⌘D 收藏到的是空语句）。现在表格用 `registerGridActions`，两者合并（`lib/tabActions.test.ts`）。

## 1.4.0：生成测试数据

```
侧栏右键 / 菜单「文件 › 生成测试数据…」/ ⌘K ─► stores/transfers.openDatagen(target)
  └─ TransferHost ──lazy──► components/datagen/DatagenDialog ─► SqlDatagen / MongoDatagen / RedisDatagen
        ├─ datagen_plan（表结构 + 建议）、datagen_preview（前 20 行，不写库）、datagen_prefs_get / save
        └─ datagen_sql_start / datagen_mongo_start / datagen_redis_start ─► commands/datagen.rs
              guard()：生产连接直接拒绝（前端的菜单项变灰只是提示）
              └─ transfer 的 Job（spawn / 停止 / transfer://progress、transfer://done，和导入导出同一个任务面板）
                   生成线程 ──mpsc(2) 批──► 写入：PG COPY / MySQL 多行 INSERT / SQLite 预编译语句（同一个事务）
```

- **可重复**：一个种子派生每张表、每列的随机流（wyrand + splitmix），同样的种子和设置得到同样的行；预览就是正式生成的前 20 行。
- **唯一不重复、不占内存**：唯一列和主键不记已经生成过的值。每个生成器知道自己能产生多少个不同的值（`capacity`）和第 n 个值是什么（`nth`），用种子决定的 Feistel 置换把行号打乱成 0..capacity 里不重复的序号。几列的联合唯一键用混合进制把各列的序号拼起来。值不够时报错，写明是哪一列、最多能有多少个不同的值。表里已有的值：先读出唯一列现有的值（最多 100 万个），生成时跳过它们；没读到的值真撞上时走下面的“出错的行”。
- **外键**：选了几张表时按外键排序，被引用的表先生成；外键列从被引用表随机取已有的值（先读出被引用列不同的值，最多 100 万个；预览只读 1 万个）。
- **类型和约束**：按列的类型限制长度、精度和范围（VARCHAR(n) 按字符算，DECIMAL(p,s)、TINYINT UNSIGNED 等），ENUM、PostgreSQL enum 类型和 `CHECK (x IN (...))` 变成“从列表中选”，`CHECK (x >= a AND x < b)` 收窄数字范围。自增、identity、生成列默认跳过；有默认值的列可以选“用默认值”（不写这一列）。
- **出错的行**：每批在一个 SAVEPOINT 里写，失败时退回这一批再一行一行写，找出被拒绝的行；“停止”时写明第几行、哪个值、数据库的原话并全部回滚，“跳过这一行”时不写它、最后列出前几条原因。
- **提交方式**：默认全部在一个事务里（停止或出错就回滚，表没有变化）；“每批提交一次”时已提交的批次保留。总行数到 100 万时提示改成每批提交。
- **速度和内存**：行一批一批产生、写完就丢，内存不随行数增长。100 万行、10 列、一个唯一索引和一个外键（release，单独进程）：PostgreSQL 7.99 s、峰值 RSS 37 MiB；MySQL 7.99 s、70 MiB；SQLite 4.93 s、31 MiB（200 万行 11.57 s、31 MiB）。
- **MongoDB**：模板是 JSON，值写成占位符 `"{{int 18 70 null=0.1}}"`，数组写成 `{"$array": [最少, 最多], "of": …}`；“从现有文档推断”抽样 200 个文档，按每个字段的类型、取值和长度写出模板。`_id` 用一段连续的 ObjectId（时间戳 + 进程和次数混出来的随机部分），停止或失败时按这个范围删掉这次插入的文档。
- **Redis**：key 模式 `user:{seq}` / `{uuid}` / `{rand}`，值用同样的占位符（hash / stream 可以写 JSON 对象作字段）。写入复用 key 导入的 `restore_keys`：集群上按槽位分到各个主节点，每个节点一个管道。
- **记住的设置**：`datagen.json`，键是 `连接 id ␟ 库 ␟ schema ␟ 表`（Mongo、Redis 各自的形式）。SQL 表只记用户改过的列（和建议不同的生成器或 NULL 比例），没改的列以后跟着新的建议走。

## 1.5.0：用户和权限

```
侧栏右键 / 菜单「工具 › 用户和权限」⌥⌘U / ⌘K ─► stores/tabs.openUsers(connId)（每个连接一个标签页，SQLite 不显示入口）
  └─ lazy ──► components/users/UsersTabView ─┬─ 左：用户 / 角色列表（按需绘制，自然顺序）
                                             ├─ 右：基本信息 / 角色·成员 / 权限（PrivilegeMatrix）/ 实际权限
                                             └─ dialogs.tsx：新建、删除确认、预览 SQL、执行确认（生产输入库名）、结果、ACL SAVE、随机密码
     users_list / users_catalog / users_columns / users_effective ─► commands/users.rs ─► users::{pg,mysql,mongo,redis}
     lib/users.ts 的 Pending（攒着的改动）──toChanges()──► Change[] ──users_plan──► Plan（语句 + 遮盖后的文本）
                                                       └──users_apply──► 逐条执行，返回每条（每个节点）的结果 ─► rebase() 留下没执行的
```

- **改动怎么攒**：前端只记“和服务器上不一样的地方”（属性、密码、成员、每个格子的新状态、默认权限、删除）。格子有三种状态：没有、已授予、可以转授；`grantOption` 决定能不能有第三种（PostgreSQL 每项权限各自有，MySQL 是单独的 GRANT OPTION 列，MongoDB 没有）。`toChanges` 把它们变成后端的 `Change`（serde `tag = "op"`）；PostgreSQL 一个 schema 里全部表 / 视图（或序列）同一项权限都改了时合成一句 `ON ALL TABLES IN SCHEMA`；1.6.1 起函数和存储过程也合成（`ALL FUNCTIONS IN SCHEMA` 只管函数、聚合、窗口函数，存储过程单独是 `ALL PROCEDURES IN SCHEMA`，所以按“族”分开算，重载按参数区分）。目录里属于扩展的函数不进矩阵，但 ALL FUNCTIONS 会把它们也授了，所以后端在 `ObjectCatalog.unlisted_routines` 里报每个 schema 有几个这样的函数 / 存储过程，有的话那个 schema 不合并，逐个授，绝不多授。合并后预览里写明“合并成 … 里所有函数”。`changeCountText` 统一“改动”的说法：改动是合并后的条数，勾选数不同时在括号里写出来。改名（`op: rename`）排在授权之后、删除之前，改名之后的语句仍用旧名字生成会出错，所以一批里的改名永远最后执行。执行到一半失败时 `rebase` 按成功的步骤把已执行的从 Pending 里拿掉。
- **执行**：PostgreSQL 全部语句在一个事务里（跨库的授权在一条连到那个库的临时连接上，也是一个事务）；MySQL 的账号语句会隐式提交，MongoDB 和 Redis 也没有事务，所以逐条执行、出错就停，结果里写明哪些执行了、哪条失败、哪些没执行。执行前的确认复用已有的风险确认和生产库确认（输入库名，没有库名时输入连接名）。
- **密码**：只在 `Change` 里出现，计划和执行完就丢，不写任何文件。PostgreSQL 在本地算好 SCRAM-SHA-256 校验值（`postgres-protocol`）再发 `PASSWORD 'SCRAM-SHA-256$…'`；Redis 发 `#<sha256>`（`sha2`）；MySQL 和 MongoDB 只能发原文，但显示的语句、查询历史（`store::redact`）和错误信息（`scrub_error` 把这次所有的密码换成 `***`）里都看不到。随机密码在前端用 `crypto.getRandomValues` 生成。
- **实际权限**：每个库各自算——PostgreSQL 沿着 `pg_auth_members` 走（INHERIT / NOINHERIT、多层路径），加上 PUBLIC 和属主；MySQL 合并全局 / 库 / 表 / 列 / 存储过程各级和激活的角色（默认角色，`activate_all_roles_on_login`），没激活的角色单列；MongoDB 用 `usersInfo` / `rolesInfo` 的 `showPrivileges`，再按角色的继承关系标出来源；Redis 把 ACL 规则按顺序套到 `ACL CAT` 的每个类别上，算出允许的命令。每一项权限带一组来源（直接、角色路径、PUBLIC、属主）。
- **权限不够**：`list` 先查当前账号能做什么（`Caps`），缺的写成一条说明（缺哪个权限）；页面变成只读，后端的 plan / apply 也拒绝。看不到其他账号时（MySQL 没有读 mysql 库的权限）只列出自己。
- **Redis 集群和哨兵**：ACL 属于每个节点。集群时用已有的集群连接找出全部节点（主和副本），每条 `ACL SETUSER` 在每个节点上执行，结果按节点（按地址排序）列出；读取时比较各节点的 ACL，不一致时提示以哪个节点为准。哨兵时 ACL 同样不随主从复制同步（1.6.1 在 Redis 7.4 上试过：主节点 `ACL SETUSER` 之后副本的 `ACL LIST` 里没有），所以改动应用到主节点和 `SENTINEL REPLICAS` 列出的每个副本（`sentinel::open_node`，3 秒超时，用数据库密码登录）；预览列出节点，结果按节点显示。连不上的节点（集群里 fail 标记或连接出错、哨兵里副本连不上）不再悄悄跳过，记在 `RedisTarget.unreachable`，预览和结果里都明确报出来，对应的步骤记为失败。`ACL SAVE` 也按节点：没配 aclfile 的节点报 `NO_ACLFILE`（改动重启后会丢），不会假装保存了。服务器配置了 `aclfile` 时（`CONFIG GET aclfile`）执行后问要不要 `ACL SAVE`。
- **大列表**：用户列表和矩阵自己算可见的行（和表格一样只画看得见的），对象超过 400 个时各组默认折叠。对象和用户按“自然顺序”排（`Intl.Collator` numeric：t2 在 t10 前面）。列表底部和矩阵工具栏上写着服务器读取的时间和显示出来的时间（等 `requestAnimationFrame` 之后再量），500 个角色、5000 张表时 dev 版列表 36 ms、矩阵 171 ms。
- **标签页工具栏**（`components/ui/toolbar.tsx`，所有标签页共用）：工具栏量自己的宽度，放不下时按步骤让位——1 缩短文字（`TbAlt` / `TbHide`，生产环境 → 生产），2 次要按钮只留图标（`TbText`，文字变成只给读屏用），3 主要按钮也只留图标、间距变小，4 换行（`TbGroup` 里的按钮一起换）。每次尺寸或内容变化（ResizeObserver + MutationObserver，合并到一帧）从第 0 步试起，取第一个放得下的；`data-tb-keep` 的名字被截到 240 px 以下也算放不下，所以先收按钮、后截名字。步骤写在 `data-tb1..4` 属性上，子元素用 `group-data-[tbN]/tb:` 变体响应，不用容器查询（`container-type` 会让 `fixed` 的下拉菜单以工具栏为参照、被裁掉）。整行 `white-space: nowrap`，中文标签不会被挤成一字一行。
- **按需加载**：整个页面在 `UsersTabView` 一个文件里（92.43 kB，gzip 26.67 kB）；主脚本只有菜单、命令、标签页和入口（566.80 → 568.82 kB）。

## 1.6.0：定时任务

```
菜单「工具 › 定时任务…」⌥⌘J / ⌘K ─► stores/tabs.openSchedules()（一个标签页）
  └─ lazy ──► components/schedule/SchedulesTabView ─┬─ 左：任务列表（开关、下次运行、上次结果、生产 / 危险 / 待确认标记）
                                                    ├─ 右：任务详情、立即运行 / 停止 / 编辑 / 复制 / 删除、运行记录
                                                    └─ TaskEditor：连接、要做的事、时间（接下来 5 次）、文件夹、文件名、保留
  主包：stores/schedule.ts（事件）、components/schedule/ScheduleChip（状态栏）、MissedDialog（lazy，错过的运行）
  schedule_* ─► commands/schedule.rs ─► schedule::engine::Scheduler ─► schedule::run::execute
                                          │                             ├─ 备份：transfer::dump / Mongo 导出 / transfer::redis（DUMP）
                                          │                             ├─ 执行脚本：transfer::sqlfile
                                          │                             └─ 导出：transfer::export（Source::Query）
                                          └─ 唤醒：Notify（任务改动）、NSWorkspaceDidWake / 系统时钟 / 时区变化
```

- **不轮询**：调度器是一个 tokio 任务，算出所有启用任务里最早的下一次运行时间，`sleep` 到那一刻（最多 15 分钟醒一次，防止睡眠后时钟漂移），任务改动、电脑醒来、系统时间或时区变化时立刻重算。没有每秒的计时器，界面也不轮询（状态栏的“正在运行”靠 `schedule://progress` 事件）。
- **时间**：本地时区用 libc 的 `localtime_r`（`tm_gmtoff`，先 `tzset` 以跟上时区变化）。每天 / 每周 / 每月都编译成 cron（`CronSpec`，分、时、日、月、周的位图，日和周都限定时按 Vixie cron 取“或”）。本地时间换成 UTC：春季跳过的时刻（02:30 不存在）在跳过之后那一刻运行；秋季重复的时刻只在第一次运行。“每 N 分钟 / 小时”是绝对间隔，从任务的锚点（新建时是当天 00:00）数起，不受夏令时影响。单元测试用假时区表（纽约、悉尼、豪勋爵岛的半小时夏令时）和假时钟，不真的等。
- **错过的运行**：每个任务记着“已经处理到哪一刻”（cursor）。启动或醒来时 `due()` 数出 cursor 到现在之间应该运行几次（超过 90 秒的算错过，最多数到 10000），按设置问（每个任务一行，勾选补跑）、自动补跑一次或只记录。错过的次数记进运行记录。
- **一次只跑一个**：同一个任务上一次还没完时，到点的这一次记为“跳过”。手动“立即运行”同样。每个任务最多留 200 条运行记录、5000 条输出文件记录（schedules/<id>.json，写临时文件再改名；坏了的文件改名为 .bak 再从空的开始）。
- **文件**：先写到同一文件夹里的隐藏临时文件（`.名字.xxxx.part`），需要时 gzip（flate2），`sync_all` 后改名；失败、停止或程序退出（`Pending` 的 Drop）时删掉临时文件，所以半个文件不会算成功。开始前和写入出错时检查剩余空间（`statvfs`，少于 16 MiB 或 ENOSPC 报“磁盘空间不足”）。目标文件已经存在、又不是这个任务写的，就报错，不覆盖。
- **保留规则**：只看这个任务自己记录的输出文件；删除前再确认是普通文件（不是链接）、就在输出文件夹里（规范化路径比较）、名字符合当前模板；最新一次的文件永远不删。文件夹里别的文件不碰。
- **密码**：运行时只用钥匙串里保存的密码（`AppState::open_saved`），不用这次运行里手输的；没保存密码的连接（SQLite 除外）不能建任务。错误信息先把这些密码替换成 `***`（`run::scrub`）再过 `redact`，运行记录和日志里没有密码。任务设置（schedules.json）里没有密码；.dbconn 导出不含任务。
- **生产连接上的脚本**：保存时前端用和执行语句一样的危险语句检查（`lib/scheduleScript.ts` → `sqlDanger`），有危险语句要输入库名；保存脚本内容的 SHA-256（`confirmed_hash`）。每次运行前重新算，变了就不运行（状态“未运行”，错误码 SCRIPT_CHANGED），列表里标“脚本改过，待确认”，重新确认时再检查一遍。
- **窗口和退出**：有启用的任务时，关窗口只是隐藏（`prevent_close` + `hide`），点 Dock 图标（`RunEvent::Reopen`）再显示；没有启用的任务时和以前一样。⌘Q 时如果有任务在跑，先显示窗口、问一句，停止后再退出（`must_confirm_quit` 也数正在运行的任务）。
- **通知**：失败时用 UNUserNotificationCenter（objc2 + block2，不加 Tauri 插件）。只有打包的 .app 才发（开发版没有 bundle identifier，系统不让发，界面里状态栏照样提示）。第一次发时 macOS 问是否允许。设置里可以关掉。1.6.1：启动时装一个 delegate（`userNotificationCenter:willPresentNotification:`，返回 banner | list | sound），应用在前台时也弹横幅；设置里的「发送测试通知」（`schedule_test_notification`）先读授权状态，没决定时请求授权，发出后再查通知中心里有没有，回报 delivered / sent / notListed / denied / unbundled / error 和当时的设置，前端（`lib/notifyTest.ts`）照实说，被拒绝时给「打开系统设置 › 通知」（`x-apple.systempreferences:com.apple.Notifications-Settings.extension?id=<bundle id>`）。验证时发现：从 /private/tmp 这种位置打开的 .app，`requestAuthorization` 直接返回“Notifications are not allowed for this application”，也不弹授权提示；放到 ~/Applications 里就正常——和 ad-hoc 签名无关。共享屏幕或开着专注模式时，macOS 把横幅静音（日志里是 `muted by display state (displayShared)`），通知只进通知中心。
- **按需加载**：面板和编辑器在 `SchedulesTabView` 一个文件里，帮助函数在 `scheduleText`，错过运行的对话框单独一个文件；主脚本只有状态栏的小标记、事件、命令、菜单项。

## 1.7.0：AI agent（MCP）

```
Claude Code / Cursor / Codex ─stdio─► db-client --mcp（agent/shim.rs，main.rs 里在 Tauri 之前分流，不建窗口）
                                        │ stdin/stdout ⇄ Unix socket，不读配置、不碰钥匙串（1.18.0 起按行转发，见「AI 工具的连接」）
                                        │ 应用没开：open -g -j -a <.app> --args --agent-background，等 socket 出现（最多 25 秒）
                                        │ 总开关关着 / 起不来：自己当一个只有 db_client_status 工具的 MCP 服务，告诉 agent 请主人做什么
                                        ▼
应用进程  <数据目录>/agent/mcp.sock（目录 0700，socket 0600，getpeereid 同一个 uid）
  agent/server.rs  rmcp ServerHandler：每个连接一个 Session（客户端名字、版本），tools/list 按级别过滤，级别变化时 notify_tool_list_changed
  agent/mod.rs     Agent::call：暂停 / 级别 / 连接检查 → 分派 → 每次都写 agent/activity.sqlite（30 天或 10,000 条）→ 事件
    ├─ sqltools.rs   结构、sample_rows、run_query（PG BEGIN READ ONLY + SET LOCAL statement_timeout；MySQL max_execution_time + START TRANSACTION READ ONLY；MariaDB 会话只读 + max_statement_time，见下面「MariaDB」；SQLite open_agent）
    ├─ mongotools.rs 只放行读操作，maxTimeMS，敏感字段打码、引用敏感字段的聚合拒绝；管道只许名单里的阶段，不读 admin / local / config
    ├─ mongoviews.rs 读之前查出哪些名字是视图，沿 viewOn 展开，按底下集合的敏感字段和系统集合规则判断
    ├─ redistools.rs COMMAND INFO 的 readonly 标记（按服务器缓存）+ 黑名单，模块命令只认名单；敏感 key 用 COMMAND GETKEYS 判断，说不出读哪些 key 的不执行（「AI 工具的 Redis 命令」）
    ├─ redismodules.rs 模块的读命令执行以前按上限改小条数，或者先问大小
    ├─ approval.rs   request_write：检查 → 估算（试运行回滚 / countDocuments / 会改的 key）→ 弹窗等答复（2 分钟）→ 事务里执行 → 历史
    ├─ account.rs    一键只读账号：生成 users::Change，走 commands::users 的 plan / apply（1.5.0 那一套），密码进 <id>#agent；
    │                 敏感列 → 列级授权（scope / judge / diff），sync_check / sync_plan 比对现有权限
    ├─ guard/        语句检查（sql.rs：切分、关键字和函数；mongo.rs：操作和阶段；redis.rs：命令）
    ├─ sensitive.rs  敏感列规则；结果列来源 → 隐藏
    ├─ derive.rs     从数据库查出敏感列的副本：PG 子表（pg_inherits）、生成列（三种库）、SQLite FTS 和索引
    └─ clients.rs    添加到 Claude Code（claude mcp add --scope user …）、各客户端的配置片段
前端：stores/agent.ts（主包：状态、待批准列表、最近一次调用）、AgentChip（状态栏）；lazy：AgentPopover、ApprovalDialog、AgentActivityTabView、AgentSettings、AgentConnTab
```

- **底线**：密码只在应用进程里。`--mcp` 进程不打开连接配置、钥匙串或开发版的密码文件，连上 socket 前检查 `agent/` 目录和 socket 的属主是自己、目录权限没有给组和其他人（`mode & 0o077 == 0`）。返回给 agent 的错误先替换保存的密码（`safe_error`）。
- **每个连接的权限**：`agent/access.json`（不含密码）：级别、敏感项、专用账号名、不再推荐的列。`effective()` 把生产连接封顶到只读，`validate()` 拒绝把生产连接设成读写——设置命令和每次调用都会检查，前端只是把选项灰掉。连接删除时一起删掉；导入 .dbconn 覆盖连接时保留 `#agent` 密码。
- **连接**：agent 的连接和界面的连接分开（`conns.rs`，按连接 + 库 + 读 / 写分槽），有专用账号时读槽用它登录，写槽（只在审批通过后用）用连接自己的账号。级别降低、暂停、关总开关时全部断开；暂停时正在执行的语句用驱动的 cancel 取消，这样停下的读，AI 工具听到的是主人暂停了（或者关了总开关、降了这个连接的级别），不说超时（服务器对两种情况的说法一样，2.0.0 起按记下的原因说）。三个都是先记下，再断开表里有的连接，所以刚连上的（`Ctx::slot`）和正要执行的批准过的写入（`approval.rs` 的 `may_send`）都先进表、再看一次记下的（1.18.0）：不管主人什么时候按，两边总有一边看得到。`Slot::stoppable` 把“看”和“发出去”放在一步里，发出以后才来的取消会反复发到语句结束，隔 50 毫秒开始，每次加倍，最后每秒一次（MySQL 上每次取消都要新开一条连接）。批准的写入在备份之后、每次尝试都这样看；没有执行就回滚、删掉没用上的备份，告诉 AI 工具“没有执行”。写槽一次只给一个请求用（`Begun` 拿着 `gate`，五种库都是），暂停要等它把 ROLLBACK 或 COMMIT 做完再关连接（最多 5 秒）；事务没有结束就离开的，连接不再用（`abandon`），断开过的重连一次再做，见 [backup.md](backup.md) 14.8。
- **专用账号从别处拿到的权限**（2.0.0，`account::check_session`，`conns.rs` 的 `check`）：读槽用专用账号登录以后、交给调用之前，先在这条连接上查它实际读得到、却不是授给它自己的：PostgreSQL 用 `has_column_privilege`、`has_schema_privilege`（算上 PUBLIC 和继承的角色），减去自己的 ACL；MySQL / MariaDB 看 `information_schema.COLUMNS` 的 `PRIVILEGES` 里有没有 `select`（只有 INSERT / UPDATE 的不算），减去 `*_PRIVILEGES` 里自己的授权，范围是它看得到的所有库，系统库除外。只查标了敏感的表（标记的和 `derive` 推出来的）和视图。读得到敏感列，或者读得到可能读敏感列的视图（PostgreSQL 按 `judge`，也算调用 SECURITY DEFINER 函数的视图；MySQL / MariaDB 上专用账号看不到视图定义，哪个视图都算），就拒绝、关掉这个槽，写明来源：mandatory / 默认角色、别的角色、PUBLIC、表的所有者、继承的角色，都不是时说“服务器上别的授权”（比如 MySQL、MariaDB 匿名用户对库的授权，对所有账号都生效；MySQL 8 上有角色生效时它不生效，AI 工具也不能发 `SET ROLE`）。核对结果按这次调用的敏感标记记在槽上，标记变了或者过了 10 分钟，下一次用之前再查；15 秒内查不完也拒绝，说明是核对没做完。没有标记不查。`sync_check` 也用专用账号开一条连接查一次，结果放进 notes，「AI agent」页当场显示。直接授给专用账号自己的多余权限不算，交给同步：`pg_have` 只读专用账号自己的 ACL（以前用 `has_table_privilege`，经 PUBLIC 读得到的同步撤不掉，页面一直说要同步）。在 3 万张表的库上，核对在 MySQL 5.7 上要约 1 秒。
- **只读的两层**：先过语句检查（一条语句、只读函数、禁用的函数和子句，比如 `pg_read_file`、`INTO OUTFILE`、`FOR UPDATE`；MySQL 的语句按四种引号读法——反斜杠转不转义 × `ANSI_QUOTES`——切出来的词必须完全一样，`guard::sql::mysql_same_every_reading`，否则不执行，后面所有按词的判断因此只看一种读法也可靠），再在数据库的只读机制里执行。数据库那层不依赖检查：PostgreSQL 的只读事务拒绝任何写和 `nextval`，MySQL 的只读事务拒绝写（MariaDB 的读连接整个会话也设成只读），SQLite 的连接是 `SQLITE_OPEN_READONLY` + `query_only` + authorizer（默认拒绝，只放行读、少数函数和 PRAGMA），MongoDB 只调用读的 API。集成测试每种库 10 条以上真实的绕过尝试（多语句、注释、大小写、字符串里藏分号、CTE 里的 DELETE、`set_config`、`SELECT INTO`、`DO`、`COPY`、`LOAD_FILE`、`$out`、`$where`、`EVAL`、`FLUSHALL`…），跑完核对数据没变。
- **敏感列**：PostgreSQL 用结果列的表 OID + attnum，MySQL 用 org_table / org_name（派生表、CTE 的列不是真实的表列，先去 information_schema.COLUMNS 核对，对不上就算“来源不明”），SQLite 用 `sqlite3_column_table_name` 这类来源信息。来源不明的列按自己的表达式判断（`sensitive::hidden_columns`）：用到敏感名（含别名）或带敏感列的表的整行才隐藏，`count(*)`、窗口函数、EXPLAIN 不隐藏，UNION 按位置。位置规则（`sensitive::check_positions`，按词法单元判断）：先 `sensitive::expand` 把敏感表达式的输出别名加进敏感名（不动点），然后敏感列名（同名的列不分表）和带敏感列的表的整行引用只能作为最外层 select 列表里的普通项，或者在 `IS [NOT] NULL` 前面；其他位置、涉及带敏感列的表的嵌套 `*` / `TABLE`、列别名列表、`NATURAL`、按序号排序都拒绝。这是第二层；第一层在数据库里：SQLite 的 authorizer 对敏感列返回 `SQLITE_IGNORE`（读到 NULL，`conns::sqlite_hidden`；这样的 NULL 没有来源，2.0.0 起驱动在执行前把同一条语句在敏感列可读的 authorizer 下准备一次、不执行，补上结果列的来源，所以经过视图读到的敏感列也标成“已隐藏”，不会被 AI 工具当成空值，`drivers::sqlite::agent_origins`），PostgreSQL / MySQL 的专用账号只有非敏感列的 SELECT（`account::judge` 判断每个表 / 视图能授予什么：PostgreSQL 视图按 pg_depend 的列依赖，MySQL 视图按存好的定义文本；`account::diff` 和现有权限比对出 REVOKE / GRANT，建账号和同步都用它）。用连接自己的账号时只有第二层。敏感标记在用之前按 `derive` 展开（`sqltools::expand_sensitive`，按连接、库、账号和标记缓存 5 秒）：PostgreSQL 的分区和继承子表（`pg_inherits` 递归）、引用了敏感列的生成列（PG `pg_depend` → `pg_attrdef`，MySQL `GENERATION_EXPRESSION`，SQLite `table_xinfo` + 建表语句，不动点）都并进敏感列，语句规则、SQLite authorizer（`conns::sqlite_guard` → `AgentGuard`）和账号授权（`account::scope`）用的是同一份；SQLite 建在敏感数据上的 FTS 表和影子表进 `blocked`（authorizer 返回 DENY，语句规则拒绝），包含敏感列的索引进 `indexes`（拒绝 `INDEXED BY`）。PostgreSQL 有敏感列的 schema 不加默认权限（`account::plan` 去掉、`diff` 撤掉已有的），所以新表等同步；`Agent::needs_sync` 记着哪些连接要同步（每 5 分钟 `sync_scan`、撞到 42501 / 1142 / 1143 时 `sync_check`），进状态事件。有敏感列的连接上错误只回第一行和 SQLSTATE（`sensitive::scrub_error`）。MongoDB 的 filter / sort / projection / 聚合按同样思路检查（`mongo_*_refs`），打码按字段名在任意深度匹配。PostgreSQL 读之前在同一个只读事务里 `EXPLAIN (VERBOSE, FORMAT JSON)`，从计划里取出函数和关系（视图展开后），再用一条查询（`sqltools::pg_calls`）查出语句会经过的自建函数：直接调用的、运算符的 oprcode、计划里出现的类型的 castfunc 和域约束（经 pg_depend）；有 VOLATILE 的就拒绝（`sqltools::pg_read_check`）。
- **列出表结构的语句**（2.0.0，MySQL / MariaDB，`sensitive::describes_structure`）：`SHOW [EXTENDED] [FULL] COLUMNS|FIELDS FROM|IN t [LIKE '模式']` 和 `DESCRIBE|DESC|EXPLAIN t [列名 | '模式']` 的每一行是表结构（列名、类型、默认值、注释），和 describe_table 给的一样，表里有敏感列也全给。`SHOW FULL COLUMNS` 比 describe_table 多两列：Collation，和这次登录对每一列有哪些权限（Privileges，比如 `select,insert,update,references`；MySQL 不列出登录一点权限都没有的列）。说的是账号的权限，不是表里的数据，也照给。MySQL 8.x 从数据字典读这些，不说列从哪里来，以前有标记时整张结果都藏。语句里的表名、库名和 DESCRIBE 后面的列名是名字，不算整行，也不算敏感列的值（以前 `SHOW COLUMNS IN t`、`DESCRIBE t email` 被拒绝）。WHERE 里读敏感列照旧拒绝。测试：`structure_statements_show_every_column_*`（MySQL 8.0、8.4、9.x、5.7，MariaDB 10.11、11.8）、`listing_a_tables_columns_is_its_structure`。
- **MySQL / MariaDB 上的标记按语句读到的库算**（2.0.0，`sqltools::mysql_read_databases`）：一条连接读得到账号能读的所有库，所以标记不只在这一次调用的库里生效（1.18.0 只算这次调用的库）。语句规则（`rules_from`）用的敏感名和表取这些库的标记：这次调用的库、语句里写在 `.` 前面的名字（库名；表名、别名也会算进去，只会多算）、语句经过的视图所在的库和视图定义里写在 `.` 前面的名字（服务器存的定义都带库名）；调用没有库、经过的视图看不到定义（登录没有 SHOW VIEW：2.0.0 起专用账号同步时授 SHOW VIEW，要主人连接用的登录授得了，见「专用账号的 SHOW VIEW」；以前建的同步一次才有）或者读不懂时，所有库的标记都算。结果列照旧按服务器给的来源（库、表、列）比。MySQL 8.0 起，语句经过视图、服务器又要先把行攒起来时（排序的连接、`DISTINCT`、`GROUP BY`、窗口函数、派生表、视图套视图），结果列的来源写成“视图所在的库 + 底下那张表的名字”，那张表可能在别的库：语句经过了视图时，这样的列只要在读到的库里有同名表的这一列标了就算敏感（`column_sources`），视图所在库里同名表的这一列在这样的语句里也一起隐藏（只隐藏，不拒绝）。5.7 和 MariaDB 写的是表自己的库。没写库名的标记在每个库都算：`expand_sensitive` 先在这次的库和标记写明的库里展开（`derive::mysql_in`），语句点到别的库时 `mysql_elsewhere` 再在那些库里展开（先查 `SCHEMATA` 确认库存在，最多 200 个）。同一套用在问答（`mysql_read_sens`；结果发给 AI 时 JSON 值里按敏感名打码，MySQL 上算所有标记）、专用账号的授权（`account::mysql_scope` 把这个库的视图读到的别的库的视图、一直往下（见下一条），一起交给 `judge`，只授这个库的；`judge` 给每个视图加上它定义里那些库的标记，看不到定义的别的库的视图算读了敏感列）、问答的 `sensitive_for` 和「AI agent」页列出的副本（`derived_for`）。比较不分大小写：`lower_case_table_names` 是 0 的服务器上 `M1` 和 `m1` 是两个库，两边都按标记算，只会多藏。别的库里自己的同名列没标的，照旧能读、能筛选。PostgreSQL 一条连接只读一个库，不变。已知的限制：PostgreSQL 的外部表（postgres_fdw 等）读的是别处的表，DBCubby 看不出是哪一张，那边的标记管不到它，外部表和建在它上面的视图照常给 AI 工具；主人要直接在外部表上标记（标在外部表的列上和标在表上一样有效，`tests/agent.rs` 的 `postgres_marked_foreign_tables_are_hidden`），「AI agent」页的敏感列说明里也这样写。SQLite 只读连接的文件：`ATTACH` 语句检查和 authorizer 都拒绝，temp 库是空的、也建不了东西，写了 `main.` / `temp.` 的敏感列照样隐藏。测试：`tests/agent.rs` 的 `mysql_marks_count_in_the_database_read`（5.7、8.4、MariaDB 11.8；连接自己的账号和专用账号；另在 `lower_case_table_names = 1` 的 8.4 上跑过）和 `sqlite_reads_its_own_file_only`，`tests/qa.rs` 的 `mysql_marks_count_in_the_database_read_qa`（5.7、8.4）；MySQL 8 的那种来源：`views_over_another_database_keep_marks_*`（8.0、8.4、9.x、5.7、MariaDB）、`mysql_views_over_another_database_qa`。
- **视图按库和名字对上**（2.0.0，`sqltools::view_refs`）：语句写到的视图按它真正读到的那一个查定义：写了库 / schema 的用那个；没写的，MySQL / MariaDB 用这次调用的库（调用没有库时不分库），PostgreSQL 用 `search_path` 找到的那个。MySQL 存的视图定义里表名都写全了，套着的视图也按全名找。同一条语句读到几个同名的视图（在不同的库或 schema 里）时，各按自己的定义判断，再按列名合起来：一列在哪个视图里隐藏就隐藏（敏感名也按名字算，语句别处用到这个名字照样拒绝），列取这几个视图的并集；其中看不到定义、读不懂或者定义里有会话文字的那个整个隐藏，别的视图里同名的列跟着隐藏。1.18.0 按名字查，不分库（PostgreSQL 不分 schema），同名的视图只留查到的最后一个，别的库里有同名视图时可能按那一个的定义判断。测试：`same_name_views_*`（一台服务器上六份同样结构的库，视图名带随机后缀；MySQL 5.7、8.4，MariaDB 10.11、11.8，PostgreSQL）、`same_name_views_together_*`（同一条语句读几个库的同名视图：求和、JOIN、UNION、一个看不到定义；MySQL 5.7、8.4，MariaDB 11.8，PostgreSQL），`tests/qa.rs` 的 `same_name_views_mysql_qa`、`same_name_views_together_qa`。
- **看不到定义的视图**（2.0.0，`sqltools::unseen_views`，MySQL）：登录没有 SHOW VIEW 时，预处理 `SELECT * FROM 视图`，按服务器给的列元数据一列一列判断。5.7 和 MariaDB 报得出来源：来源是普通库的表就给；是系统库、没有库名的，文字、二进制、JSON 列隐藏。8.x 把每一列都报成视图自己的库，看不出来源：数字、日期、布尔和较短的文字照普通列给，别的隐藏。连接标了敏感列时整个视图隐藏，预处理失败时也是。隐藏的列和敏感列一样不能用在 WHERE、ORDER BY 这些地方；只因为看不到定义才隐藏的列，拒绝时照实说是这次登录看不到视图的定义（`AGENT_MCP_VIEW_UNSEEN_COLUMN_ONLY_LISTED`），不说“主人把这些列设为敏感”（1.18.0 在标了敏感列的连接上这样说）。同一条语句读到的、看得到定义的视图按标记也藏了这个名字时（`email AS c`），照旧说敏感列：加了 SHOW VIEW 也还是拒绝。看得到定义的视图套在看不到定义的视图外面、只因为里面那层才藏的，照实说里面那层看不到。测试：`views_unseen_mysql_*`、`views_unseen_beside_marked_mysql_*`。答复写出视图、列和放行的办法（连接自己的账号给出 `GRANT SHOW VIEW` 语句；专用账号请主人同步，主人连接用的登录不能授 SHOW VIEW 时，先给它加上 SHOW VIEW 和 GRANT OPTION，见下一条）。问答用同一套规则，原因列在“这些列不发给 AI”下面（`aiHiddenWhy`）。已知的限制（8.x）见「留到下一版」。MariaDB 上看不到定义的视图照旧：连接自己的账号拒绝，专用账号交给授权。
- **专用账号的 SHOW VIEW**（2.0.0，`account.rs`，MySQL / MariaDB）：建账号和同步时给专用账号授 SHOW VIEW，DBCubby 才能按视图的定义判断它读了哪些列（它只让账号看到视图是怎么写的）。没有标记时授整个库的；有标记时按视图一个个授，只授整个授了 SELECT 的视图。有标记时，主人连接用的登录看不到定义的本库视图，看不出读不读敏感列，不授，计划里列出来。授 SHOW VIEW 要主人连接用的登录自己有 SHOW VIEW 和 GRANT OPTION（`mysql_can_grant_show_view`）：看 `SHOW GRANTS`（MySQL 8 算上生效的角色，`SHOW GRANTS FOR CURRENT_USER() USING …`；MariaDB 本来就带上当前角色，再加上 `PUBLIC` 的），全局、库级的合起来算（全局的 SHOW VIEW 加上库级的 GRANT OPTION 也授得了）；`ON`、`TO` 这些词按 ASCII 大小写找，库名里有大写以后字节数会变的字（`ı`）也认得出。MySQL 8 把动态权限（`BACKUP_ADMIN` 这类，名字带下划线、不带空格）另写一行，那一行的 WITH GRANT OPTION 只管这些动态权限，不算；一行里至少有一个别的权限（`USAGE` 也算，单有 GRANT OPTION 时就这样写；MariaDB 的 `READ_ONLY ADMIN` 带空格，也算）才算。明显授不了时，计划里不放 SHOW VIEW，`sync_check` 也不把它算成要同步的地方，说明里写原因和办法（给那个登录加上 SHOW VIEW 和 GRANT OPTION 再同步一次），只授 SELECT，看不到定义的视图按列判断（上一条）；看不出来（表级的、有 REVOKE 部分撤销的）时照样放进去。执行时 SELECT 的撤销和授予先做，SHOW VIEW 的语句放在最后、每条单独执行：SHOW VIEW 失败了，SELECT 的改动照样生效，结果写出哪几条没成；只有 SHOW VIEW 的计划失败时，说别的都没变（`AccountApplied` 的 `show_view_failed`、`only_show_view`，页面按它们说）。测试：`account_owner_without_show_view_*`（MySQL 5.7、8.4，MariaDB 11.8：有标记和没标记的同步、新建账号、只有 SHOW VIEW 的计划、计划以后才失去 SHOW VIEW、经角色拿到的权限）、单元测试 `show_view_grantable_from_show_grants`、`show_view_grantable_in_databases_named_with_a_dotless_i`、`show_view_grantable_not_from_a_dynamic_privileges_grant_option`、`mysql_show_view_goes_with_select`，前端 `accountResult.render.test.tsx`。
- **视图定义里的值**（2.0.0，MySQL / MariaDB）：连接标了敏感列时，定义里在敏感列旁边写了值（非空字符串、十六进制和位值、0 和 1 以外的数字）的视图，`SHOW CREATE VIEW` / `SHOW CREATE TABLE` 拒绝，`information_schema.VIEWS` 的 `VIEW_DEFINITION` 隐藏，也不能用来筛选、排序；定义读不成词、看得到的视图超过 10000 个时也这样。只写了敏感列名、没写值的定义照旧由别的规则管。服务器给的视图定义（`information_schema.VIEWS`）和生成列表达式按服务器的写法读：字符串里反斜杠转义，MySQL 8 的 `GENERATION_EXPRESSION` 再去掉一层转义；位置按这种读法，名字再并上别的读得成的读法，服务器的读法读不成就当成看不懂（`sqltools::mysql_definition_readings`、`derive::mysql_expression_readings`）。1.18.0 把带转义单引号的字符串读错了，这样的定义里敏感列可能看不到。触发器、存储过程的正文是写的人的原文，四种读法都查（见「审批」）。别的对象（存储过程、触发器、列默认值、CHECK、事件）定义里写死的值还不管，见「留到下一版」。
- **执行计划、警告和出错的文字**（2.0.0，MySQL / MariaDB）：规划时按主键或唯一键读到的那一行，服务器会把它的值代进打印出来的计划（连到别的表的条件、5.7 执行过一次的子查询、8.3 起 JSON 计划改写后的语句 `query`）。连接标了敏感列时：语句经过的视图把敏感列用在输出以外的地方（连接、条件、函数、子查询），或者视图定义看不到、读不懂，`explain_query` 和 run_query 里的 `EXPLAIN` / `DESCRIBE` 语句拒绝，答复建议用 run_query 看结果或者解释底下的表（`plan_views_check`）；JSON 计划里去掉 `query`；`SHOW WARNINGS` / `SHOW ERRORS` 拒绝（EXPLAIN 以后列出改写后的语句，转换失败以后列出那个值），`SHOW COUNT(*) WARNINGS` 照常。PostgreSQL 不带 ANALYZE 的 EXPLAIN 不读行，SQLite 的计划不印值，不变。问答不执行 EXPLAIN、SHOW，不把计划和出错的文字发给 AI。
- **写入的答复**（2.0.0，`approval.rs` 的 `request_write`）：连接标了敏感列时，出错的文字交给 agent 和活动记录之前和读一样清洗（`sensitive::scrub_error`：只留第一行，引号里的部分从第一个引号藏到最后一个，值里带引号的也藏全）；触发器或函数自己报的错（PostgreSQL SQLSTATE P0 类、在 RAISE / ASSERT 处报的，MySQL / MariaDB 1644 或 SQLSTATE 45 类，`sensitive::raised_by_code`）只给一句固定的话和错误码，因为作者写的文字带不带引号都可能。主人的历史记录里是原文。执行成功时只告诉 agent 执行了没有、改了多少行：RETURNING 的行、`CALL` 的 OUT 参数、NOTICE、insert id、服务器的 info 文字和 command tag 都不给。已知的限制：SIGNAL 借用服务器自己的错误码和编号时，和那个错误分不出来，按那个错误清洗（只藏引号里的部分）。测试：`plans_and_errors_keep_marked_values_*`（MySQL 8.0、8.4、9.x、5.7，MariaDB 10.11、11.8）、`write_errors_keep_marked_values_postgres / _sqlite`、`write_replies_keep_marked_values_*`。
- **读的时候“不存在”的名字**（2.0.0，`sensitive::scrub_read_error`）：连接标了敏感列时，读（run_query、explain_query、sample_rows）报表、列、库或 schema 不存在（MySQL / MariaDB 1146、1054、1049，PostgreSQL 42P01、42703、3F000），名字照给，条件是服务器在读语句本身时、碰数据以前就发现了：PostgreSQL 的错误要带位置、指着语句里的这个名字，并且不带 context（AI 工具的读先规划一次 `EXPLAIN (VERBOSE, FORMAT JSON) …`，名字不存在时在这一步停下，位置按这段文字算）；MySQL / MariaDB 把语句单独再准备一次（只准备，不执行），报一模一样的错才算。名字按点分开，每一段都要是语句里写成名字的词（字符串不算；1146 的库名那段可以是当前库），1054 后面的子句名只认服务器自己写的那几种（`x IN (SELECT …)`、`x = ANY (SELECT …)` 前面写错的列名，MySQL 写 `IN/ALL/ANY subquery`，MariaDB 写 `IN/ALL/ANY`，也在里面）。PostgreSQL 的 `column "…" specified in USING clause does not exist` 不带位置，看不出名字出自语句，照旧清洗。别的照旧整段清洗：把值放到名字位置上的写法（`'…'::regclass`、`::regnamespace`、`has_column_privilege(t, 值, …)`）报的码一样，但不带位置，或者位置指着字符串；函数里报的带 context；批准后的写入、试跑和 HINT 都不变。MySQL、MariaDB 的读本来就不许调用自建函数（经过视图也不行），SIGNAL 借用 1146 只能出现在写入里。测试：`missing_names_show_in_read_errors_*`（PostgreSQL，MySQL 8.0、8.4、9.x、5.7，MariaDB 10.11、11.8）、`missing_names_stay_when_the_statement_wrote_them`。
- **随机的兜底测试**（`tests/common/leak_gen.rs`，`random_leaks_*`、`random_leaks_ask_*`）：按种子建一套难读的库（同名的库、表、列，标记不同；数字和 `$` 开头的名字；宽表；各种 ALGORITHM 的视图、视图套视图、跨库的视图；生成列；自建函数；触发器；序列；分区），随机拼读法、取法、筛选、排序、调用的库、账号和入口（run_query、explain_query、sample_rows、问答），每次读完查答复、出错的文字和活动记录里有没有任何敏感值，再比较猜对和猜错敏感值的筛选答复是否一样。失败时打印种子，`DBC_LEAK_SEED` 重放，`DBC_LEAK_QUERIES` 放大条数。
- **查到底，查不完就不放行**（2.0.0）：语句读之前的检查不按固定的条数停下。经过的视图一层层跟到底（`sqltools::reached_views`，最多 `VIEW_DEPTH` 64 层；MySQL 自己最多读 63 层视图，所以只有 MariaDB 和 PostgreSQL 上会碰到），更深的拒绝，说明是视图套得太深；标没标敏感列都这样，因为别的会话的语句、放着口令的设置和系统表（N2）那几条规则用的是同一份视图列表。语句里的名字每一个都去查是不是视图，按 `LOOKUP_CHUNK` 分批。查数据库目录的语句要么拿到全部的行，要么拒绝（`sqltools::meta_all`，`AGENT_MCP_CHECK_TOO_BIG`），不拿前一部分当全部。MySQL 视图和表的列名单独查（`sqltools::mysql_columns`），不用 `GROUP_CONCAT`：它在 `group_concat_max_len`（MySQL 默认 1024 字节）截断，列很多的表的敏感列会落在截掉的部分。看得到但读不懂的视图定义算读了任何东西：标记按所有库算（见上一条），查系统表的那条规则（`mysql_system_columns`）拒绝。MySQL（不含 MariaDB）上有敏感列时，经过的视图里任何一层调用了库里自建的函数就拒绝（`mysql_view_functions`），写明是哪个视图、哪个函数；没有敏感列时和 1.18.0 一样（8.4 上语句直接写到的视图调用自建函数才拒绝，5.7 不拒绝）。`derive` 展开 PostgreSQL 分区、生成列一直到没有新的为止；SQLite 读不懂的建表语句，它的生成列都算读了敏感列，读不懂的全文索引表不给读。专用账号：`judge` 一直判断到没有新的视图被挡下，`mysql_scope` 把别的库的视图也跟到底（同样 64 层，更深就不同步）。1.18.0 同步时读列名用 `GROUP_CONCAT`，列很多的表会被整张授权，甚至整个库：`mysql_beyond` 认出“自己的授权整张给了、表里有敏感列、列名的长度超过 `group_concat_max_len`”的表，AI 工具先不读这个连接，「AI agent」页说要同步并列出这些表；同步把整表的授权撤掉、再授非敏感的列（MySQL 和 MariaDB 撤整表的 SELECT 时列的授权也一起没了，`account::diff` 因此撤了再授一遍）。问答：MySQL 上这些检查查不完时照样给主人看结果，一列也不发给 AI；经过的视图调用自建函数时也这样。测试：`tests/agent.rs` 的 `checks_go_to_the_end_mysql_*`（5.7、8.4、MariaDB 10.11 / 11.8；连接自己的账号和专用账号，1.18.0 留下的整表和整库授权）、`checks_go_to_the_end_postgres`、`functions_behind_views_mysql_*`，`tests/qa.rs` 的 `checks_go_to_the_end_mysql_qa`、`checks_go_to_the_end_postgres_qa`，单元测试 `generated_chains_to_the_end`、`sqlite_definitions_that_dont_lex`。
- **AI 工具的 Redis 命令**（`guard/redis.rs`、`redistools.rs`，1.18.0 重写了一部分）。读和写先过同一个检查，看的是拆开以后的词，不是原文：
  - `command_name`：第一个词以 `@` 开头就拒绝（AI 工具不能指定节点，不然批准以后密码会发到那个地址）；命令名和子命令名只许字母、数字、`_` `-` `.`。写入在查“永远不让做”的名单以前过它，主人在批准窗口里改过的也一样，不为它连接任何地址。
  - 名单以外还拒绝会改服务器本身的模块命令（`runs_the_server`：`*.CONFIG`、`TIMESERIES.*`、`SEARCH.*`、`FT.DEBUG`…）。模块自己标的 `readonly` 靠不住：`FT.CONFIG SET`、`FT.DICTADD`、`FT.ALIASADD` 都标成只读，自己装的模块更说不准。所以模块的命令（名字里有 `.`，或者服务器标了 `module`：Redis 8 的向量集合名字里没有点，`from_module`）只有 DBCubby 认得是只读的才当查询执行（2.0.0，`known_module_read`）：`FT.*` 看 `SEARCH_READS`，JSON、时间序列、布隆 / 布谷鸟过滤器、Count-Min、Top-K、t-digest、向量集合的读命令看 `MODULE_READS`。别的告诉 AI 工具用 request_write 提交，主人批准再执行。过滤器的 `SCANDUMP`、`DEBUG`，Redis 8.12 给时间序列新加的命令，模块也标只读，但下面的上限没有为它们写过，不在名单里。模块命令的子命令有自己的标记时看子命令的（`flags_in`）。测试：`tests/agent.rs` 的 `a_module_command_is_a_read_only_when_known_as_one`（一个故意把写命令标成只读的模块，`tests/fixtures/redis-module/mislabeled.c`，`TEST_REDIS_MISLABELED_URL`）、`the_modules_reads_run_as_before`。
  - **读哪些 key**（`keys_named`）：先看命令自己写明的（`JSON.MGET` 在 Redis Stack 上只报第一个 key，`FT.*` 报的是索引，都不听服务器的），再问 `COMMAND GETKEYS`。问不出来、又不在“确定不返回 key 内容”的名单里（`NO_CONTENTS`：`PING`、`TIME`、`DBSIZE`、`SCAN`…），这个库又标了敏感 key，就不执行，并说明原因；没标的照旧。`FT.INFO` 不在名单里：索引出错时它会引用没能编进索引的那个值。名单里别的几条在 Redis 8 和 Redis Stack 上用敏感的数据试过，报错和统计里都没有值。`TS.QUERYINDEX` 只给出 key 的名字，但过滤条件写的是标签：标了敏感 key 的库上，结果里去掉敏感的时间序列，不管有没有对上，回复里都写明“标了敏感的时间序列不列出来”，这样换着标签值去试，看不出敏感序列的标签（2.0.0，`without_sensitive`；`sensitive_series_cant_be_found_by_their_labels`）。
  - **一次最多返回多少**（`clamp_options`）：Redis 认选项名时同样只看 `\x00` 前面的部分，同一个选项写两遍时听后面的，所以按 Redis 的读法找，每一处都压到上限以内。没有一律不许 `\x00`：Java 序列化的 key、哈希字段和成员开头就是 `\xac\xed\x00\x05`，禁了就读不到它们。
  - **模块的读命令**（2.0.0，`redismodules.rs` 的 `bound`）：先读完再截断的话，服务器和应用已经把内存花掉了，所以执行以前就定下最多返回多少。有条数的改小到上限（模块自己的默认值更大时补上）：`FT.SEARCH`、`FT.AGGREGATE`、`FT.PROFILE`、`FT.CURSOR READ`、`FT.SUGGET` 的 LIMIT / COUNT / MAX，`TS.RANGE` 一类的 COUNT，`VSIM`、`VRANGE`、`VRANDMEMBER` 的个数；`TS.MRANGE`、`TS.MREVRANGE`、`TS.MGET` 先数出过滤条件对上几条序列，太多就不执行；前两个的 COUNT 再按序列数分。`FT.AGGREGATE` 的 `REDUCE TOLIST` 一组里放多少个值，LIMIT 管不到，所以先用同样的查询问一次对上几份文档（`FT.SEARCH … LIMIT 0 0`，带上原来的 `VERBATIM`、`TIMEOUT`、`PARAMS`、`DIALECT`），不超过上限才照常执行，超过就不执行，建议改用 `GROUPBY 1 @字段` 加 `LIMIT`；`REDUCE RANDOM_SAMPLE` 的个数改小到上限（2.0.0）。已知限制：数 `TOLIST` 的文档时不算管道里 `GROUPBY` 之前的 `FILTER` / `LIMIT`，可能多拒绝（往严的一边错）；`RANDOM_SAMPLE` 是每组改小到上限，组多时值的总数可到上限乘组数，回复照旧按字节数截断。`FT.TAGVALS`：索引里的文档在一万份以内直接执行，回复按行数上限截断并说明；再多的先用 `FT.AGGREGATE … GROUPBY 1 @字段 GROUPBY 0 REDUCE COUNT 0` 问出有多少种值，不超过上限才执行，超过才不执行（2.0.0）。别的没有条数的先问模块它有多大（`TOPK.LIST`、`TS.INFO … DEBUG`、`DISTANCE` 大于 1 的 `FT.SPELLCHECK`），太大就不执行并说明怎么改。`VSIM` 的 `EF` 最多 1000（行数上限更大时按上限），`FILTER-EF` 最多是行数上限的 100 倍，改小时说明。JSON 按文档占的内存算（`JSON.DEBUG MEMORY`，整份读或者按路径读一部分）；模块类型的 key 在别的命令（`DUMP` 等）里也按内存算，以前按 0 算。参数按模块的读法读，读不准的（不认识的选项、关键字里带 `\x00`、个数不是普通数字）不执行。事先问不出大小的照原样执行，回复按行数上限截断并说明不完整（`cut_rows`；`FT.SYNDUMP` 一个词和它的同义词算一行）：`FT.DICTDUMP`、`FT.SYNDUMP`（主人加进 RediSearch 的词典和同义词）、`TS.QUERYINDEX`（对上的时间序列的名字），见 `NOT_COUNTED`。单条结果的大小也不限。`FT.HYBRID` 不在名单里，要走 request_write。测试：`tests/agent.rs` 的 `module_reads_stay_within_the_limits`（`TEST_REDIS_MODULES_URL`，Redis Stack 和 Redis 8 各一台）。
- **库名**：AI 工具给的 `database` 里有控制字符的，在连接以前拒绝（`agent/mod.rs`）。MySQL 的握手包在 `\x00` 处截断，`mysql\x00x` 连上的是 `mysql`，而检查和敏感列都按整个名字判断。MongoDB 自己用的库 `admin`、`local`、`config` 整个不读（2.0.0，`guard::mongo::own_database`、`mongotools::check_own_database`）：里面有记着所有改动的 `local.oplog.*`、别的会话的事务（`config.transactions`）、服务器的启动参数（`local.startup_log`）和账号。直接给库名、`getSiblingDB`、关联（`$lookup`、`$graphLookup`、`$unionWith` 的 `from: {db, coll}`）都拒绝；`list_databases` 给 AI 工具看的结果里也不列这三个库（连接打开了“显示系统库”也一样），主人自己在侧栏和控制台里照常能看。库名不分大小写比：服务器不许两个库只差大小写。别的库里的 `system.*` 集合照旧拒绝（`mongotools::check_system`）。以前只拒绝 `local.oplog.*`、`config.image_collection` 和 `system.*`。测试：`tests/agent.rs` 的 `mongodb_s_own_databases_are_closed_to_ai_tools`。
- **MySQL、MariaDB 的名字**（`guard::sql::mysql_names`，1.18.0）：服务器比较名字时的大小写和 Rust 的 `to_lowercase` 不一样。MySQL 8.4、5.7 把 `İ`（U+0130）当成 i、开尔文符号（U+212A）当成 k，MariaDB 11.8 按排序权重把 `ı`、`ſ` 当成 i、s，于是 `CONCAT(emaİl)` 读的是敏感列 `email`，按名字的检查却认不出（1.7.0 起就有；Rust 把 `İ` 变成 i 加一个附加点，开尔文符号它也变成 k，所以 MySQL 上只有 `İ` 漏了。MariaDB 的 `ı`、`ſ` Rust 不变，也会漏，不过 AI 工具和问答在 MariaDB 上一开始就拒绝读，见下一条）。所以语句里的每个名字（不带引号的词、反引号和双引号里的名字；`check_read`、`check_write` 都查，问答也经过 `check_read`）只要有一个非 ASCII 字符、它的大写或小写里有 ASCII 字母（`read_as_ascii`），就不执行，写明是哪个字符；AI 工具给的 `database` 参数也一样（`agent/mod.rs`）。字符串和注释里的不管。这比服务器实际当成 ASCII 的多（`ß`、`ﬁ`、`ǰ` 也拒绝），换来不用跟着服务器版本列名单。`tests/agent.rs` 的 `letters_read_as_ascii_*` 在三种服务器上把 BMP 里大写、小写或排序权重是 ASCII 字母的字符逐个放进列名、表名试，服务器当成 ASCII 的都要被拒绝。服务器找列有两条路，都试过（1.18.0）：列少时逐个比，MySQL 5.7 在 32 列以上的表里按哈希找。所以每个字符先放进 8 列的表，再放进 40 列的表（名字在中间的、在最后的，和所有名字放在一张里的），40 列的直接读、经过视图、派生表 `(SELECT * FROM …) t`、`WITH`（5.7 没有）、`JOIN … USING` 各试一遍。8 列：8.4.13、5.7.44 找得到 `İ` 和开尔文符号，MariaDB 11.8.10 找得到 `ı`、`ſ`。40 列：8.4.13 直接读、视图、派生表、`WITH` 找得到 `İ` 和开尔文符号，`USING` 找不到；5.7.44 直接读和 `USING` 什么非 ASCII 的都找不到（`İ` 也找不到），视图和派生表找得到 `İ` 和开尔文符号；MariaDB 每种写法都找得到 `ı`、`ſ`。带重音的字母（`í`、`é`、`ñ`、`Ö`）哪台、哪条路都找不到，所以没有按排序权重放宽，带重音的名字照旧能用。MySQL 上 AI 工具也在 40 列的表里试过这些名字（`wide_users`）。Linux 上表名区分大小写，没有找到当成 ASCII 的表名。
- **MariaDB**（2.0.0 起能读；1.18.0 一律拒绝，`MARIADB_NOT_READ`）：
  - **哪些版本**（`agent/conns.rs` 的 `finish`、`mariadb_gate`）：读连接连上以后看握手给的版本。10.11 到 13.x 读，同一个大版本里后出的小版本也读；10.10 和更早的拒绝，说明请升级到 10.11 或更新的版本（更早的已经停止维护）；14 起的大版本还没试过，拒绝（`MARIADB_NEWEST_MAJOR`），试过以后再放开。握手说是 MariaDB、服务器的变量认出的却不是（或者反过来）也拒绝（见下面「认得的 MySQL」）。`mariadb_tools_read` 在 10.11、11.4、11.8、12.3、13.1 上都跑过。
  - **会话**（`mariadb_setup`）：`SET SESSION TRANSACTION READ ONLY`（整个会话只读：`EXPLAIN UPDATE`、`FOR UPDATE SKIP LOCKED` 这类也报 1792）、`max_statement_time`（秒，MariaDB 没有 `max_execution_time`）、`sql_mode` 设成 MariaDB 的默认值（改变引号和运算符读法的 `ANSI_QUOTES`、`NO_BACKSLASH_ESCAPES`、`PIPES_AS_CONCAT` 都不开，服务器默认的是什么都一样）。设完读回来核对（`@@tx_read_only`，10.11 没有 `transaction_read_only`），对不上就不读。每次读照旧在 `START TRANSACTION READ ONLY` 里，最后 ROLLBACK。
  - **语句**（`guard::sql::check_mariadb_read`，在 MySQL 的检查之后）：只许调用名单里的内置函数（`MARIADB_FUNCTIONS`；锁、等待、`load_file`、序列、密码一类的不在名单里），名单外的名字都当成调用拒绝，答复里写出名字：自定义函数（UDF）、存储引擎带的函数、以后版本新加的，都要列进名单才能用。`IN (`、`OVER (`、`CAST(x AS DECIMAL(10, 2))` 这类不是调用的词另有名单（`MARIADB_NOT_CALLS`，只认不带引号的）。`SHOW GRANTS`（会显示密码哈希）和 `PROCEDURE ANALYSE()` 拒绝。MariaDB 的序列不随回滚撤回：`NEXTVAL`、`SETVAL`、`LASTVAL`、`NEXT VALUE FOR` 在只读查询里拒绝，会让序列前进的写入不试跑、也不跑 EXPLAIN，批准窗口里写明原因。
  - **`FOR SYSTEM_TIME` 可以用**：系统版本表的历史里有改掉、删掉的旧值，AI 工具读得到；列权限和敏感列的隐藏照旧（结果列的来源还是那张表）。
  - **读之前**（`sqltools::before_read`，标没标敏感列都做）：MariaDB 没有 `VIEW_ROUTINE_USAGE`，语句经过的视图都看定义（`mariadb_views_check`）：定义里调用名单外函数的拒绝（经 DEFINER 函数能读到账号自己读不到的列）；看不到定义的（没有权限），用连接自己的账号时拒绝，用专用账号时交给账号的授权（专用账号不会被授予这样的视图，别处来的权限登录时查过，见上面「专用账号从别处拿到的权限」）。存储引擎是 Spider、CONNECT、FederatedX 的表拒绝（读的时候会去连别的服务器或文件）：先看 `information_schema.ENGINES` 装了没有，装了才按名字查表的引擎。
  - **读以后**（`mariadb_cut_short`）：递归 CTE 到 `max_recursive_iterations` 会悄悄停下，只给警告 1931、不报错。读完看 `SHOW WARNINGS`，有 1931 就报“结果不全”（`AGENT_INCOMPLETE`），不给行；警告超出了能列的条数、语句或它经过的视图里可能有递归时，也这样报。
  - **执行计划**：`explain_query` 用 `EXPLAIN FORMAT=JSON`。批准窗口的估算：MariaDB 的计划里被写的表叫 `SIMPLE` / `PRIMARY`，不是 MySQL 的 `UPDATE` / `DELETE`（`mysql_explain_rows`）。
  - **问答**照旧不读（`qaread::qa_slot`），说明见 [qa.md](qa.md)。「这个库是做什么的」读结构和样本用的是侧栏那样的连接，照常。「显示关联名称」（`novice::run_read`）走 AI 工具的读连接，在 MariaDB 10.11 到 13.x 上能显示了。
  - 每次读多几条查询：视图的定义、`information_schema.ENGINES`、`SHOW WARNINGS`。
  - 测试：`tests/agent.rs` 的 `mariadb_tools_read`（常见写法、要拒绝的、敏感列、递归、时间上限、FEDERATED）、`mariadb_versions_read_or_not`（假服务器）、`mariadb_before_10_11_is_not_read`（`TEST_MARIADB_OLD_URL`）、`mariadb_write_estimate_reads_the_plan`，`tests/qa.rs` 的 `v118_mariadb_ask_stops_before_the_ai`。
- **MySQL 的名字可以以数字或 `$` 开头**（2.0.0）：MySQL 和 MariaDB 不加引号的名字可以以数字开头（只要不全是数字），也可以带 `$`。词法（`guard::sql::lex_with`）在 MySQL 方言里照服务器自己的词法分：全是数字、小数、带指数的（`1e5`、`1e+5`，指数后面紧跟的是别名：`1e5x` 是 `1e5 AS x`）、`0x1F` / `0b01`（只认小写，后面不能紧跟名字的字符）是数字，别的都是名字（`2fa_secret`、`1_000`、`1e`、`0xZZ`、`0X1F`）；`$` 开头的是名字；紧跟在名字后面的 `.` 之后一定是名字（`t.1e5`、`db.t.1`）。这些在 MySQL 5.7、8.4、MariaDB 10.11、11.8 上逐条核对过（`mysql_number_end`）。1.18.0 把这样的名字读成数字或符号，按名字的判断看不见它们。PostgreSQL 和 SQLite 的读法不变。测试：单元测试 `mysql_names_may_start_with_digits_or_dollar`，`tests/agent.rs` 的 `names_with_digits_mysql_*`，`tests/qa.rs` 的 `names_with_digits_mysql_qa`。
- **认得的 MySQL**（2.0.0，`agent/flavor.rs`）：AI 工具和问答靠 MySQL 的只读会话读，写入的试跑靠回滚。读连接先问服务器是什么（`SHOW VARIABLES`，不需要权限），从版本、`version_comment` 或只有它才有的变量认出是别的产品的（TiDB、Vitess、PlanetScale、SingleStore、OceanBase、StarRocks、Doris、Dolt、ClickHouse 等）拒绝。其余的要有 InnoDB（`innodb_version`，或 Aurora 的版本），设好只读会话以后，还要像 MySQL 那样拒绝一条修改：对一个超过 64 个字符的库名 `DROP DATABASE`，MySQL 和 MariaDB 在只读会话里先拒绝它（1792，只读的服务器上是 1290），就算哪个服务器照样执行，这个名字的库也不可能存在（换成 `CREATE DATABASE` 的话，碰到不认只读、名字也不限长的服务器会真建出一个库）。语句前面带注释 `/* DBCubby: checking that this session is read-only, the server refuses this statement */`，开着通用日志或审计日志的 DBA 看得出是什么；它不进 binlog。各版本带不带注释答复都一样（5.7、8.0、8.4、9.x，MariaDB 10.6、10.11、11.8，`read_only_probe_answers_the_same_mysql`）。不只看 `version_comment`，所以官方、发行版、Docker、RDS、Aurora、Cloud SQL、Azure、Percona、自己编的 MySQL 照常。这样的服务器上请求写入照旧交给主人，不试跑（问答也没有写入预览）。
- **别的会话的语句、放着口令的设置**（2.0.0，`guard::sql`、`sqltools::before_read`；问答走同一套检查，结果照常给主人看，不发给 AI）：
  - 别的会话正在跑、跑过的 SQL 里有它们读写的值，不管标没标敏感列都不给 AI 工具。MySQL / MariaDB：`PROCESSLIST` 的 `INFO` / `INFO_BINARY`、`INNODB_TRX` 的 `trx_query`（还有几列带行里的值的）在结果里隐藏，也不能用在查询的别处；`SHOW` 只许列结构、设置和计数的那几种（名单外的答复“不在能用的 SHOW 名单里”，名字写全，比如 `SHOW OPEN TABLES`；`DESCRIBE 表` / `DESC 表` 和 `SHOW COLUMNS` 一样能用，后面跟语句的照 EXPLAIN 处理；不带参数的 `LAST_INSERT_ID()` 是这次会话自己的值，能用，带参数的拒绝），`EXPLAIN FOR CONNECTION` 拒绝；performance_schema 和 sys 只许名单上的统计表，只看得到名单上的文字列（以后的版本新加的列隐藏），也不能当成当前库；查询经过的视图不能读查询本身不能读的东西，也不能读 mysql 系统库。PostgreSQL：`pg_stat_activity.query`、`pg_stat_statements.query`、`pg_prepared_statements.statement`、`pg_cursors.statement`、`pg_backend_memory_contexts.ident` 用什么账号都隐藏，经库里的视图读也一样，背后的函数不能直接调用；pg_stat_monitor、pg_qualstats、pg_store_plans 也记着别的会话的语句，它们的视图和函数（名字都以扩展名开头）在语句里、计划里出现都拒绝。
  - PostgreSQL 的设置：很多项目把密钥放在自定义设置里（`ALTER DATABASE / ROLE … SET app.…`），普通账号就能读。按名字读设置只许名单里的：开关、数字、枚举，PostgreSQL 12 到 18 里核对过的文字设置，几个扩展的设置；名字里带点的自定义设置拒绝，`current_setting()` 的参数要写成字符串常量；`SHOW ALL`、`pg_show_all_settings()`、`pg_file_settings` 拒绝；按计划判断，视图里用到也算。`pg_settings` 照常能读，账号看得到可能放着口令的值时隐藏 `setting`、`reset_val`、`boot_val`，答复说请用 `SHOW <名字>`。`pg_db_role_setting.setconfig`、`pg_proc.proconfig`、`pg_foreign_server.srvoptions`、`pg_stat_wal_receiver.conninfo` 等和别的会话的语句一样隐藏。`pg_get_functiondef()` 给出的定义里有函数的 SET，SET 了不许读的设置的函数拒绝；没有用常量指定是哪个函数时（扫 `pg_proc`），库里有任何一个这样的函数就拒绝，答复说请一次读一个函数。
  - 已知的限制：库里自己写的函数（比如 plpgsql）内部读到的设置，DBCubby 看不进去，函数返回的值照常给 AI 工具。除了 pg_stat_statements、pg_stat_monitor、pg_qualstats、pg_store_plans，别的扩展如果也记着语句原文或里面的值，DBCubby 认不出，AI 工具照常能读。PostgreSQL 的大对象：`lo_` 开头的函数都拒绝，`pg_largeobject` 账号有权限就能读（1.18.0 起都是这样）；把大对象的 oid 那一列标成敏感只隐藏编号，有权限读 `pg_largeobject` 的账号仍能读到内容，不想让 AI 工具读到，请用专用的只读账号（它读不到 `pg_largeobject`，也调不了 `lo_get`，`rules_and_column_grants_postgres` 里测了）。
- **MongoDB 的管道只许名单里的阶段**（2.0.0，`guard::mongo::READ_STAGES`、`check_stages`）：读取、整理文档的 28 个（`$match`、`$project`、`$group`、`$sort`、`$limit`、`$lookup`、`$unwind`、`$facet`…），`$facet`、`$lookup`、`$unionWith` 里的子管道也一样查；别的阶段（列出整个服务器上的集合、会话、设置的，比如 `$listCatalog`，写入的，以后的版本新加的）不执行，回复里列出能用的。每个阶段只许一个字段。名单里的每个阶段在 MongoDB 7 和 8 上都执行过（`tests/agent.rs` 的 `pipelines_take_only_listed_stages`）。Atlas 的 `$search`、`$searchMeta`、`$vectorSearch`（2.0.0，`SEARCH_STAGES`）只许放在管道第一步，或者 `$lookup`、`$unionWith` 子管道的第一步（服务器也要求它们是第一步；`$facet` 里不行）；搜的那个名字一路往下的集合（视图底下的、`$lookup` / `$unionWith` 子管道里搜的）标了敏感字段时不执行，视图已经去掉了也一样，写明原因：搜索按底下集合的搜索索引读文档，计数、高亮、分面、得分都可能带出敏感值。`$listSearchIndexes` 不在名单里。测试：`tests/agent.rs` 的 `atlas_search_runs_first_and_not_over_sensitive_fields`（`TEST_MONGO_ATLAS_URL`，本机的 `mongodb/mongodb-atlas-local`）。问答有自己的名单（`agent/qaread.rs` 的 `MONGO_STAGES`），两份没有合起来。下面这一条的拒绝还在，名单以外再挡一层。
- **MongoDB 不开放的阶段**（`guard::mongo::check_value`，任何一层都查）：`$planCacheStats`、`$currentOp`、`$listSessions`、`$listLocalSessions`、`$queryStats`、`$listSampledQueries` 给出别的会话的查询，敏感字段按名字藏了，写在 `$expr` 里跟它比较的值却不藏；`$changeStream`、`$changeStreamSplitLargeEvent` 给出别处改动的内容。问答本来只许名单里的阶段，这几条都不在里面。`$changeStream` 原来也被最后加的 `$limit` 挡住（服务器不许两个放在一起），明着拒绝，免得以后改了那段就漏了。
- **MongoDB 的视图**（2.0.0，`agent/mongoviews.rs`）：视图经过自己的管道读另一个集合（或视图），管道关联进来的集合也一样，所以敏感字段和系统集合的规则按真正读的集合算，不按 AI 工具写的名字算。1.18.0 只比名字，经过视图能读到底下集合里标了敏感的字段，系统集合也一样；影响 MongoDB 上标了敏感字段、又让 AI 工具读的连接。
  - 每次读之前，把用到的名字（集合本身，`$lookup` / `$graphLookup` / `$unionWith` 的来源，子管道里的也算）拿去问 `listCollections`，按名字过滤（`Catalog::look_up`）：读普通集合多一次往返，底下每多一层视图再多一次；不缓存，只在这一次调用里用。答复的每一批都取完（定义加起来超过 16 MB 时服务器分几批给），取不完、超时、超过 64 MB、格式不对的，这一层没答到的名字按“看不懂”处理（有标记就不读），没取完的游标关掉。名字超过 200 个时：连接上标了敏感字段就不读；什么都没标就照常读，能查多少查多少（系统集合的规则照旧），答复里说明有几个没查。视图套了超过 20 层（服务器自己的上限也是 20）不读。本机上一次往返约 0.2 ms，和一次 `find_one` 差不多；库里有 5000 个集合也一样（MongoDB 4.4、7、8，`tests/agent.rs` 的 `what_following_views_costs`，手动跑）。经网络连的服务器上就是多一次网络往返。
  - 视图一层层往下找到底下的集合，再一步步看它的管道把敏感字段放到了哪里（`Rules::read`）：去掉了（`$project: {email: 0}`、`$unset`、只列出别的字段的 `$project`，`$group` 这类只用了别的字段的），剩下的照常读；原样留在原处（视图原样给出文档、另外加字段、`$lookup` / `$unionWith` 把底下的文档原样放进来），按底下集合的规则打码、拒绝筛选排序；放到了别处（改名、拿去计算、按它分组、关联的条件用了它、子管道里改了名再经 `as` 放出来），拒绝，除非主人在视图上把它去的那个字段也标成敏感（那就和别的敏感字段一样打码）；看不懂的（从整份文档 `$replaceRoot`，有敏感字段时的 `$function` / `$accumulator` / `$where`，名单外的阶段），拒绝。判断“用到敏感值”用的是 `sensitive::mongo_reference`（字段引用、`$$ROOT` / `$$CURRENT`）和 `mongo_related`（关联的字段），再加上 `$getField` 这类运行时才知道名字的；拒绝的话写明哪个视图、底下哪个集合哪个字段，主人可以怎么办。只有完全一样的名字才算去掉了（`Email` 去不掉 `email`），算不算留着按不分大小写比，往保守的一边错。
  - `$project` 的值直接按 BSON 类型认，和服务器一样：任何数字类型的 0（32 / 64 位整数、double、Decimal128，正负零）和 `false` 是去掉；别的数字（负数、NaN、无穷大）和 `true` 是留下；字符串、`null`、日期、数组、文档、`$literal` 这些是设成别的值；别的类型认不出，不读。不先转成 JSON：转了以后 64 位整数这类写法会被认错。
  - 视图底下所有集合标过的名字一路带着走（`Flow::names`），经过 `$unset`、`$project`、`$replaceRoot`、`$unwind`、`$group`、`$lookup`、`$unionWith` 之后都一样：直接读集合时，标了 `email` 的话 `Email`、`profile.email`、`contacts[].email` 都打码，经过视图看到的不能比这更多。这些名字只用来打码、拒绝筛选排序（`Seen::names`，路径写成 `\0.email`）。
  - 要读的东西里有敏感字段时，表达式里的运算符要在认得的名单里（`agent/mongoexpr.rs` 的 `OPERATORS`：4.4 到 8.x 文档里有、不会把整个对象变成文字或哈希的），名单外的拒绝（`$toHashedIndexKey`、`$bsonSize`、以后新加的）；`$objectToArray`、`$getField` 这类把字段名当值的，有标记时拒绝。没标过字段的集合不受影响。MongoDB 8 起 `$toString`、`$convert` 能把对象和数组转成 JSON 文字，执行以前改写成“输入是对象或数组就给 `[已隐藏]`，别的照常转”，答复里说一句改过；改写时先用 `$let` 把值放进变量再判断类型，同一个表达式不算两遍（以前 `{$toString: [[1, 2]]}` 这种写法改写后报错）；`to` 不是常量的拒绝；7 及以前服务器本来就报错，不改写。视图里在 8 上这样转出来的字段：直接用的、或者只经过 `$concat` 的，读出来以后按值判断，文字里有 `{` 或 `[` 就换成 `[已隐藏]`，没有就照常给（`_id` 转成的文字这类）；经过别的运算符的（截取、替换、大小写等）整列隐藏。这种列都不能拿来筛选、排序，提示写明它是视图把别的字段转成文字得来的，MongoDB 8 上可能是整个对象的内容，请按原来的字段筛选；套在上面的视图一样。答复里这样隐藏的列单独说，不算成敏感字段。
  - 有标过的名字时（直接读的和视图带来的都算），AI 写的整条管道、`find` 的筛选（含 `$expr`）和投影、`count` / `distinct` 的筛选、`run_query` 的同类写法，都从头到尾走一遍（`mongoexpr::made_name`）：查询自己做出一个名字是标过的名字的字段、对象的键或变量，就拒绝，提示换一个名字。按名字隐藏的值，拿一个键是这个名字、值由 AI 定的对象去和装着它的对象比，能一点点试出来；只改写比较运算符不行，把对象都换成同一个 `[已隐藏]` 以后，两个不同的对象会比成相等，答复是错的，AI 看不出来，所以管住“做出这个名字”这一头。算在内的：任何一层文档的键，按点拆开有一段是标过的名字（投影和排序里的开关 0、1、-1、true、false 除外；投影里别的写法都算设了这个字段，`{$slice: …}` 的参数和别处一样当表达式查（聚合里它的第一个参数可以是任何表达式），`{$meta: …}` 给的值查询也能左右（`geoNearDistance` 跟着 `$geoNear` 的点走），所以字段名照样查；筛选条件里的键是在引用字段，不算做出来）；`$literal` 里面的；`$addFields`、`$set`、`$project`、`$group`、`$bucket`、`$setWindowFields`、`$fill` 等阶段的输出名；给字段或变量起名字的参数（`as`、`includeArrayIndex`、`$count`、`depthField`、`distanceField`、`includeLocs`、`$let` 的变量……）；`$arrayToObject` 的键（全是写死的字符串、又都不是标过的名字才放行，算出来的、认不出写法的拒绝）；运算符和阶段自己产生的固定键（`$dateToParts` 的 year、month…，`$regexFind` 的 match、idx、captures，`$objectToArray` 的 k、v，`$bucketAuto` 的 min、max）。视图自己的管道里主人写死的常量照旧不查。输出的列本来就按名字打码，所以平常的用法不受影响。问答用同一份规则（`agent/qaread.rs` 调同一个函数）：碰上了，这次的结果一列都不发给 AI，主人照常看得到，表下面写明原因。
  - 字段名本身带点的（`"dot.ted"`）标了也打码；这种名字写在路径里认不出是哪一个时按看不懂处理。
  - 一次检查的工作量有上限：同一个视图在同一处算过的记下来不重算（`Rules::memo`），展开超过 20,000 步、一条管道带出超过 2,000 个敏感值、超过连接的超时就拒绝并说明。很坏的情况（每层 8 个视图各关联下一层 8 次、共 8 层，每层 4 次、共 20 层）在 4.4、7、8 上 30 ms 以内答复（`views_joined_again_and_again_answer_at_once`）。检查是同步的，“停止”打断不了，所以靠这个上限。
  - MongoDB 报错时把值原样写进错误里，不加引号，字符串里的 `]`、`}`、引号也不转义（`resulting value was: [{salary: 876543}]`）。有标记的连接上，错误只留第一行（`sensitive::scrub_mongo_error`），从第一个 `{`、`[`、双引号、中文引号或反引号起一直盖到行尾，括号里有什么都不去数；单引号里的，只有成对、又认得的才留：名单里的运算符和阶段名、这次查到的集合和视图名、一份固定的服务器参数名（`newRoot` 这类）、MongoDB 8 写成“阶段.参数”的（`'$lookup.as'`，前半是认得的阶段或运算符，后半是那份参数名；不以 `$` 开头的字段路径照旧盖掉），别的从那里盖到行尾；两边都是字母的撇号（can't）不算引号。数字只在几种固定的句子里留（`takes exactly N arguments. M were passed in`、`maximum depth is N`、`$limit` / `$skip` 的参数、`$sort key ordering must be 1 (for ascending) or -1 (for descending)` 里写死的 1 和 -1），别处都盖。AI 写的字段名和常量不因为“AI 写过”就留，不然能拿来对答案。只会多盖、不会少盖：认不出的错误常常只剩开头几个词和错误码。主人批准的写入出错时（`approval.rs` 的 `written_error`），给 AI 和活动记录的文字用同一套清洗：建唯一索引时重复的值、改完以后和别的文档撞上唯一索引、`$merge` 碰到已有的值，MongoDB 都会把别的文档的值写进错误；主人的历史里照旧是原文。Redis 的写入碰到敏感 key（或者看不出碰到哪些 key）时，回复和错误都只给 AI 错误码（`INCRBY k 0` 这类的回复就是这个 key 的值），和读的时候一样。SQL 的写入错误按引号盖掉。测试：`tests/agent.rs` 的 `approved_mongodb_writes_that_fail_keep_marked_values_out`（含随机拼的写入，`DBC_WRITE_FUZZ_SEED` 重放）、`approved_redis_writes_on_sensitive_keys_keep_their_replies`。
  - 视图自己的 `$match`、`$sort` 用了敏感字段可以读：值不出来，AI 工具也改不了条件。代价是能看出哪些文档对上了、排成什么顺序（已知限制）。
  - 已知限制：`{$literal: "$email"}` 这样的字符串常量也当成引用了 `email`，整个视图拒绝（往严的一边错）。
  - 已知限制：按名字隐藏是顺带的保护，直接标了的字段才是完整的保护。按名字隐藏的字段，经过装着它的上一层对象，能看出两条数据是否相同、谁先谁后，或者和另一个没标记的集合里的内容是否相同，看不到值本身。要完全挡住，把上一层（比如 `profile.email` 上面的 `profile`）也标成敏感。只在另一个集合里标上同名字段，只能挡住和那个集合比（两种都有测试：`tests/agent.rs` 的 `the_object_above_a_name_marked_stops_order_and_matches`）。SQL 的问答也一样：没标记的 JSON 列里，像密码的键只在整个 JSON 原样返回时按名字隐藏，拿来比较、转成文字或截取以后不保证（AI 工具不按名字隐藏，只看标记）；列里有敏感内容，请把整列标成敏感，标了以后从它算出来的都不发给 AI（`tests/qa.rs` 的 `postgres_json_column_marked_whole`、`mysql_json_column_marked_whole`）。
  - 底下或者关联进来的有系统集合、MongoDB 自己的三个库、DBCubby 恢复用的 `__dbc_…` 集合：不管标没标，都拒绝。时间序列集合不是视图，照常读，标在它上面的敏感字段照常有效；直接读 `system.buckets.*` 照旧拒绝。
  - `listCollections` 答不出来：账号没有这个权限时，再用 `nameOnly` + `authorizedCollections` 问一次，至少分得清哪些是集合（照常读）、哪些是视图（看不到定义）。看不到定义的视图、出错或超时问不出来的名字：连接上标了敏感字段就不读，写明缺 `listCollections` 权限（`read` 角色里就有）；什么都没标就照常读，这时系统集合经过视图那一层也查不出来（已知限制；读 `system.profile` 本来也要账号对它有 find 权限）。
  - DBCubby 给 MongoDB 建的专用账号是整个库的 `read` 角色，视图照样能读，这里只靠 DBCubby 自己的规则。检查和真正读之间主人改了视图的，读到的是改过的定义（AI 工具自己改不了视图，写入都要主人批准）。
  - 问答（`qaread.rs` 的 `mongo_views`，在看计划之前）：系统集合这些照样拒绝；敏感值去向看不清（改名、看不懂、查不出定义而又标了敏感字段）时整个结果都不发给 AI，主人照样看得到；视图管道里像敏感信息的字段名（`password` 这类）也当成底下集合标了敏感的字段，视图管道里有 `$$ROOT`、`$objectToArray`、`$function` 这类看不出字段的，结果也不发。应用里的 AI 助手（`commands/ai.rs`）给 MongoDB 抽样时同样按视图的规则：拒绝的视图不读文档，读的按找到的敏感字段打码。写入的估算（批准窗口的 `countDocuments`、问答的写入预览）在视图上不数，写明 MongoDB 不能往视图里写。
  - `list_collections` 给 AI 工具的只有名字、类型和估计的文档数，不给视图的定义；AI 工具没有 MongoDB 的 explain（`explain_query` 只给 SQL），问答看计划的答复只用来判断是不是全表扫描，不发出去。视图的管道在某份文档上出错、错误里引用了值时，有敏感标记的连接照旧走 `scrub_error`。
  - 测试：`tests/agent.rs` 的 `views_follow_the_rules_of_what_they_read`（4.4、7、8，`TEST_MONGO_VIEW_URLS`）、`view_projections_read_numbers_as_the_server_does`、`views_carry_the_names_marked_under_them`、`marked_collections_keep_their_names_hidden`、`everyday_aggregations_on_marked_collections`、`view_definitions_over_many_batches`、`views_joined_again_and_again_answer_at_once`、`more_than_two_hundred_names_without_marks`、`atlas_search_follows_views_to_their_collections`（`TEST_MONGO_ATLAS_URL`）、`objects_of_sensitive_names_made_by_the_query_are_refused`、`the_object_above_a_name_marked_stops_order_and_matches`、`mongo_errors_give_nothing_of_strings_with_brackets`、`views_on_mongodb_8_give_text_of_plain_values`，随机拼视图的兜底测试 `no_view_gives_more_than_its_collections`（每个视图用每种读法读，回复里出现敏感值的原文就失败，平常的视图和平常的 aggregate 比对普通字段的值；种子打印出来，`DBC_VIEW_FUZZ_SEED` 重放），随机拼成对猜测的 `guesses_that_differ_only_in_the_value_get_the_same_back`（同一条查询只差猜的值，两次答复要一样或者都拒绝；`DBC_GUESS_FUZZ_SEED` 重放）、`views_without_the_right_to_list_collections`（要开了认证的服务器，`TEST_MONGO_AUTH_URL`）、`a_write_to_a_view_is_not_counted`，`tests/qa.rs` 的 `mongodb_views_in_ask`、`mongodb_view_definitions_over_many_batches_in_ask`、`mongodb_ask_hides_what_the_ai_tools_hide`（含做出敏感名字的查询、对象转成的文字），`tests/ai.rs` 的 `mongodb_views_send_samples_by_what_they_read`、`mongodb_view_definitions_over_many_batches_send_no_samples`，`mongoviews.rs`、`mongoexpr.rs` 里的单元测试。
- **审批**：每个连接最多一个待批准；事件 `agent-approval` 让前端弹窗（窗口显示到前面 + 系统通知），`agent_approval_answer` 回答。SQL 的试运行只对 INSERT / UPDATE / DELETE（及只含它们的 WITH）做，DDL 和 MySQL 的 WITH 不试运行；试运行前先确认回滚得了（`pg_dry_run_check`：`pg_calls` 的试跑模式另外沿外键 CASCADE / SET NULL / SET DEFAULT 和分区递归找到所有会被改到的表，查它们的用户触发器、CHECK、默认值、索引表达式，有自建函数就不试跑；`mysql_dry_run_check`：表、视图背后的表、触发器写到的表都是 InnoDB，没有自建函数和存储过程，也没有 `GET_LOCK` / `SLEEP` 这类拒绝的内置函数（`dry_run_ok` 之外再按每种引号读法查一次），自建函数也按每种读法查，触发器的正文用 `SHOW CREATE TRIGGER` 的原文（`information_schema.TRIGGERS.ACTION_STATEMENT` 去掉了字符串里的转义，不是原文）、也按每种读法查，看不到触发器时也不试跑；语句或者触发器要改的表认不出来时——`INTO`、`UPDATE`、`DELETE … FROM` 后面不是名字，或者语句里一张要改的表也找不到，`sqltools::write_targets`——也不试跑；`INSERT … ON DUPLICATE KEY UPDATE` 查 `INTO` 后面的表，和 INSERT 一样试跑），否则用 EXPLAIN 的估算行数并写明原因。MySQL / MariaDB 上另外几条（2.0.0）：语句里有检查读不懂的部分（ODBC 的大括号、字符串外面的反斜杠、带名字的参数、两个名字连在一起写）不试跑，写明是哪一处（`dry_run_names`）；触发器正文和语句经过的视图定义里的调用只许名单里的内置函数（`MYSQL_FUNCTIONS` / `MARIADB_FUNCTIONS`，按版本，核对过的版本以外一个都不算内置；带库名、反引号、和括号隔着空白的 IGNORE_SPACE 那一批都算自建函数），触发器要写的表看不见也不试跑；经过的视图要看得到定义，在 `VIEW_TABLE_USAGE` 里列得出背后的表，再在只读事务里对每个视图 `EXPLAIN` 一次（带语句时间上限）排得出计划，才开始试跑。不试跑时批准窗口写“没有试跑（照样可以批准）”和真正的原因（REPLACE、`INSERT … ON CONFLICT` 说是这两种不试跑，以前说成“DDL 和这类语句”；MariaDB 上要改的表有不支持事务的（MyISAM 等），先说表的引擎，不说只是名字和别名撞上的序列）；执行前 `still_writable` 重新读配置和级别，`Agent::connection_changed` 在保存 / 删除 / 导入连接后取消级别已低于读写的等待；改过的语句重新检查、重新估算。危险语句的第二次确认在前端：SQL 用 `findDangers` + `confirmDangers`，MongoDB / Redis 用后端给的危险原因 + `confirmDangerousCommand`，和查询页一样。每个请求出现以后约 1 秒内「批准」不可用，鼠标和键盘都一样，从第一次画出来就是灰的（`useJustShown`，按请求的 id 算，见下面 2.0.0「刚换上来的按钮」）；接着上一个出来的请求，窗口顶上写明这是下一个请求（上一个是在这里答复的，还是没等到答复就结束了）。
  - 批准了却没有改成时，告诉 AI 工具的说法按走到哪一步来定（2.0.0，`Reached`）：没发到数据库的说“没有执行”；Redis 回了错误、这条命令又是整条被拒绝的，说“服务器拒绝了，没有执行”；SQL 语句有语法错误、服务器没有执行的，说“语句有语法错误，什么都没改”（`transaction::never_ran`）；SQL 的事务退回去了才说“已回滚”；别的说“可能已经改了一部分，请先查一下”。Redis 认不认得是整条拒绝，问 `COMMAND INFO`（`refused_whole`）：服务器不认识的命令没有执行；Redis 自己的命令先看完参数再改，报错就是什么都没改（脚本和 `MULTI` 不会被批准）；模块的命令可能写了一部分才报错，问不到 `COMMAND` 的账号也说不准，这两种都按“可能已经改了一部分”。测试：`tests/agent.rs` 的 `a_redis_write_the_server_refused_says_nothing_was_done`（单机、集群、哨兵；模块的那段要 `TEST_REDIS_MODULES_URL`）。
- **后台启动**：`--agent-background` 让窗口保持隐藏（`app_info.startHidden`，lib.rs 的 3 秒兜底显示也跳过），Dock 图标或审批弹窗会把它带出来。数据文件夹里的 `app.lock` 上的 flock 表示“应用在运行”（agent 是普通文件夹时 `agent/app.lock` 也拿着，给 1.7–1.15.2 看；agent 是链接时不经过它），shim 和卸载程序两处都看，用它判断要不要启动应用。
- **开发版和正式版**：数据目录不同，所以 socket 也不同；开发版不能被后台启动（没有 .app），shim 会说请先 `npm run tauri dev`。`DB_CLIENT_DATA_DIR` 只给测试用。
- **性能**：总开关关着时不监听、不起任务，空闲开销和 1.6.1 一样。开着时每次调用一次 socket 往返；list_tables 的往返（不算数据库时间）在 1–2 ms。

## 1.8.0：库的说明

```
数据目录/notes/<连接 id>.json        { version, databases: { <库>: DbNotes{tables, terms, examples} } }（notes/model.rs）
              <连接 id>.facts/<库>.json  { version, database, facts: DbFacts }（notes/facts.rs；一个库一个文件，库名有大写字母时文件名加 8 位哈希；读时 database 不符就当没有；旧的 .facts.json 读到时拆开）
              proposals.json        agent 的建议（notes/proposals.rs），紧凑 JSON
notes/store.rs   Notes：按连接缓存（Arc）；每个连接一把写锁，update(conn, db, |notes, now| …) 在锁里读快照 → 改 → normalize → 写临时文件 + rename → 换缓存；
                 put_facts / scrub_facts / forget_values 同样在锁里，只写这个库的事实文件；读不了（权限 / IO）报错，不当成空；坏文件改名 .bak-<时间>，take_damaged 让界面提示一次
notes/merge.rs   按项比较（表 / 列 / 术语 / 示例）：compare → 新增、相同、冲突；merge(take)；fill_empty（从注释导入只填空的）
notes/markdown.rs render / parse，顺序固定，错误带行号
notes/facts.rs   plan_sql（敏感列、derive 出的副本、被封的表（SQLite FTS）不进 SELECT；文本 left(…, 101)，二进制 / JSON / 数组只看 IS NULL）、
                 summarize、looks_like_enum、scrub（按标记删掉已收集的值）、mongo_facts、redis_facts
notes/comments.rs PostgreSQL：说明 → design::read::load + 改 comment → ddl::plan → design::apply::apply（一个事务）；
                 MySQL：SHOW CREATE TABLE 的列定义原文（design/mysql_create.rs）只换 COMMENT → 逐列核对 → 一条 ALTER … ALGORITHM=INSTANT + 表注释一条
commands/notes.rs 命令和事件（notes-changed、notes-proposals、notes-facts）；*_in 版本不依赖 Tauri，集成测试直接调
agent/notetools.rs get_notes、get_glossary、propose_notes；describe_extra / search_extra 加到 describe_table、search_schema
前端：stores/notes.ts（主包：每个库一份 Brief 的缓存 + 建议条数）、lib/notes.ts（类型、命令、纯函数）；
      lazy：components/notes/NotesTabView（库的说明）、TableNotesPanel（表的说明页，表数据页、表设计、库的说明里共用）
```

- **敏感标记只有一份**：说明页上的盾牌改的是 `agent/access.json` 的 `sensitive`（`notes_set_sensitive`），改完 `tools_changed`、断开 agent 的连接、删掉这一列已经收集的值（`forget_values`）。收集事实前用 `agent::derive` 展开（PostgreSQL 子表、生成列等），展开失败就不收集（fail closed）。
- **事实**：只在主人点了之后收集（`notes_facts_start`），生产连接要先调 `notes_facts_plan` 拿到全部语句和 token 给主人看，`confirmed` + token 才执行，执行前重新计划并核对语句和看到的一样。PostgreSQL 每张表 `BEGIN READ ONLY; SET LOCAL statement_timeout = 5000; SELECT …; ROLLBACK`，其他库用 tokio 超时 + 驱动的 cancel；取消时对正在跑的语句发 `cancel()`（中途停下的那张表不保留）。用单独的连接（`open_dedicated`），不占界面的会话。结果按表合并进这个库的事实文件（只收集一张表时其他表的保留）；写之前按当时的敏感标记（`Run::marks_now`）和开始时 derive 出的副本再过滤一遍。AI 助手设置里改了标记也会 `scrub_marked`。
- **1.7.0 不让 agent 读的，说明这条路也不给**：`notetools::is_sensitive` 看标记、derive 出的副本、被封的表（`SensitiveSet::table_blocked`），Redis 看 key 模式和敏感模式是否重叠；`get_notes`、`describe_table`、`search_schema` 对这些列不给值、值含义、常见值和范围。写回注释时敏感列（含副本）不写值的含义；Markdown 默认也不导出。
- **Brief**：`notes_brief` 给前端一份精简版（每张表的说明前两行、每个有说明的列一行 summary 和值含义），补全、侧栏、ER 图、表格悬停、⌘K 都只用它；第一次用到一个库时加载，`notes-changed` 时重新加载。补全把有说明的列换成带 `detail` / `info` 的 Completion，其余列还是字符串。
- **建议**：`propose_notes` 先在说明的副本上应用并 normalize（不合法的整批拒绝，错误写明第几条），通过后存进 proposals.json，发 `notes-proposals`。只有 `notes_proposal_accept`（主人点）会写进说明；改了再接受只对单条。上限：每条 6000 字、值 200 字、理由 500 字；每个（连接，库）300 条、每个连接 500 条（不分库和客户端：客户端名是 agent 自己报的）、每个客户端 500 条、一共 2000 条、合计 200 万字——满了整批拒收并把原因告诉 agent，从不丢旧的。库名先和这个连接的库列表比（Agent 里缓存 60 秒，不在里面就重新列一次），没有的库拒收。删除连接时它的建议总是删掉。
- **写回注释**：`notes_comments_plan` 生成计划和 token；`notes_comments_apply` 重新生成一遍，和预览的脚本不一样就拒绝（说明、敏感标记或表结构在预览之后变了）；生产连接要传入库名。MySQL 会话先去掉 `ANSI_QUOTES` / `NO_BACKSLASH_ESCAPES`，列定义原样取自 `SHOW CREATE TABLE`，只替换 COMMENT，生成后逐列再比一遍（除注释外不同就不写这一列），执行后再读一遍核对（`definition_changed`）。`ALGORITHM=INSTANT` 被拒（1845/1846/1847/4092）时不重试：这张表进 `needs_rebuild`，界面说明会重建表，主人同意后用 `allow_rebuild` 重新预览（语句不带 ALGORITHM，预览标出“可能重建表”）。表中途失败时 `partial` 列出已经生效的语句。PostgreSQL 一张表一个事务。执行的语句记进历史，之后清掉这个库的元数据缓存。
- **取消敏感标记**：`notes_sensitive_marks` 列出覆盖这一列的标记（是否正好是这个库 / schema）；`notes_set_sensitive` 只删正好的，有范围更大的标记时要 `include_broader`（界面先列出它们覆盖哪里）。
- **表设计器（MySQL）**：ZEROFILL、INVISIBLE 从 `information_schema`，SRID、COLUMN_FORMAT、STORAGE 从 `SHOW CREATE TABLE` 读出，`column_def` 原样写回，`columns_same` 也比较它们。
- **连接**：`delete_connection` 带 `keep_notes`；.dbconn 的 Entry 多了 `notes`（`ConnectionNotes`，不含事实），导入时文件里的说明逐项覆盖（`merge::take_all`），失败不影响连接本身的导入（`notes_error`）。

## 1.9.0：AI 写查询和核对

```
数据目录/ai/prefs.json         AiPrefs（来源、模型、effort、上限）+ 每个连接的 ConnAi{send, localOnly}（ai/prefs.rs）
       ai/requests.sqlite      请求记录（ai/log.rs）：每次一行；发出去的内容和回答 7 天后删，行 90 天（最多 5000 行）；
                               secure_delete，启动时和每天 prune 一次，删了东西就 wal_checkpoint(TRUNCATE)
密码存储  ai#anthropic / ai#openai   API key（release 是钥匙串，开发版是 0600 文件；和连接密码同一个 Secrets）
ai/http.rs       自己写的 HTTPS POST（tokio + tokio-rustls，和驱动同一套 rustls），SSE 逐行读；不加 reqwest
ai/context.rs    DbSchema（结构 + 关系 + 行数估计）→ pick（按问题、编辑器里提到的表、关系、术语挑最多 max_tables 张）→ render（Markdown：表、列、说明、术语、示例）；
                 render_samples（每张表最多 3 行，单元格截断）
ai/mask.rs       strip_userinfo（连接串的用户名密码、conninfo 的 user= / password=）、hide_error_values（报错里的值 → [已隐藏]）
ai/prompt.rs     各任务（generate / fix / explain / slow / notes）的 system 和 user；方言、MySQL sql_mode、Mongo 语法
ai/providers.rs  Prepared{source, model, system, user, schema} → preview()（「发送内容预览」，和真正发出去的一样）/ send_with(…, &mut sent)
                 （sent = 最后一次真正发出去的那份，去掉被拒绝的可选字段之后；429 / 529 / 5xx 按 retry-after 最多重试 2 次）：
                 Claude Code：`claude -p --output-format stream-json --include-partial-messages --tools "" --strict-mcp-config
                   --mcp-config '{"mcpServers":{}}' --no-session-persistence --setting-sources project --disable-slash-commands
                   --system-prompt … --json-schema …`，空的临时目录、env_clear（只留 HOME / USER / LOGNAME / TMPDIR / LANG / PATH），结束后删目录；
                 Claude API：Messages API 流式，max_tokens 64000，output_config.format（JSON schema）+ effort，可选 server-side
                   fallback（fallback 块之后的文字接在前面已写的后面——流式时已收到的内容不作废）；
                 OpenAI 兼容：/v1/chat/completions 流式，response_format json_schema；有 key 时只发 https 或回环地址（AI_KEY_PLAIN_HTTP）
ai/answer.rs     parse_answer（容忍代码块围栏、assumptions 是字符串）、partial_string（流式时先显示 explanation）
commands/ai.rs   build_in（发送级别 → 来源 → 结构（表和视图）→ 挑表 → 打码 → 样本）→ send_in（记录、超时、取消）；ai_run 用 Channel 推事件；
                 ai_preview 把构建结果留一份（PREVIEWED，按参数 + 标记 + 设置的 key，10 分钟），ai_run 带 previewId 且对得上时直接发它；
                 取消早于登记时记下 id，登记时马上停（Ai::cancelled）；
                 ai_lint_schema（核对用的结构，60 秒缓存；只回语句里出现的表，sqlNames）、ai_db_info（版本、sql_mode）
前端：lib/ai.ts（类型、命令）、lib/sqlLint.ts（核对规则，纯函数）、stores/ai.ts（每个标签页的 AI 条 / 核对面板开关）；
      lazy：components/ai/AiPromptBar、CheckPanel、AiSettings、AiConnTab、aiDiff（CodeMirror 的建议 diff）、plan（EXPLAIN 摘要）
```

- **AI 拿不到什么**：主机、端口、用户名、密码、连接串、SSH / TLS 设置从不进上下文（上下文只从结构、说明和编辑器内容生成）；编辑器里的语句、选中的文本、历史轮次先过 1.7.0 的 `redact`（字符串字面量里像密码 / token 的值换成占位），再过 `mask::strip_userinfo`（注释和字符串里连接串的用户名密码、conninfo 的 `user=` / `password=`），报错信息用 `scrub` 再去掉一遍；库里有敏感标记或者发送级别低于「可以发样本数据」时，报错再过 `mask::hide_error_values`：`)=(…)`、`row contains (…)` 和引号里的文字换成 `[已隐藏]`，语句里本来就有的名字（含 `schema.table` 的各段）保留，没闭合的引号把本行余下的都换掉；值列表隐藏到服务器自己的结尾文字（`) already exists`、`) is not present in table` 等）或本段最后一个 `)` / `}`（MongoDB `dup key: {…}`），引号后面紧跟着字的按值算到本行最后一个引号；上下文（PostgreSQL 的 `where_()`，放在 `DbError.data.context`）提到函数（任何语言）或错误码是 P0001 的整条隐藏，其他上下文丢掉；MongoDB `Document failed validation` 后面的细节整段隐藏。视图样本：`commands/ai.rs` 的 `view_refs`（PostgreSQL `pg_rewrite` → `pg_depend`，外加 `pg_get_viewdef` 里对 `guard::sql::pg_runs_sql_text` 列出的函数的调用——内置函数没有 pg_depend 记录；MySQL `VIEW_TABLE_USAGE` / `VIEW_ROUTINE_USAGE`；SQLite 用守卫的 `lex` 读视图定义，词、带引号的名字和字符串都拿去比表名，读不懂就是 `Opaque`）+ `sensitive_views` 求不动点：引用了带敏感列（或名字像敏感信息）的表、被拦的表、不知道的对象，或者判断不了（`Opaque`）的视图不读样本，它的列也算敏感副本；查询失败时所有视图都算。敏感列（1.7.0 的标记，经 `sensitive_for` 展开生成列、视图列等副本，每个发送级别都展开）只发列名和类型，不发说明里的值含义、不进样本；展开失败时拒绝发送（`AI_SENSITIVE_UNKNOWN`，fail closed）。表注释和列注释放在 `<db_comment>…</db_comment>` 里（里面的 `<` `>` 换成 ‹ ›，关不掉标签），system 提示声明 `<notes>`、`<db_comment>`、`<sample_data>` 里都是数据。MongoDB 样本也跳过名字像敏感信息的字段。样本只在连接设成「可以发样本数据」时才读（生产连接后端拒绝这个级别），每张表 `LIMIT 3`、最多 5 张表、5 秒超时；名字像敏感信息的列（`suggests_sensitive`）也跳过。
- **发送级别**：每个连接「不发 / 只发结构和说明 / 可以发样本数据」，默认只发结构；「只用本机或局域网模型」时只走 OpenAI 兼容来源，而且地址必须是本机或局域网（localhost、`.local`、回环、私有和链路本地地址）。生产连接最多「只发结构和说明」（`AI_PROD_SAMPLES`）。没设来源、来源不满足时返回 `AI_NO_SOURCE` / `AI_LOCAL_ONLY`，界面给出去设置的按钮。
- **从不自动执行**：AI 的回答只变成编辑器里的建议 diff（`aiDiff`：原文划掉、新文一块，接受 / 拒绝），接受只是一次带 `userEvent: "ai.accept"` 的编辑，可以 ⌘Z；之后照常 ⌘↵，走原来的危险语句和生产确认。接受后只跑 EXPLAIN（估算，不执行）给出行数估计和核对摘要。执行计划只接受一条语句，两层：`explain::statement::check` 用 `transfer::splitter` 数语句，再用 1.7.0 守卫的 `guard::sql::lex_with` 按每种引号读法各数一遍（PostgreSQL 反斜杠开 / 关；MySQL 再加 `SingleEscapes`（ANSI_QUOTES）和 `DoubleEscapes`；`Leniency` 放行优化器提示，没闭合的引号 / 注释算到结尾而不是报错），取最多的，多于一条返回 `EXPLAIN_MULTI`，守卫拒绝的（`/*!`、`U&`、不可见字符）返回 `EXPLAIN_REFUSED`（在生产写语句检查之前，什么都不执行）；`explain::run` 里每条 EXPLAIN 和 MySQL / SQLite 的实际执行都经 `one()` 走 `execute_params`（PostgreSQL 扩展协议、MySQL COM_STMT_PREPARE、rusqlite prepare），服务器本身只接受一条语句；前端 `lib/aiPlan.ts` 的 `notSingle` 先切分，多条时不估算、写明原因。「为什么慢」要 EXPLAIN ANALYZE 时先问（写语句的确认框写明会真的执行、在事务里回滚），生产连接不提供；它建议的 CREATE INDEX 只能复制或放进编辑器。
- **记录**：每次请求记来源、模型、连接名、token、首字和总用时、结果；内容（发出去的和回答）7 天后删。key 只在 HTTP 头里，写入前所有文本都过 `scrub`（含 key 本身），测试里检查记录和日志里没有 key。
- **核对**（`lib/sqlLint.ts`）：基于现有的 `tokenizeSql`，按层（子查询各自一层，记下 CTE 的名字；UNION 的每一段都是一层，末尾的 LIMIT 算到每一段）解析 FROM / JOIN / WHERE / GROUP BY，用 `ai_lint_schema` 的结构判断。`join_fanout`：`joinGraph` 从 ON、USING、WHERE 收集两表之间的等值条件（左右顺序无关）和被常量固定的列；一张表“唯一”要求某个唯一集合（整个主键算一组、唯一约束、外键指向的列）全被覆盖；不唯一的一边会让另一边的行重复——不分组时只在没选它的列时提示，分组时 COUNT(*) 在 GROUP BY 没覆盖被重复的表的唯一集合时提示，SUM / AVG / COUNT(列) 读被重复的表时提示；`x.col IS NULL` 的反连接不算。`eq_null`（SET 里只有赋值的 `=` 不算，CASE 里的和 `CASE x WHEN NULL` 算）、`not_in_null`（`NOT IN`、`NOT (x IN …)`、`<> ALL`，子查询读 CTE 时跟进只选一列的 CTE）、`no_where`（沿用 `dangerOf`）、`group_by`（MySQL 且 sql_mode 没有 ONLY_FULL_GROUP_BY；主键函数依赖不算，分组列经等值条件传递）、`between_date`（也认 `CAST('…' AS date)`、MySQL 的 `'YYYYMMDD'`）、`tz_literal`（PostgreSQL timestamptz 和不带时区的字面量，`date(col) = '…'`）、`big_table`（`readsWhole` 跟进 FROM 里的派生表和 CTE）。结构没读到时只跑不需要结构的规则。`sqlNames` 取语句里的名字，`ai_lint_schema` 只回这些表。
- **准确率小测**：`tests/ai_accuracy.rs` + `tests/fixtures/ai_accuracy.json`，比结果集不比 SQL（`same_result`：行数相同，gold 的每一列在结果里找到值完全一样的一列，再逐行比；多出来的列不算错）。

## 1.12.0：安全网（备份、快照、恢复、外面的改动）

完整设计在 [backup.md](backup.md)，这里只记模块之间怎么接：

- `src-tauri/src/backup/`：`crypto`（密钥、AES-256-GCM 分块）、`format`（记录、上限、不 panic 的读取）、`store`（目录、清单、安全写入、清理、`state/` 下的加密小文件）、`scope`（一条语句会动哪些表）、`before`（改之前的计划和执行）、`snapshot`、`restore`（预览、各种恢复方法、恢复前备份、撤销）、`nosql`（MongoDB、Redis）、`drift`（基准、自己的改动、比较、记录）、`export`、`policy`（每个连接的设置，`backups/policy.json`）。新模块都用 clippy `indexing_slicing` / `unwrap_used` / `expect_used` 模块级禁止。
- 入口都在已有的命令里：`execute`、`table_save`、`result_save`、`design_apply`、`table_op_run`、`schema_diff_apply`、`data_diff_apply`、`import_start`、`mongo_execute`、`redis_write`、`redis_command` 多了可选参数 `backup`（`auto` / `rowsOnly` / `skip`，不给就是 `auto`），先调 `commands/backup.rs` 的 `before_*`，备份不成功就返回 `BACKUP_DECISION` / `BACKUP_FAILED`，原来的操作不执行。agent 的写在批准之后走 `before_agent`。每个入口在执行前调 `own()` 记下要动的表（外面改动的比较据此不误报）。
- 前端：这些调用在 `lib/api.ts` 里套了 `backed()`：遇到上面两种错误就按需加载决定对话框（`stores/backupAsk.ts` + `components/backup/BackupDecision.tsx`），选了以后带上选择再调一次。确认框（`confirmAction` 的 `backup` 行、设计表的确认、批准窗口）里的那一行来自 `backup_plan` / `backup_plan_tables`，2 秒拿不到就不显示。「备份和恢复」标签页、预览、设置页、外面改动的横幅都是按需加载的文件；连上以后 1.5 秒在后台调 `backup_drift_check`。

## 1.15.1：改名 DBCubby

只换名字和图标。**不能改的**：identifier `dev.dbclient.desktop`（数据目录、defaults、钥匙串服务名都从它来）、可执行文件名 `db-client`、`.dbconn`、MCP 服务名 `dbclient` 和工具 `db_client_status`、`DBCLIENT_*`、内部标识 `__dbc_`、各种文件里用来识别的 `format` 标记。`i18n/scan.rs` 的 `names_that_must_not_change` 逐个核对，`the_old_name_is_gone` 和 `src/i18n/i18n.test.ts` 防止旧名字再出现在界面文字里（唯一的例外是 `renamed.rs` 的 `OLD_NAME`，提示里要说旧应用叫什么）。文件里的 `app`、`exportedBy`、开头的说明只给人看，读的时候不看，新旧名字都能读（有测试）。

- `src-tauri/src/renamed.rs`：
  - `ask_until_alone`：release 版启动时、读任何数据文件之前，如果同一个 identifier 的另一个应用开着（`NSRunningApplication`，按包名分出旧的；加上 1.7.0 起的 `agent/app.lock`），弹一个系统提示请主人先退出它，「继续」再查一次，「退出」就退出。先等 3 秒，刚退出又打开不会问。原因：每个存储都是打开时读一遍、保存时整份写回去，两个进程一起开着，后保存的盖掉先保存的（测试 `two_copies_overwrite_each_other`）。`--mcp` 进程不算，它不碰这些文件。
  - `view` / `dismiss`：旧应用还在 /Applications 或 ~/Applications 时提示一次，关掉后记在 `renamed.json`；1.15.0 不认识这个文件，也不动它。
  - 1.15.0 和更早的版本不检查，旧的后打开时由 `commands::renamed::watch` 监听应用启动和退出，窗口顶部提醒（`RenamedBanner`）。
- `src-tauri/src/agent/registered.rs`：读四个 AI 工具的配置，找出登记着这个应用的地方，分成 现在这个 / 旧应用 / 已经不在 / 另一份 / 只是提到。这是别的软件的配置，**拿不准就不改**，不为多支持一种写法加判断：
  - 同时满足三条才算我们的（`is_ours`，点「更新」时再核对一遍）：路径以 `.app/Contents/MacOS/db-client` 结尾；参数恰好是 `--mcp` 一个；那个 .app 还在时 bundle identifier 是我们的，不在时名字是 DB Client 或 DBCubby（可以带访达加的数字）。
  - 旧应用的路径出现在别的地方（`sh -c`、没有参数的登记、行内表、值后面的注释、读不懂的 JSON）只提醒一句（`Mentioned`）。整行注释、`mcpServers` 以外的 JSON 内容、读不懂的 `~/.claude.json` 不找。
  - Codex 按行读，只在没有多行字符串时成立，所以文件里任何地方有 `"""` 或 `'''`（注释里也算）就不提供「更新」；`args` 没有在一行内写完的也一样。
  - `update` 只在主人点「更新」并确认后执行。Claude Code 走 `claude mcp remove` + `add`（加失败就再加旧的），然后重新读文件，按里面真实的内容说已更新 / 旧的还在 / 登记没了（给出添加命令）；已经是第三个路径、或文件读不懂时只请主人打开文件看，不给命令（名字可能还占着）；登记名 `claude mcp add` 不收的、带自己设置的不走这条路。其他工具只替换那一个字符串，替换后重新解析，和原来比只差这一个值才写；临时文件从创建起就是 0600，`sync_all` 之后才改成原来的权限、rename。文件或所在文件夹只读、在访达里锁定时不替换。
  - 改了这里要跑 `scripts/registered-fuzz.py`：随机拼出 1 万个文件，用 Python 自己的 TOML / JSON 读取核对，`wrong` 必须是 0。
  - 已知限制：`claude` 命令卡住时没有超时，界面会一直等；替换文件不保留扩展属性和 ACL；检查和 rename 之间的一瞬间，那个工具自己写的内容会被盖掉；旧应用被改成别的名字、又已经删掉的，它的登记认不出来；Codex 的文件用 TOML 1.1 的多行大括号（`x = {` 换行再写）、里层又正好有旧路径的 `command` 时，可能改到里层那一个（仍然只改一个路径）。
- 两个应用 identifier 相同时系统怎么选（macOS 27.2 上用两个小应用实测）：都没开时按 identifier 打开的是版本高的；有一个开着就交给它，用 NSWorkspace 打开另一个也是；`open <路径>`（shim 用的就是带路径的）会真的再开一份，所以 shim 启动应用之前先看旧的是不是开着，是就直接告诉 agent。

### 图标

`assets/dbcubby.svg`（128 像素以上）和 `assets/dbcubby-small.svg`（64 像素以下，细节少、线条粗）是源文件，`scripts/icons.sh` 生成 `src-tauri/icons/` 和 `src/assets/dbcubby.png`，每个尺寸都从 SVG 直接画，重复运行得到一样的文件。

`.icns` 里**有意不放**普通屏幕（1x）的 16 和 32 像素：macOS 26 起系统会把形状不合它要求的图标垫上一块灰色底板，实测（27.2）1x 的 16 / 32 像素图不管边距、圆角、存储格式怎么调都会被垫，旧图标也一样；不放的话系统用 128 像素的图缩小，没有底板。Retina 屏用的 16@2x、32@2x 是简化的图，不受影响。

## 1.15.0：新手界面

完整设计在 [novice.md](novice.md)，这里只记模块之间怎么接：

- 模式只在前端：`stores/novice.ts`（`mode`、开关、简单模式下哪些表格标签页点了「编辑」、显示规则缓存；每个连接的「显示关联名称」「显示值的含义」开关在 `novice.json`，没设时按模式取默认：`fkLabelsOn` / `plainValuesOn`）。后端 `novice/mod.rs` 只存 `novice.json`（`detect` 在 `setup` 最开始、任何存储创建文件之前判断是不是全新安装）并按 `menu_simple()` 重建原生菜单；按模式改的只有外键名称的默认开关（`fk_labels_default`，和前端同一条规则，只是显示），没有任何保护看模式。`appInfo.novice` 带回启动时的状态，不多一次 IPC。
- 入口：`components/novice/SimpleHome.tsx`（首页和第一次的问题，`EmptyState` 里 lazy）、`MorePanel.tsx`（「更多功能」）、`GlossaryDialog.tsx`（`App.tsx` 的 `OnceOpened` 里 lazy）、`Term.tsx`（`<Term>` 和 `RelatedTerms`）、侧栏 `SimpleRowMenu`（「更多 ▸」里是同一个 `RowMenu`）、`CommandPalette` 的 `SIMPLE_COMMANDS`。
- 术语表：`src/i18n/glossary/{zh,en}.ts`，`loadGlossary` 按语言 `import()`。
- 大白话：`lib/plain/classify.ts`（按错误码，`DbError.data.sqliteExtended` 由 `drivers/sqlite.rs` 填）、字典模块 `plain`、`components/novice/PlainError.tsx`（`ErrorPanel`、保存失败横幅、问答、Redis 控制台、连接测试、核对 SQL 都用它）。确认框的总结行是 `ui/confirm.tsx` 的 `confirmSummary`，只加在最上面。
- 外键名称：命令 `fk_labels` / `fk_label_candidates` / `display_get` / `display_set_table`（`commands/novice.rs`，可测试的部分是 `labels_in` / `candidates_in` / `set_table_in` + `LabelDeps`）；语句和选列在 `novice/fklabels.rs`；连接在 `FkPool`（`agent::conns::Conns`，每个连接 + 库一条只读连接，跟着连接存储的变化丢掉）；敏感判断复用问答的 `ai_sensitive`。显示规则存 `novice/display.rs`（`notes/<id>.display.json`）。前端 `components/grid/noviceDisplay.tsx` 给 `EditGrid` 一个 `GridDisplay`（只改 `displayData`、画灰色名字、悬停原始值、右键菜单）。
- SQLite 写语句计数：`novice/sqlite_count.rs`，`commands/qa.rs` 的写语句预览调用。

## 1.14.0：问答

完整设计在 [qa.md](qa.md)，这里只记模块之间怎么接：

- AI 一侧是 1.9.0 的新任务：`ai/prompt.rs` 的 `Task::Ask` / `Summarize` / `Overview`（系统提示和用户消息在 `qa/prompt.rs`，JSON schema 和解析在 `qa/answer.rs`），上下文、打码、来源、请求记录都走 `commands/ai.rs` 的 `build_in` / `send_in`。`Turn` 多了 `assumptions`、`TaskInput` 多了 `corrections`；追问只带问题、理解和 SQL。
- 执行是 `agent/qaread.rs`：`check_text`（文本检查，复用 `guard::sql::check_read` 和 Mongo 的白名单）和 `run`（PG / MySQL 用问答自己的 `agent::conns::Conns` 槽位，只读事务 + `SET LOCAL`，连接池上按 1.7.0 的保存点和 advisory lock 处理；SQLite 每次 `open_agent`；Mongo `maxTimeMS` + limit）。执行前 `pg_before` / `mysql_before` / `sqlite_estimate` / Mongo explain 估计代价并找有副作用的函数；`ai_hidden_sql` 用 `sqltools::column_sources` 找每列的来源，算出来的列再看执行计划（`pg_plan_reads_sensitive`、`used_columns`、SQLite `agent_reads` 的 authorizer）判断有没有读敏感列。错误文字在 `i18n::agent_recorded` 里生成，再用 `i18n::shown` 换成界面语言。
- 命令 `commands/qa.rs`：`qa_ask`（返回回答和 `Decision`：none / auto / confirm / write，判断不执行）、`qa_run`、`qa_cancel`（中止任务、服务器上取消、丢掉槽位）、`qa_summarize`（只用内存里留的前 30 行，不落盘）、`qa_overview` / `qa_overview_get` / `qa_overview_save`（可选只填空着的表说明）、`qa_history_*`、`qa_conn_get` / `qa_conn_set`、`qa_settings_get` / `qa_settings_set`、`qa_use_claude_code`。`Qa` 状态：`QaStore`（`qa/store.rs`：`qa/settings.json`、`qa/history/<id>.json`、`notes/<id>.overview.json`）、自己的 `Conns`、每个连接一把锁、正在跑的请求表。`save_connection` / `delete_connection` 顺带丢掉问答的连接、删历史和设置。
- 前端：标签页种类 `qa`（`stores/tabs.ts` 的 `openQa`），`components/qa/QaTabView.tsx` 按需加载；`lib/qa.ts` 是命令和追问链（`turnsFor` / `threadOf`），`lib/qaSummary.ts` 在本机填结论；表格和图表复用 `ResultGrid` 和 1.3.0 的 `LazyChart`。会改数据的问题用 `tabs.newQuery` 放进查询页，不执行。

## 1.13.0：数据库体检

完整设计在 [health.md](health.md)，这里只记模块之间怎么接：

- `src-tauri/src/health/`：`mod.rs`（调度：按库类型排好的步骤、每项 10 秒和整次 60 秒的上限、停止、`Progress` 事件，原因代码统一由 `reason_of` 从错误里认）、`model.rs`（`Run` / `CheckResult` / `Finding` / `HealthFile`，只存代码和数字；`HealthStore` 写 `health/<连接 id>.json`）、`guard.rs`（PG / MySQL 只读事务的开头语句，MongoDB / Redis 命令白名单——发送前唯一的出口检查）、`classify.rs`（列名候选、哈希格式、手机号 / 身份证 / Luhn、主机分类，纯函数）、`sample.rs`（抽样值只在这里判断，`Zeroizing`）、`pg.rs` / `mysql.rs` / `sqlite.rs` / `mongo.rs` / `redis.rs`、`common.rs`（访问安全、默认密码、备份，各库共用）、`project.rs`（项目文件里的 service_role key，只回文件和行号）、`fix.rs`（修复 SQL 的计划，不执行）。新模块都用 clippy `indexing_slicing` / `unwrap_used` / `expect_used` 模块级禁止。
- 体检用 `AppState::open_dedicated` 开自己的一条连接（和标签页同一套参数、SSH 和 TLS），不占用标签页的会话，一步被切断后重开；PG 经事务模式连接池时每一步一个事务、只用 `SET LOCAL`。
- 命令 `commands/health.rs`：`health_load`、`health_start`（后台任务，`EVENT_HEALTH` 推进度和结果，结束后写文件）、`health_cancel`、`health_ignore`、`health_fix`（返回 SQL 计划或 AI 文字用的结构，不执行）。`delete_connection` 顺带删体检文件。
- 前端：标签页种类 `health`（`stores/tabs.ts` 的 `openHealth`），`components/health/HealthTabView.tsx` 和 `FixDialog.tsx` 按需加载；文字全部在 `lib/healthText.ts` 由结构化的发现生成（界面、AI 文字、Markdown 导出共用一套，`forAi` 时去掉账号名和地址）；`lib/health.ts` 做新 / 已修好的比较和忽略。修复的执行是 `newQuery` + `tabs.run`，走查询编辑器原来的确认、生产保护和改之前备份。

## 1.17.0：重开恢复标签页、在库里查找、报告问题

- **重开恢复标签页**：后端 `store/open_tabs.rs`（`OpenTabs`，`setup` 里只建对象、不读文件）：前端交来的标签页先查密码（`holds_secret`，即 `store::secret::has_secret`，看到密码这一段文字不存；按文字的哈希记住结果，和标签页的库类型无关），最后一次变化 2 秒后写 `open_tabs.json`（`rewrite_private` + 替换，只有本人能读；是链接就不读不写），有事务刚开时马上写，退出时写 `closedCleanly: true`（不用问就退出的路径先等前端最后一次交来，最多 400 ms，`commands/library.rs`）。读不懂、版本更新的文件改名成 `.bad` 留着。开关在 `app_prefs.json`（不放 settings.json：1.16.0 改设置时会整个重写它）。命令 `open_tabs_load` / `open_tabs_put` / `app_prefs_get` / `app_prefs_set`（`commands/library.rs`；`open_tabs_put` 是 async，检查放在 `spawn_blocking` 里，不占主线程）。启动时删掉被强行结束留下的 `open_tabs.tmp-…` / `app_prefs.tmp-…`（只认这个名字加 8 位小写十六进制、只删普通文件）。关窗口（×、⌘W、Ctrl+Shift+W、Alt+F4）没有定时任务开着时走 `request_quit`，和「退出」一样先等前端最后一次交来。前端：`lib/openTabs.ts`（每个标签页存什么、上限；交给后端一次一个，排队按顺序）、`lib/openTabsStart.ts`（连接列出来以后才读，窗口已经显示；放上去的标签页 `dormant`，点到才走原来的打开流程）、`stores/tabs.ts` 的 `savedTab` / `restoredTab` / `restoreTabs` / `wakeTab`。
- **在库里查找**：`src-tauri/src/find/`：`mod.rs`（任务、每张表的时限、停止、进度事件 `find-progress`；值只在内存里）、`relational.rs`（PostgreSQL / MySQL：自己的连接，每台服务器最多 2 条，每张表一个 `READ ONLY` 事务、一次扫完所有列；停止时在服务器上取消）、`sql.rs`（哪些列装得下这个值、比较语句、`LIKE` 用 `!` 转义、MySQL 先 CONVERT 成 utf8mb4）、`sqlite.rs`（只读打开，`dbc_fold` 做 Unicode 大小写；这个函数从 1.17.0 起注册在每个 SQLite 连接上，`drivers::sqlite::register_fold`）、`mongo.rs`（抽样得到字段路径，最多 8 层，`find` / 计数带 `maxTimeMS`）、`redis.rs`（`SCAN MATCH` 用转义过的模式查 key 名，值用 key 查看器的分页读取抽样）、`guard.rs`（MongoDB / Redis 命令白名单，发送前唯一的出口检查：Redis 靠 `drivers::redis::RedisConnection::restrict` 让驱动逐条检查，MongoDB 的命令都在这里拼、查过再发）。命令 `find_start` / `find_stop`（`commands/find.rs`）。前端：`stores/find.ts`（面板开着就在，关掉才停）、`components/find/FindPanel.tsx`（按需加载的侧面板）、`lib/find.ts`（进度事件的归并、值的样子决定能选哪些列类型、结论的说法；点结果时表格的筛选条件由后端给出）。详见 [find.md](find.md)。
- **报告问题**：`src-tauri/src/report/mod.rs` 把收集到的事实写成纯文本（只有类型、版本、设置、错误码；名字和原样的报错要勾选才放，路径换成 `~` / `%LOCALAPPDATA%`，窗口传来的文字压成一行、去掉方括号，不能伪造一节）；`report/crash.rs` 是 panic 钩子，写 `last_crash.json`（时间、版本、构建、`文件:行:列`、线程名，不写 panic 的消息），30 天以上的读到就删；`store/recent_errors.rs` 记应用自己后台的错误（内存里，最多 50 条）。命令 `report_text` / `report_save`（`commands/report.rs`）。前端的命令失败由 `lib/invoke.ts` 记下：所有 `invoke` 都经过它（`invoke.test.ts` 扫源码，别处不能直接用 Tauri 的 `invoke`），`lib/report.ts` 只留最近 50 条的命令名、错误码和标签页种类，等待用户决定这类流程里的代码不算错误。对话框 `components/report/ReportDialog.tsx` 按需加载。
- **MariaDB / MySQL 5.7 两步换表**：见 [backup.md](backup.md)（换表的记录在 `backups/own/<连接>.swaps.json`，1.16.0 不读）。
- **本机存着的密码（1.17.0）**：输出要么原样、要么整段不要，不再存或发出遮过的文字（遮的位置靠猜，会猜错）。`store/secret.rs`：只有一个判断 `has_secret_any(文字)` = `store/loose.rs` 的宽松规则看到密码，或五种库类型的 `store/redact.rs::redact` 里任何一种会改字；原文和 `normalized`（NFKC、去掉零宽字符、解开 `%XX`）各查一遍。什么都可能粘进任何一种连接的编辑器，所以只看文字、不看当前连的是什么库（1.17.0 发布前第五次检查以后；`has_secret(kind, …)`、`kept(kind, …)`、`old_has_secret(kind, …)` 还带着类型参数，结果和 `has_secret_any` 一样）。`kept` / `kept_any` / `kept_of` 返回原文或 `NOT_KEPT`（「这条语句里有密码，没有记下」，前端 `src/lib/notKept.ts` 只在完全相等时换成界面语言，这种条目不给复制、在编辑器里打开、再执行）。`store/loose.rs` 是不分库类型的规则（口令词后面跟 `=`、`:`、引号里的值、`{…}`（ODBC）、XML 元素正文（`<password>…</password>`、`name="…password">…<`）、`is '…'`、括号说明、下一行注释、JSON 键和路径、`PASSWORD` / `IDENTIFIED` 后面拼接的字符串；口令词后面跟说明是哪一个的词（`SECRET_KEY_BASE`、`_PROD`、`_V2`，`qualifier`）；中间隔空格的 `api key` / `access key` / `private key` / `secret key`；`密码` 后面先有 `都` / `一律` / `统一` 之类再接 `是` / `为` 或 `改成` / `设为`；`协议://用户:密码@`，没有协议头的 `用户:密码@主机`（服务名、`localhost:端口`、端口写成名字的 `:PORT` / `:${PORT}`、Oracle 的 `:1521:ORCL`、Go 的 `@tcp(…)`，`host_like` / `port_end`）；`?password=`；`PGPASSWORD` / `MYSQL_PWD`；`-p…` / `--password`；`APP_KEY=base64:…`；MongoDB、Redis 的写法；差一个字母的口令词，只限 `keyword_itself` 文档里列的几个；任何位置的 JWT（`eyJ` 开头、点号隔开的三段 base64url，分别至少 16、16、20 个字符，`jwts`，只往前读一遍），线性时间。列名、`''`、`NULL`、`IS NULL`、完整写出的占位符（`placeholder_whole`：`?`、`?1`、`$1`、`:name`、`@name`，格式化的 `%s` / `%(name)s` / `%NAME%`、模板的 `{name}` / `{{ x }}` / `${X}` / `${{ x }}` / `$(…)` / `$NAME`，后面紧跟值的结尾；`$`、`@`、`:` 后面 4 个字符以上、字母数字混写、没有下划线的名字算值，`$` 后面全大写的除外；`format('… %L', '…')` 这种后面跟着字符串参数的除外；以别的符号开头的值都算，`Scan::signed`；`(x)…` / `[x]` 只认里面一个像密码的词，`Scan::enclosed`；`{` 不是对象就算，`Scan::braced`；`-` 后面跟空格或数字不算）、不带字符串的函数调用（`MD5(?)`）、口令词后面直接跟的说明文字不算；`密码` 后面的数字跟着单位或范围（`位`、`个`、`字符`、`以上`、`到`、`~`…，`count_at`）或者 `后六位`（`derived`）是在说长度，`bcrypt`、`NULL`、`varchar(…)` 是在说怎么存（`cjk_not_value`），都不算；`redact.rs` 在字符串和 Redis 参数里找 `password=` 时，值算不算也问宽松规则（`loose::value_follows`），两边一致；带引号的名字和 SQL 要名字的位置（`TABLE` / `INDEX` / `ON` / `KEY` 后面）后面跟 `(` 不算函数调用（`named_by_sql`）。注释里判断一个像密码的词是不是在模板里（`in_template`），找两边的空格和看模板都只在前后 256 字节以内。用的地方：草稿（`open_tabs::holds_secret`，不存）、查询历史、备份目录的「来源」、agent 活动记录、AI 请求记录、问答历史、定时任务的报错（整条换成 `NOT_KEPT`）、Redis 控制台上下键历史和参数值（`src/lib/keptLocally.ts`，含密码的不存，读出来时也按 `textsWithSecrets` 再查一遍）、发给 AI 的内容（`commands/ai.rs`，有密码不发，`AI_HOLDS_PASSWORD`）、报告里原样的报错（`report::raw_for`：发出去的语句里有密码就整段不附，`WITHHELD`）。服务器的报错不跑宽松规则：`secret::server_error` 只遮 URL 里的密码（`mask_urls`），把服务器复述输入的那段（MySQL `near '…'`、PostgreSQL `at or near "…"` 和 `LINE n:`、Redis `with args beginning with:`）换成「…」；引起报错的语句有密码时报错也换成 `NOT_KEPT`（定时任务只留错误码）。界面上当场显示的报错不经过它。旧数据：命令 `stored_passwords_scrub` 每次运行一次，窗口显示 5 秒后由 `App.tsx` 调，在 blocking 线程里查一遍：`secret::old_has_secret`（`has_secret`，或有口令词又有 `***`，`old_masked`）为真的换成 `NOT_KEPT` 或删掉。各处先数一遍（`count_*`，不改），总数大于 0 时往数据目录的 `stored-passwords-scrub.log` 写一行 JSON（时间、版本、各处条数，不含内容，留最近 50 行），再动手。SQLite 文件旁边的 `.checked` 记到哪一行，下次只查新的（规则版本 `SCRUB_RULES` 变了就从头查）。**1.17.0 发布以后再改判断规则**（`loose.rs`、`redact.rs`、`secret.rs`），`store/history.rs` 和 `agent/log.rs` 的 `SCRUB_RULES` 都要加 1，不然 1.17.0 原样记下的旧条目不会再查；发布前改不用加（从 1.16.0 升上来时还没有标记文件）。删改用 `secure_delete` + `VACUUM`；JSON 和备份目录写临时文件再替换；备份文件本身不动。
- **先赋给变量再用的密码（1.17.0，`store/uservar.rs`）**：编辑器一条一条执行，`SET @p = '…'` 单看没有口令词。`password_vars`（用在放密码位置的 MySQL 用户变量）和 `assigned_vars`（赋值的变量）读语句；`Used` 按连接记这次运行里用在密码位置的变量，查询历史、agent 活动记录、问答历史各一份，记下用变量的条目时把同一个连接里给它赋值的条目换成 `NOT_KEPT`，备份目录的「来源」跟着换；旧数据重扫用 `uses_by_conn`（1.16.0 遮掉变量名的 `***` 记作 `HIDDEN`）。不分连接的地方用 `Linked`（`AppState::linked`）：三份 `Used` 的并集，加上打开着的标签页文字里用到的（`OpenTabs` 每次收到标签页时 `set_open`）。问它的有：重开时恢复的标签页（`open_tabs::check_linked`，给这些变量赋值的标签页不存文字；`Used` 新记一个变量时通过 `Linked::listen` 调 `OpenTabs::recheck`，在记历史的那个线程上马上重写文件）、`texts_with_secrets`（WebView 里存的 Redis 历史和占位符值）、发给 AI 的内容（`commands/ai.rs::not_linked`）、报告里原样的报错（发出去的文字给这种变量赋值就当作有密码）。只会多换、多不存，不会少。

## 1.18.0：应用内更新、AI 工具的连接不断

### 更新

后端在 `src-tauri/src/update/`，每个文件开头写了自己管什么。

| 文件 | 管什么 |
| --- | --- |
| `verify.rs` | 验签名、读 `latest.json`、比版本号。不碰网络、磁盘和设置；签名工具 `tools/update-signer` 编的是同一个文件 |
| `config.rs`、`site.rs` | 地址和公钥，编译时写死；测试版的入口（Cargo feature `update-test`） |
| `fetch.rs`、`proxy.rs` | 只走 HTTPS 的下载，自己跟跳转；系统里的 HTTP 代理 |
| `state.rs`、`commands.rs`、`prefs.rs` | 每天一次、当前走到哪一步、`updates.json` |
| `mac.rs`、`win.rs`、`pending.rs` | 装上去；Windows 上“正在更新”的标记 |
| `notes.rs`、`problem.rs` | 更新说明的纯文本显示；出错的原因和说法 |

- **什么时候查**：窗口显示 10 秒后；之后每 15 分钟看一次离上次查成有没有满 24 小时（没查成的隔 1 小时再试）（按墙上的时钟，睡眠也算；上次的时间在未来就当没查过）。前端只在 `update://changed` 之后重新读一遍状态。
- **请求里有什么**：路径、`Host`、`Accept: */*`、`Connection`。没有 User-Agent、版本、系统和语言。
- **`latest.json` 的外层只有两项**：`signed`（一段文字）和 `signature`（它的签名）。格式的名字 `format` 写在 `signed` 里面。应用先验签名，再看格式：只有我们签过名的内容，才能说“格式不认识，请到下载页手动下载”。**外层以后也不能改**，1.18.0 只认识这一种；要换格式就换 `signed` 里面的。里面多出来的项应用不管，所以加东西不用换格式（dmg 的大小和 SHA-256 就是这样加的，只有 `update-sign.sh verify` 用）。
- **以后写 `latest.json` 的规矩**（1.18.0 认得到什么；它已经发出去，改不了了）。碰了下面“不能”的任何一条，1.18.0 会说“更新信息的内容不对……先不要从下载页安装”，装着它的人就卡住了：

  | 可以，1.18.0 照常更新 | 不能 |
  | --- | --- |
  | 加新的平台、加新的字段，哪一层都行 | `notes.zh`、`notes.en` 少一个，不是文字，或超过 4000 个字 |
  | 换安装包的文件名：只用英文字母、数字、`.`、`-`、`_`，最多 100 个字，不以 `.`、`-` 开头，没有 `..` | 文件名里有空格、中文、`+` 等别的字 |
  | 版本号写成 `2027.8.1` 这样，每段最多 5 位 | 版本号带 `v`、`-beta`，不是三个数字，或有 `08` 这样的零 |
  | 安装包最大 200 MB（200 × 1024 × 1024 字节） | 没有 `date`，或带了时间（只能是 `2027-01-10` 这样） |
  | `system`（最低系统）不写，或写成 `13.0` 这样的数字 | `system` 写成 `macOS 13` |
  | 换 `format`：1.18.0 会请人到下载页手动下载；要用同一把密钥签，外层不变 | `sha256` 没有，或写成大写 |
  | | 整个 `latest.json` 超过 64 KB（每种语言都写满 4000 字，大约放得下 5 种语言） |

  标签一直是 `v<版本>`：下载地址是应用按这个规则拼的。真要改右边的任何一条，就同时换 `format`，或者另放一个新的文件名，`latest.json` 照旧。
- **两层签名（minisign）**：`latest.json` 里的 `signed` 整段一个签名，核对过才读里面的任何内容；每个安装文件自己还有一个，签名的备注里写着版本、文件名和系统，别的版本、别的系统的文件顶替不了。大小和 SHA-256 也写在签过名的那段里。版本必须比现在的高；装之前再核对文件自己写的版本（Mac 是 Info.plist，Windows 是版本资源）。
- **安装文件核对完以前只在内存里**，磁盘上没有没核对过的东西。
- **Mac 的安装**：`.app.tar.gz` 解到同一个磁盘上的工作文件夹，核对标识、版本、`codesign --verify --deep --strict`，问完“退出”要问的，再用 `renamex_np(RENAME_SWAP)` 一步对调。任何时刻“应用程序”里都有一个完整的应用。旧的由新版本启动后删掉。磁盘不支持对调（exFAT）时分两步改名，中间断电的话原来的位置上没有应用（写在已知限制里）。换上去的没通过检查、旧的又放不回来时，旧的那一份改名留 30 天，窗口里写明在哪。
- **Windows 的安装**：见 [windows.md](windows.md)「更新」。
- **准备好的更新归准备它的那一份**（`hold.rs`）：工作文件夹上拿着一把锁，进程一结束就松开。同一个用户同时开着的另一份 DBCubby（比如两个位置各有一个 DBCubby.app，数据文件夹是同一个）启动时会清理更新留下的东西，锁着的不动。清理只碰自己这个用户的文件夹，所以别的用户碰不上。
  - 建好文件夹和上锁是两步，所以空的、创建不到一分钟的工作文件夹也不动（2.0.0，`hold::being_made`）：按创建时间算，时间在将来的（时钟往回调过）照旧清；里面有任何东西就照旧看锁。
  - 建文件夹和上锁这一整步（2.0.0，`hold::make_held`）被别的拷贝打断，文件夹被拿走（报“找不到”或者“参数不对”）时，换一个新文件夹重来，最多 3 次；别的错误照旧马上报。上了锁以后等 50 毫秒再确认文件夹还在：上锁前刚看过、正要删它的那一份，这时已经删完了。同时开着的是不认 `being_made` 的 1.18.0 时，也靠这一步过去。
  - 清理时不删 `update/` 文件夹本身，空的也留着（2.0.0）：别的拷贝可能正在里面建工作文件夹。Windows 卸载时勾了“同时删除我的数据”，它和数据文件夹一起删掉。
  - Windows 上锁的是文件夹里的一个文件：建好这个文件和上锁之间的那一下，也由上面的重来盖住。开着的文件所在的文件夹改不了名，所以不用“先起别的名字、上了锁再改名”。
- **换密钥**：应用只看包是不是用它自己认的公钥签的，不看包里写着哪个公钥。所以用旧密钥签一个版本、里面写新公钥，1.18.0 会照常装上，之后认新密钥（`mac_tests.rs::signed_with_the_old_key_and_bringing_the_new_one`）。签名工具现在不做这样的包，见 [release-steps.md](release-steps.md)「出了问题」。
  - **过渡那一版要改读 `latest-2.json`**（只是定下来的办法，**现在不做，真的换密钥时才做**）。从它起每个 Release 放两个文件：`latest-2.json` 用新密钥签，写最新的版本；`latest.json` 一直是过渡那一版的，用旧密钥签，每次原样再放。过渡那一版的 Release 不能删：`latest.json` 里的安装文件在它那里（`Release::path`）。
  - 不这样做有两个缺口：刚更新到过渡版时，GitHub 上的 `latest.json` 还是旧密钥签的，新的应用会说签名不对；新密钥签的 `latest.json` 一发布，没装过过渡版的人就再也更新不了。1.18.0 不用为此改什么。
- **一次查找总有个头**：连接、每一段内容和整个下载都有时间和大小的限制（`fetch.rs`），服务器一点一点地发也拖不住它。
- **编出来的是哪一种**：`config::stamp` 把“正式 / 测试、公钥、地址”写进程序，`scripts/check-build.sh` 和签名工具从程序的字节里找它。第三种是 `UPDATE-CHECK`：公钥和地址都是正式的，版本号低一点，用来在上传以后真的从 GitHub 更新一次（`scripts/update-check-build.sh`），签名工具见到就拒绝。
- **版本号只有一个来源**（2.0.0）：`build.rs` 从 `tauri.conf.json`（或者 `tauri build --config` 传进来的 `TAURI_CONFIG`）读 `version`，设成 `DBCUBBY_VERSION`；程序里都用 `crate::VERSION`，AI 工具那一侧的 `db-client --mcp` 也是，所以 `UPDATE-CHECK` 包的 `--mcp` 也认得出正在进行的更新。程序里还写着 `dbcubby-version:<版本>;`，`scripts/check-build.sh --version <版本>` 对不上就拒绝。
- **自己编译的版本**（2.0.0，`update/kind.rs`）：只有打包脚本（`scripts/release.sh`、`scripts/windows-package.sh`）设 `DBCUBBY_OFFICIAL=1`，编出来的才是 `official`；正式打包时没有 `src-tauri/update-key.pub`，`build.rs` 直接报错。别的都是 `self-built`（开发版、测试、别人从源码自己编的）：程序里不放公钥，所以不查更新，也核对不了、装不上正式版的更新包，改过代码的人不会被正式版盖掉。「关于」里写「自己编译」（开发版照旧写「开发版」），更新窗口说“这是自己编译的版本，不会自动更新”，报告问题里写 `(self-built)`。标识和数据文件夹不变：代码没改过的自己编译版和正式版用同一份数据。
- **程序里没有这台电脑的路径**（路径里有账户名）：`scripts/hide-paths.sh` 用 `--remap-path-prefix`（Rust）和 `-ffile-prefix-map`（C）把它们换掉，`check-build.sh` 再找一遍 `/Users/<名字>/`，有就停下。
- **备份签名密钥**（2.0.0，`scripts/update-key.sh copy-backup`）：签名工具先查这一条的访问名单是空的，再读密钥（macOS 问的是 `update-signer`，不是 `/usr/bin/security`），放进只在这台 Mac 上的剪贴板，标上 concealed、transient（剪贴板历史工具不记）；按回车或 60 秒后清掉（墙上的时间也看：Mac 睡眠醒来已经过了 60 秒就马上清），Ctrl+C、出错也清，期间复制了别的就不动；放进剪贴板和记下“要收回”在一起做完以前，Ctrl+C 会等着；做完再查一次访问名单。签名时访问名单不空也会提醒（`tools/update-signer/src/clipboard.rs`、`main.rs`）。
- 还没做的：签名脚本被 `kill -9` 时，终端里 Ctrl+Z 不再管用，临时文件夹留着。没法完全避免，写在步骤里了。
- 在本机从头到尾试：`scripts/update-test.sh`。发版本的步骤：[release-steps.md](release-steps.md)。

**签名挡得住的**：文件被换、签名不对、公钥不对、`latest.json` 被改、拿旧版本冒充新版本、拿 Mac 的包冒充 Windows 的。

**挡不住的**：

- 有人拿到了私钥。
- 有人能改公开仓库，一直放着旧的 `latest.json`：用户不会知道有新版本，但也装不上别的东西。
- 这台电脑上已经有恶意程序。它可以直接改 DBCubby 或数据文件夹。
- 应用自己写到磁盘上的安装程序没有“从网上下载”的标记，SmartScreen 不会再检查它。来源靠上面的签名保证。

### AI 工具的连接（`agent/relay.rs`）

`db-client --mcp` 是 AI 工具启动的一个小进程，把标准输入输出接到应用的 socket（Windows 是命名管道）。1.17.0 以前是原样转发，应用一退出连接就断。现在按行转发：

- 记住 AI 工具说过的 `initialize`。应用没了以后，下一个请求到时再连现在开着的应用，把那一句重新说一遍，再发这个请求。没有应用开着时，等最多 10 秒，正在更新时最多 30 秒，然后答复“没开着”。应用开着、服务还没有好，再多等 6 秒才请主人去检查。接上以后它从不启动应用。同时来的几个请求只等一次：刚等过 5 秒以内的，后面的只看一眼。
- 一个请求只在交给应用以后才算“发出去了”。应用在收到它之前就退出了，交给下一个应用；连着 3 个都这样就答复没做，不会没有答复。
- 一开始就连不上应用（总开关没开、正在更新、没有反应）也进这里：`shim.rs` 的 `Alone` 在这个进程里答复，只有一个工具 `db_client_status`，说明为什么。每个请求都再找一次应用，找到了就把会话接过去，并通知工具变了。能不能查、能不能写只由应用判断，这一侧什么都不放行。
- 应用退出时还没有答复的请求，答复“不知道做没做完”，**绝不重发**：可能已经写了数据。
- 两边的 MCP 版本对不上时说明白，请重新打开 AI 工具。
- 换了应用以后工具可能不一样，所以发一次 `notifications/tools/list_changed`。
- **暂停**记在 `agent/paused`（里面只有暂停的时间，读的时候只看它在不在），先在内存里生效再写。启动时有它、或者看不出有没有，都算暂停；只有主人点“恢复”才删。不记的话，应用一重开 AI 工具就自己接上、接着查，主人并没有点恢复。写不成或删不掉时告诉主人。1.17.0 不认识这个文件。

### WebView 里的旧记录（`src/lib/webStorage.ts`）

删掉 localStorage 里的内容时，WebView 只记一笔“删了”，旧的字节还在它的文件里。第一次打开时把（已经清干净的）内容读进内存，用系统的接口清空本地存储（WebView2 的 `ClearBrowsingData`、WebKit 的 `removeDataOfTypes`；它们会重写文件），再写回去。清的时候新写的内容以新的为准；写回后隔一会儿再核对，全对上才记成做过了。

## 2.0.0：开源组件

- **开源组件**（`licenses.rs`）：程序带着 DBCubby 自己的许可（`LICENSE`、`TRADEMARKS.md`、`LICENSE-WEBVIEW2.md`）和 `THIRD-PARTY-NOTICES.txt`，由 `build.rs` 用 gzip 压缩后放进程序（大约 80 KB），打开时才解开。Mac 在「帮助」菜单，Windows 是「关于」里的按钮。
- `THIRD-PARTY-NOTICES.txt` 由 `scripts/third-party-notices.mjs` 生成并提交。Rust：按 `cargo tree --edges normal` 列出 Mac（aarch64-apple-darwin）和 Windows（x86_64-pc-windows-gnu）真正编进程序的包，过程宏也算（它们写出的代码在程序里），编译脚本和测试用的不算；`cargo metadata` 会多列出没有功能打开的可选依赖，只用来查每个包的信息。JavaScript：在内存里做一次正式打包，列出实际用到的模块所在的包。每个包自带的许可文件原样抄进去，同一段文字（不计空白）只写一次；“MIT 或别的”任选的只抄 MIT 那一份；没有许可文件的，用同一个仓库里另一个包的，没有就要求原文已经在说明里，不然停下。Windows 安装包里的 WebView2Loader.dll 用微软 WebView2 SDK 的许可（`scripts/third-party/`），dll 一变就停下，要求重新核对版本和许可。
- 源码文件里的说明：有的包从别处抄了代码，在源码文件开头带着自己的许可或版权（比如 mongodb 里一段 MIT 的代码，tao 里 W3C 的说明）。生成脚本看每个包的源码文件（tests、examples 这类不编进程序的文件夹不看）里的全部注释，不只开头：写的许可和包本身的不一样，或者代码中间有一段版权声明（比如 cookie 里从 static_assertions 抄来的几行），就要求 `scripts/third-party/inside.json` 里有一条（同一个包有两个版本时每个版本都算）：要抄的写行号或者旁边的许可文件，连同那段文字的 sha256；不用抄的写原因（只在测试里、只在 Linux 上、说的是别的东西）。没写的、文字变了的、已经查不到的都停下。写在文件开头、同一个许可、别人的版权的（比如 ryu 的原作者）查不出来，看过以后手写一条（`by_hand`）。
- 编译和安装时带进来的：Rust 标准库、Windows 上 mingw-w64 和 libgcc 静态链接进去的部分（GCC 运行库例外）、Windows 安装和卸载程序本身的 NSIS 和 Tauri 的 NSIS 插件，不是仓库里的包，单独一节，列在 `scripts/third-party/built-in.json`，许可原文在同一个文件夹里。换编译器、换 NSIS 时重新核对。
- 文件头写着两个锁文件的指纹（不算程序自己的版本号）：依赖变了没有重新生成，`licenses.rs` 的测试失败；两个打包脚本打正式包以前再用 `--check` 完整生成一遍比对。

## 2.0.0：刚换上来的按钮（`hooks/useClickHold.ts`）

- 刚出现在指针底下的按钮，不接住本来要点别的东西的那一下。「停止」一停就在同一个位置换回「执行」，确认框答完一个就在同一个位置换成下一个：双击的第二下、已经在路上的一下点击，会去做没人看过的事（把停下的语句又执行一遍、批准没看过的写入、不备份就继续）。
- `useHoldAfterRun(running, { of, refocus })`：`running` 从真变假以后约 0.7 秒内，`Button` 的 `hold` 让鼠标点击（`event.detail > 0`）什么都不做（`preventDefault`，提交按钮也不提交）。快捷键、回车、空格、读屏照旧马上执行；`of` 换了（切到别的标签页、别的任务）或者刚打开不算；按钮的样子不变，所以每次跑完不闪。「停止」和换回来的按钮用不同的 key，是两个元素：在「停止」上按下、在「执行」上松开不算点在「执行」上，焦点跟着「停止」没了时由 `refocus` 放回编辑器。用在 SQL（「执行」「全部执行」和出错停下时的「跳过并继续」共用一个）、MongoDB、Redis 控制台、定时任务的「立即运行」、加载全部、查找、体检、立即快照、「让 AI 写」、传输卡片的关闭，还有做完不换按钮、马上再点只会把结果盖掉的两处：备份页的「用现在的密钥打开」和笔记的「从注释导入」（做的时候按钮是灰的，`running` 就是这个“正在做”）。
- 按下也挡（`heldPress`，`Button` 和传输卡片的关闭都用它）：只挡点击不够，WebView2 在按下时就把焦点给了按钮（WKWebView 是把焦点从原来的地方拿走），第二下虽然不算数，焦点却离开了编辑器或确认框的「取消」，接着打的字进不了编辑器，回车又把按钮按一遍。所以挡着的时候按下（`detail > 0`）就 `preventDefault`，焦点留在原处；算不算看按下的那一刻：挡着时按下、过了时间才松开也不算，按下拖到别处松开不影响以后的回车、空格和下一次点击。挡着以外照常按下、照常拿焦点，点按钮要能结束输入法的组字。「全部执行」只变灰不换掉，跑得快时焦点还在它上面，所以跑完时焦点在同一个 `hold` 的按钮上（`heldFocus` 在按钮拿到焦点时记下它是哪个 `hold` 的）也由 `refocus` 放回编辑器。
- `useClickHold(key, ms)`：确认框刚出来、换成下一个问题（`key` 换了）以后约 0.5 秒，同样只挡鼠标点击，「取消」「停止」这类不往下走的按钮不挡。用在确认框、备份的决定、执行 SQL 文件出错时的提问、事务、未保存的改动、SQL 预览、参数、主机指纹。
- `useJustShown(key, ms)`：批准 AI 工具的写入更严，约 1 秒内按钮是 `disabled`，鼠标和键盘都点不了。从 `key` 第一次画出来就是真（状态里记的是已经满了 `ms` 的那个 key，别的 key 都算新的），不等 effect 跑完才变灰。
- 测试在 happy-dom 里真的点（`*.click.test.tsx`，见 development.md）。

## 留到下一版

2.0.0 还没做的：什么时候会碰到、怎样避开。

- （AI 工具的写入）MySQL、MariaDB 上改表结构失败、`CALL` 失败时，什么都没有改，答复也是“可能已经改了一部分”。这是往安全的一边说。改表结构要分清，得在执行前后各取一次 `SHOW CREATE TABLE` 来比（MySQL 8.0 起 InnoDB 的 DDL 是原子的，MyISAM、分区和某些 `ALGORITHM=INPLACE` 的不一定），还要处理表被删掉、改了名；`CALL` 里的存储过程可以自己提交，分不清。2.0.0 已经分清了 `WITH … UPDATE`（按后面的动作算）和单条非 `CALL` 语句的语法错误（1064，没有执行）。
- 问答在 MariaDB 上照旧不查数据（AI 工具 2.0.0 起能读，见上面「MariaDB」）。要放开得先做：问答自己决定跑不跑一条查询靠执行计划（估算行数、成本），MariaDB 的 `EXPLAIN FORMAT=JSON` 格式不同，要逐项对过；写入预览在 MariaDB 上现在没有估算（序列回滚不了，优化器出计划时就会算子查询），要换一种办法；结果不全（递归被截断）也要像 AI 工具那样报出来。
- AI 客户端断开以后，它正在跑的查询在服务器上一直跑到语句时间上限才停（1.18.0 就有）。时间上限管得住，不会一直跑，但白占服务器。改成连接断开时取消这个客户端正在跑的调用（MCP 那一侧要知道是哪个客户端的哪次调用）。
- 库和表很多的服务器上，AI 工具每次读之前都要查目录（经过的视图、列名、标记要算哪些库），没有跨调用的缓存。200 个库 × 40 张表时实测每次读 MySQL 5.7 上 23–35 ms、8.4 上 4–21 ms（这一版改以前是 37–259 ms 和 29 ms 左右），更大的目录没有测。要做的话按连接缓存目录，标记变了、DDL 以后作废。
- MySQL 8.x 上登录没有 SHOW VIEW、一个视图套在另一个视图外面时，里面那层算出来的短文字列看不出来源，会照普通列给出。账号有 SHOW VIEW 时按定义判断，专用账号同步一次就有 SHOW VIEW；5.7 和 MariaDB 不受影响。会碰到的是在 MySQL 8.x 上用没有 SHOW VIEW 的账号、库里又有套着的视图的人。
- 建库对象的定义里写死的敏感值（几种数据库一起做）。标记保护的是表里的数据：存储过程、函数、触发器、列默认值、CHECK、事件这类定义（PostgreSQL 和 SQLite 上还有视图，MongoDB 视图的管道和 Redis 的函数库也是同一类）的原文 AI 工具照常读得到，写死在里面的值不受标记保护，不要把密码、密钥写在定义里。2.0.0 只做了 MySQL / MariaDB 的视图（见上面「视图定义里的值」）。
- MariaDB 上批准执行的 `… RETURNING` 写入，告诉 AI 工具的“改了多少行”是空的（驱动把它当成返回行的语句）。行都没给出去，只是少了行数。
- 一段文字里的“敏感的键加值”，问答和 AI 工具一起做。现在按名字隐藏只认原样返回的 JSON 或对象里的键，别的形式认不出（见上面 MongoDB 视图一节的已知限制）。整列或上一层标成敏感的不受影响：列里有敏感内容，请把整列标成敏感。
- （AI 工具的写入，MongoDB）shell 不支持的写法（`findOneAndUpdate`、`findOneAndReplace`、`findOneAndDelete`）也照样先问主人；主人批准以后，AI 看到的是“主人批准，但执行时出错，可能已经改了一部分：不支持 …… 请先查一下现在的数据”，其实什么都没执行。1.18.0 一样。可以在问主人以前就拒绝，答复照实说没有执行。
- （AI 工具的写入，PostgreSQL）提写入以后、问主人以前要排备份计划，`backup/follow.rs` 的 `pg_family` 查表的继承和分区时调 `row_security_active()`，这一步没有时间上限：别的会话正用 ACCESS EXCLUSIVE 锁着这张表（比如很久的 `ALTER TABLE`），它就一直等到锁放开，这次写入也一直问不到主人。会碰到的是 PostgreSQL 上一边长时间改表、一边让 AI 工具提写入的人。要给这一步加上和试跑规划一样的时间上限，等不到就照实说。
- （测试）随机的兜底测试（`tests/common/leak_gen.rs`）生成的语句和判定都还不够全：有几处修复撤掉以后它照样通过（各自的测试看得出来）。会碰到的是改敏感列规则的人：随机测试通过不等于没漏，要看各自的测试。
- （AI 工具，PostgreSQL）连接标了敏感列时，在 `information_schema` 里查外键的那种语句（`table_constraints` 连 `key_column_usage`、`constraint_column_usage`）报 25P02：语句跑到约 170 ms 时被取消（服务器日志是客户端取消的，停在 `_pg_expandarray` 里），之后 AI 工具看到的是“current transaction is aborted”。往安全的一边错，什么都没给出去，但 AI 工具看不懂为什么，会换着写法再试。会碰到的是在标了敏感列的 PostgreSQL 连接上让 AI 工具查外键的人，1.18.0 一样。要查清是哪一步取消了它，再照实说（比如超时），或者给这种目录查询够用的时间。
- （AI 工具）连接标了敏感列时，读出错的文字里引号中的部分都藏起来，AI 工具自己写在语句里的字面量也一起藏了（`Unknown EXPLAIN format name: '[已隐藏]'`、`near '[已隐藏]'`），AI 工具要猜自己哪里写错了。这是定好的做法：看不出引号里是语句里写的字还是表里的值，就藏。写错的表名、列名已经照给（见上面「读的时候“不存在”的名字」）。会碰到的是标了敏感列的连接上的 AI 工具。可以做的：引号里的文字和语句里写的字面量一字不差、又和敏感列无关时照给。
- （执行 SQL 文件，PostgreSQL）pg_dump 的纯文本文件有三样东西不认，放在一起做：17.6 起文件第一行是 `\restrict …`、最后一行是 `\unrestrict …`（psql 的元命令），遇错停下时在第 1 行就停、什么都没写，出错继续时算两条错误；`COPY … FROM stdin` 后面跟的数据行，载入器本来就不支持（pg_dump 默认就这样导出，加 `--inserts` 才是 INSERT）；开着写入前备份时，`ALTER FUNCTION 名字(参数) OWNER TO`、`COMMENT ON FUNCTION 名字(参数)`、`GRANT … ON FUNCTION 名字(参数)` 括号里的参数表被当成函数调用，pg_dump 给函数写的就是这几句，所以文件里每个 volatile 的自建函数都要问一次。会碰到的是用「运行 SQL 文件」载入 pg_dump 文件的人，前两样 1.18.0 一样。可以像结构对比读文件那样跳过 psql 的元命令；`COPY … FROM stdin` 要用驱动的 COPY 接口把数据送过去；这几句里函数名后面的括号是参数表，读的时候不当成调用。
- （导出和执行 SQL 文件）只结构和只数据分成两个文件导出、再先后载入时，只数据的文件载入到已经建好触发器的库，触发器照常触发，会再写一遍：比如 `ord` 的 AFTER INSERT 触发器往 `logt` 写日志，载完以后 `logt` 里除了文件里的行，又多了触发器写的那几行。会碰到的是这样分开导出、分开载入的人，1.18.0 一样。PostgreSQL 可以像 pg_dump 的 `--disable-triggers` 那样，在只数据的文件里先关掉表上的用户触发器、载完再打开（要表的所有者或超级用户）；MySQL、MariaDB 没有对应的开关，至少在导出时说明。
- （执行 SQL 文件，PostgreSQL）外部表分区的核对（见 [backup.md](backup.md)「PostgreSQL 分区表里的外部表分区」）只管文件里直接往那张表写的语句：语句本身（前面可以有 `WITH`）就是往这个名字 `INSERT`、`UPDATE`、`DELETE`、`MERGE`、`TRUNCATE`。隔着别的东西写的看不到：写在 `WITH` 括号里的，经过视图、函数、触发器、旧式继承（`INHERITS`）、`DO`、`EXECUTE`、`EXPLAIN ANALYZE`、服务器上的文件写的，往建表失败以后又改了名的表写的。这些照常执行，行会写到别的服务器上。直接写的也有一种看不准：两条写之间，触发器或函数改了会话的 `search_path`，后一条还按改以前查到的表算。pg_dump 和 DBCubby 导出的文件一般不这样写，只有一种两边都可能有：分割时和前面的函数连成一条的语句（见下一条）；不过在已经有这些表的库里，连成的那一大条里一般有失败的语句，整条回滚，不会写过去。会碰到的是出错继续、往已经有外部表分区（或者旧式继承的外部表子表）的库里载入手写 SQL 文件的人。要完全避免：出错就停下（文件里的建表一失败就停，后面的语句都不执行），或者载入到空库。
- （执行 SQL 文件和导出，PostgreSQL）PostgreSQL 14 起函数体可以用 `BEGIN ATOMIC … END` 写（SQL 标准的写法）。这种函数有两个毛病，1.18.0 一样：
  - 执行 SQL 文件：函数体里用到叫 `begin` 的列或别名（`shifts.begin`、`AS begin`）时，分割算不对，函数后面的语句全部和它连成一条，一次发给服务器。全都不出错时（比如载入空库）照样全部载入；只要有一条出错，这一大条整条回滚，函数和后面的语句都没有执行，出错继续时结果里只说跳过了 1 条。pg_dump 和 DBCubby 导出的文件都会原样写出这样的函数（`begin` 不是保留字，不加引号）。
  - 导出：DBCubby 导出整个库或 schema（带结构）时，函数写在建表、数据和视图前面（列默认值、检查约束可能调用函数）。`BEGIN ATOMIC` 的函数体在建函数时就解析，用到的表和视图必须已经在，文件开头的 `SET check_function_bodies = false` 管不到它。所以函数体读了表或视图的这种函数，载入空库时建不出来：出错就停下时停在这里；出错继续时跳过这个函数，别的照常载入。两样碰在一起时（这样的函数里又用到 `begin` 列），函数后面的整个文件都连进这一条，整条失败。
  - 会碰到的是有这种函数、用「执行 SQL 文件」载入 pg_dump 或 DBCubby 导出的文件的人。先避开：用到 `begin` 列的函数挪到文件最后，或者单独执行；DBCubby 导出的文件，载入时出错选“跳过并继续”，载完以后再单独执行这些函数的定义。要做的：分割时和 psql 一样，只在括号外面数 `BEGIN`、`CASE`、`END`，前面是 `.` 的不数；导出时把这种函数（`pg_proc.prosqlbody` 不空的）放到建表和视图后面。
- （AI 工具的写入，MariaDB）表都是 InnoDB、表的别名恰好和库里的一个序列同名时（`UPDATE stock s SET s.qty = 2 WHERE s.id = 1`，库里有序列 `s`），照旧不试跑，说“语句用到了序列 s”：找序列时语句里的名字一个个去查，别名也查。往保守的一边错，照样可以批准，只是没有估算改多少行；序列这一检查是 2.0.0 新加的，1.18.0 会试跑。会碰到的是 MariaDB 上有序列、写入语句的别名恰好和序列同名的人。要做的：找序列时不查语句里的别名。
- （AI 工具的专用账号，MySQL / MariaDB）同步执行到一半连接断开时，结果可能和实际对不上：断在第 2 条时，第 2 条其实执行了，结果里却标成失败；断在 SHOW VIEW 那条之后时，SHOW VIEW 其实授上了，结果里说没成。账号能读的不会超出改以前和改以后的并集，页面再检查一次就对，再同步一次就补齐。会碰到的是同步时连接断开的人。可以做的：断开以后重新连上，读一次 `SHOW GRANTS`，按实际的权限报结果。
- （看执行计划，PostgreSQL）自己开着事务时看执行计划，正好在 DBCubby 开、收保存点的那一刻点“停止”，整个事务会失败，要回滚，前面没提交的改动也就没了。1.18.0 一样。先提交再看计划就不会碰到。
- （MySQL / MariaDB）连接断开以后（空着太久被服务器关掉、服务器重启），第一条语句报的是驱动的英文原话（比如 “Connection to the server is closed.”），没有错误代码，下面的大白话说的是“连不上这个数据库”，其实地址没问题。再执行一次就会重新连上。PostgreSQL 上第一条就说连接断了。1.18.0 一样。
- （执行语句，开着写入前备份）自动提交时，备份过的语句最后要 DBCubby 自己提交一次。这次提交要是卡住了（比如在等同步的副本，或者提交时才跑的检查很慢），按“停止”要等提交做完才起作用，那时改动已经提交了。不想等可以关掉标签页，标签页马上关上，提交不会因此停下。删除这个连接时，也要等这次提交做完才删掉，这期间界面上什么都不说。1.18.0 一样。

## 查询历史与收藏

- 每次执行（查询标签页、Redis 控制台、Mongo 查询标签页，含出错和事务控制）在后端 `commands` 里记一条：连接 id 和名字、数据库、语句（有密码的整条换成 `NOT_KEPT`）、耗时、行数、错误。前端只负责显示和触发刷新（`historyBus`）。
- release 和开发版的数据目录不同（`lib.rs` 按 `cfg!(debug_assertions)` 选），历史、收藏、设置、开发版密码都在各自目录里。
- 收藏可以绑定一个连接，或用于同类型的所有连接（`connId: null`）；插入到当前编辑器时类型要相同，否则开新标签页。MySQL 的存储过程体（历史里记的是服务器收到的语句，没有 DELIMITER）插入时自动包上 `DELIMITER`。

## 加一个新数据库

1. 在 `src-tauri/src/drivers/` 新建模块，实现 `Driver`，以及 `DatabaseConnection` + 所属类别的 trait（关系型 / 文档型 / 键值型）。值按上面的约定转成 `Cell`。
2. 在 `DbKind` 加枚举值，补 `display_name` / `category` / `connection_per_database`，在 `driver_for()` 里返回新驱动。
3. `commands/mod.rs` 的 `app_info` 把它标成 `implemented`，新建连接对话框就会放开对应卡片。
4. 前端：`src/lib/colors.ts` 的 `KIND_INFO` 加名称、颜色、CodeMirror 方言；表单字段在 `ConnectionDialog.tsx`。
5. 文档型 / 键值型已经有 Tauri 命令（`commands/document.rs`、`commands/keyvalue.rs`）和前端视图（`components/mongo`、`components/redis`），新驱动实现对应的 trait 就能复用；关系型直接复用现有命令和界面。
6. 在 `docker-compose.yml` 有对应服务，参照 `tests/postgres.rs` / `tests/mysql.rs` 写一个由环境变量开启的集成测试（`tests/common` 里有共用的小工具）。
7. 有“系统库”要默认隐藏的，在 `DbKind::system_databases` 里列出来。
