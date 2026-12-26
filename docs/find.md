# 在库里查找（1.17.0）设计

知道一个值（订单号、手机号、某个 ID），不知道它在哪张表哪一列：输入这个值，查遍整个库，列出哪些表的哪些列有、各有几行；点一条就在新标签页里按这个条件打开那张表。

代码位置：后端 `src-tauri/src/find/`（`mod.rs` 请求、事件、调度、错误归类；`sql.rs` 每种列类型的条件；`relational.rs` PostgreSQL / MySQL；`sqlite.rs`；`mongo.rs`；`redis.rs`），命令在 `src-tauri/src/commands/find.rs`（`find_start` / `find_stop`，进度事件 `find-progress`）；前端 `src/components/find/FindPanel.tsx`（按需加载）、`src/lib/find.ts`（事件归并、结论文字）、`src/stores/find.ts`，字典 `src/i18n/{zh,en}/find.ts`。

## 0. 原则

1. **只读由数据库保证**，和体检（`docs/health.md`）一样：PG / MySQL 每张表一个只读事务；SQLite 只读打开文件；MongoDB 只发 `listCollections` / `find` / 计数（`aggregate`：`$match`、`$limit`、`$group`）；Redis 只发 `SCAN`、`TYPE` 和看 key 时的分页读。MongoDB 和 Redis 的命令在发出前都要过 `find/guard.rs` 的白名单（1.17.0 起），不在单子上的不发。
2. **不拖慢库**：一个服务器最多同时 2 条连接，每张表 15 秒上限，等锁 3 秒就放弃；能停，停的时候服务器上正在跑的语句真的取消。
3. **没查完不说“没找到”**：有一张表没查成（超时、被锁、没权限、出错、停止），结论就写“查过的里面没找到，有 N 张没查成”，没查成的表单独列出并写原因。
4. **值只在内存里**：值作为参数绑定，不拼进统计语句；不进查询历史、不存盘、不写日志、不发给 AI。出错只留错误码（服务器的报错原文可能引用这个值）。结果只在面板里，关掉面板就清掉。

## 1. 入口

- 侧栏右键连接 / 库 / schema：「在库里查找…」Find in Database…（简单模式和完整界面都有；Redis 是某个 db 那一行）。
- 命令面板（⌘K / Ctrl+K）「在库里查找…」，简单模式里也有。
- 菜单 工具 › 在库里查找…（Windows 在 ☰ 菜单的工具里）。
- 打开的是右边的侧面板（不是对话框，不挡标签页）。从侧栏打开时，连接 / 库 / schema 就是点的那个；从 ⌘K 或菜单打开时，用侧栏选中的或当前标签页的连接。

## 2. 选项

- **完全相同**（默认）/ **包含**。包含只查文字和 JSON 列。
- **区分大小写**（默认不区分）。
- **列的类型**：文字、数字、日期、ID（PG / MySQL 的 UUID，MongoDB 的 ObjectId / UUID）、JSON。值的样子决定哪些类型可能有：`42` 可以在数字列里，`2024-01-02` 可以在日期列里，`abc` 只能在文字列里；不可能的类型灰掉并说明为什么。只查和值类型兼容的列，不把每一列都转成文字比。
- **只查这些表 / 不查这些表**：逗号分隔（中文逗号也行），`*` `?` 通配；带点的匹配 `schema.表`。Redis 没有这一项。
- PG 从 schema 右键打开时只查这个 schema，面板上有「查整个库」。

## 3. 怎么跑

- `find_start` 返回一个 job id，同一时间只有一个查找：开始新的会先停掉旧的。进度经 `find-progress` 事件推给面板：`plan`（一共几张表、没有可查列的几张、跳过的列）、`checking`（正在查哪张）、`done`（这张表的结果或没查成的原因）、`sampled`（MongoDB / Redis 的抽样说明）、`end`（是否被停止、整体错误）。
- **专用连接**：`state.open_dedicated`，不占标签页的会话；PG / MySQL 一个服务器 2 条（两个 worker 从同一个表队列里取），用完关掉。
- 每条统计语句一次数多列：PG `count(*) FILTER (WHERE 条件)`，MySQL / SQLite `COUNT(CASE WHEN 条件 THEN 1 END)`，外加 `WHERE 条件1 OR 条件2 …`；一条最多 100 列，更宽的表分几条。语句开头都是 `/* DBCubby find */`，服务器的活动列表里看得出是谁。
- **时间上限**：每张表 15 秒（PG `SET LOCAL statement_timeout`，MySQL `max_execution_time` / MariaDB `max_statement_time`，SQLite progress handler，MongoDB `maxTimeMS`）；客户端另有 18 秒的兜底。Redis 每一遍最多 60 秒。
- **等锁**：PG `lock_timeout = 3000`，MySQL `lock_wait_timeout = 3`，SQLite `busy_timeout` 3 秒；拿不到锁的表标「没查成：表被锁住」。
- **停止**：PG / MySQL 在正在跑的语句还没结束时就发取消（PG cancel request，MySQL `KILL QUERY`），然后关连接；SQLite 由 progress handler 中断；MongoDB 对带本次标记（`comment: dbcubby-find-<uuid>`）的操作 `killOp`；Redis 不能取消单条命令，直接断开连接。`find_stop` 最多等 5 秒，等这个查找真的结束。关面板 = 停止并丢掉结果。

### 3.1 只读

| 库 | 做法 |
| --- | --- |
| PostgreSQL | 每张表 `BEGIN READ ONLY; SET LOCAL statement_timeout …; SET LOCAL lock_timeout …; SET LOCAL idle_in_transaction_session_timeout = 60000; SELECT current_setting('transaction_read_only')`，不是 `on` 就不查；查完 `ROLLBACK`。只有 `SET LOCAL`，事务模式连接池上也安全。 |
| MySQL / MariaDB | 会话上设语句上限和 `lock_wait_timeout`（专用连接，用完即关），每张表 `START TRANSACTION READ ONLY` … `ROLLBACK`。只读事务挡不住 DDL（会隐式提交），所以另外保证：发出去的只有我们自己拼的 `SELECT`，每条用预处理语句发，服务器只接受一条。 |
| SQLite | 自己打开一个 `SQLITE_OPEN_READ_ONLY` 的连接，再 `PRAGMA query_only = ON`。测试核对文件内容查前查后逐字节相同。 |
| MongoDB | 只有 `listCollections`、`find`（抽样和只取一条）、计数（`aggregate`，只能是 `$match` → `$limit` → `$group`，和 `countDocuments` 发的一样），`find` / `aggregate` 都带 `maxTimeMS` 和本次标记；不用 `$where`、`$function`、`$accumulator`。停止时在 `admin` 上 `$currentOp` 找本次标记的操作再 `killOp`。命令都在 `find/guard.rs` 里拼成文档，发之前由 `mongo_allowed` 检查（库名、命令名、阶段、有没有时限和 limit、不带 `$out` / `$merge` / `writeConcern`、哪里都没有服务器端 JavaScript），不通过就不发，错误代码 `NOTALLOWED`。翻页的 `getMore` / `killCursors` 由驱动发。视图和 `system.*` 不查。 |
| Redis | `SCAN MATCH`、`TYPE`，以及看 key 时的分页读（`GETRANGE`、`HSCAN`、`LRANGE`、`SSCAN`、`ZRANGE`、`XRANGE`）。查找自己的连接一打开就限定在 `find/guard.rs` 的 `REDIS_COMMANDS` 上（`RedisConnection::restrict`）：驱动在发每条命令（管道里的也算，集群每个节点、哨兵切换后重连的也算）之前检查，不在单子上的不发，错误代码 `NOTALLOWED`；这个连接拿不到原始连接（`redis_conn()` 返回空）。登录和连接时选库在限定之前。 |

## 4. 每种库怎么比

条件在 `sql.rs` 里只写一次，渲染两种：统计时用占位符（值绑定），打开表时用字面量当表格的筛选条件（走现有的 `where_clause`），所以打开看到的行就是数到的行。字面量里不出现 `;`（`where_clause` 不收）：PG 用 `chr(59)` 拼，SQLite 用 `CAST(x'..' AS TEXT)`，MySQL 遇到反斜杠、`;` 或控制字符用 `X'..'`。

- **文字**
  - PG：完全相同 `c = $1::text`，不区分大小写 `lower(c) = lower($1::text)`；包含用 `LIKE … ESCAPE '!'`（`%` `_` `!` 转义）。`citext`、枚举先转成 `text`。
  - MySQL：每列先 `CONVERT(c USING utf8mb4)`，再在 `utf8mb4_bin` 下 `LIKE … ESCAPE '!'`（完全相同也用 `LIKE`，不带通配，避免 `=` 忽略末尾空格）；不区分大小写两边都 `LOWER`。这样 latin1、gbk、utf8mb3、binary / varbinary 的列也能比，不会报 “Illegal mix of collations”（1267 / 3854）。测试里把这段换成直接比较，5.7 和 8.0 都会报错，用来确认测试覆盖到了。`NO_BACKSLASH_ESCAPES` 下单独测过。
  - SQLite：完全相同 `c = ? COLLATE BINARY`（列声明了 `NOCASE` 也按字节比）；不区分大小写用连接上注册的 `dbc_fold()`（Unicode 小写，SQLite 自带的 `lower()` 只管 ASCII）；包含用 `instr`，不用 `LIKE`（SQLite 的 `LIKE` 默认不区分 ASCII 大小写）。没有声明类型的列，值是整数时另加 `OR c = 42`（没有类型亲和，整数 42 不等于文字 '42'）。
- **数字**：只在值是整数或小数时查。整数查整数、小数和浮点列，小数（最多 65 位、小数点后最多 30 位）只查小数列。浮点列只用整数比（`0.1` 这种比不准，不查）。
- **日期**：`2024-01-02` 查日期列，也查时间列（整天：`>= 当天 AND < 第二天`；带时区的按这条连接的时区算这一天）；`2024-01-02 10:00:00` 只查时间列。
- **ID**：UUID 列只在值是 UUID 时查；MongoDB 的 ObjectId 只在值是 24 位十六进制时查。
- **JSON**：只在“包含”时查，按文字比（PG `c::text`，MySQL `CAST(c AS CHAR)`）。
- **不查的列**：二进制（blob / bytea）、几何、数组、范围、网络地址、bit 等。它们列在「跳过的列」里（最多列出 200 个名字，其余只给个数）。
- **MongoDB**：字段事先不知道。每个集合按 `_id` 取最早和最新各 100 个文档，记下见过的字段路径（嵌套的、数组里的都算，最多 8 层、300 条路径；名字以 `$` 开头或带点的跳过）和每条路径上见过的值类型，只查这些路径。先 `find_one`（`$or`，只取 `_id`）看有没有，有再 `countDocuments`（`limit: 1001`）。文字：完全相同且区分大小写用等于，其余用转义后的正则（`^…$`、`i` 选项）；数字、ObjectId、UUID 按类型比。结论里写明「只查了抽样里见过的字段」，有路径因为超过 300 条没查的也写出来。
- **Redis**：key 名完整比较：值转成 glob（`* ? [ ] \` 转义；不区分大小写时每个 ASCII 字母写成 `[aA]`；值里有非 ASCII 的大小写字母时 pattern 用 `*`，在客户端比），`SCAN MATCH` 拿回来的每个名字在客户端再核对一次；完全相同且区分大小写时只发一条 `TYPE`。值只看抽样：`SCAN` 先拿到的 1000 个 key，每个最多读 100 项（字符串前 64 KB），结论写明抽了多少、库里一共多少。集合类型每次读 10 项（`PAGE_ITEMS`），每页读完都核对这个 key 读了多少字节、这次查找一共读了多少：一个 key 读过 1 MB 就停（结论写“另有 N 个键的值只看了一部分”），一共读满 64 MB 就停（“值只看了一部分”）。`MEMORY USAGE` 只抽样开头几个节点，小元素里夹着几个大元素时估不准，分页以后最多多读一页，也就是 10 个元素；单个元素多大还是没法限。集群逐个主节点扫。

## 5. 结果怎么说

- 每条结果：表、列（MongoDB 是字段路径，Redis 是 key 名）、行数；超过 1000 显示「1000 以上」（MongoDB 数到 1001 就停）。最多列 2000 条。
- 点一条：在新标签页按条件打开（表格用现有的筛选条件，MongoDB 用集合的 filter，Redis 打开那个 key）；面板不关，查找继续。
- 结论（`conclusion()`，`src/lib/find.ts`）分这几种：查完都查成了，找到 / 没找到；有没查成的，“查过的里面找到 / 没找到，N 张没查成”；被停止，“停在第 x 张，还有 y 张没查”。只要有没查成或被停止，就不会出现“没找到”。
- 没查成的原因：超时、表被锁住、没有权限、连接断了、出错（只显示错误码，比如 `42501`）。
- 生产连接开始前先确认：“会把每张表扫一遍，可能拖慢库”，默认焦点在「取消」。

## 6. 范围和已知的限制

- PG 查所有非系统 schema（排除 `pg_catalog`、`information_schema`、`pg_toast*`、`pg_temp*`）的普通表和分区表；分区表只查父表一次（分区和继承子表不再单独查，免得重复计数）。
- MySQL 只看得到 `information_schema` 里对当前账号可见的表（`BASE TABLE` 和 `SYSTEM VERSIONED`）；看不到的表不会出现在“没查成”里。
- MongoDB 只查抽样里见过的字段；很少出现的字段可能查不到（结论里写明了）。
- Redis 的值只看抽样，key 名是完整的。
- 抽样的字节上限：Redis 按 `MEMORY USAGE` 和长度估一个 key 的抽样，超过 1 MiB 的不读（`keysTooBig`），一次查找最多读 64 MiB（`valuesCut`）；MongoDB 按原始字节数，每个集合最多 8 MiB、一次最多 64 MiB，游标一次处理一个文档。
- SQLite 的 `dbc_fold()` 从 1.17.0 起注册在应用打开的每个 SQLite 连接上（`drivers::sqlite::register_fold`），是确定性的函数（`DETERMINISTIC | DIRECTONLY`）：只能在直接执行的语句里用。用它建索引（空表也一样）、部分索引、生成列、CHECK 会被拒；视图、触发器、默认值（DEFAULT）里用了它，SQLite 建的时候不查，能建进库里，执行时才报错（`unsafe use of dbc_fold()`），拿到别的工具里报 `no such function`。所以请不要这样用（`drivers::sqlite` 的测试把“建”和“用”分开判断）。
- 已知问题：列名里有分号的列能数出个数，但打开结果时 `drivers::where_clause` 拒绝任何 `;`，报「筛选条件里不能有分号」。

## 7. 测试

- 单元测试：`cargo test --lib find::`（值的样子、转义、表名匹配、错误归类、每种列的条件、MongoDB 路径、Redis pattern）；前端 `src/lib/find.test.ts`（结论的每种情况中英文、以中文或 emoji 结尾的不完整输入、类型灰掉、事件归并）。
- 集成测试：`cargo test --test find`，每个都在测试自己新建的库里跑，跑完删掉（Redis 用 8–15 里空着的一个 db，key 都以 `v117:` 开头，最后删掉）：
  - `postgres_whole_database`：中文、中文加数字、emoji、俄文、带引号、很长的表名和列名；没权限的表（单独建的角色）；被锁住的表；只读事务拒绝 `CREATE TABLE`（25006）；分区表只数一次；停止后 `pg_stat_activity` 里没有残留的语句；打开用的筛选条件数出来的行数和统计的一样。
  - `mysql8_whole_database`、`mariadb_whole_database`、`mysql57_whole_database`、`mysql_no_backslash_escapes`：latin1 / gbk / utf8mb3 / utf8mb4_bin / varbinary 列，枚举、整数、小数、日期、时间、JSON、blob；64 个汉字的列名；反斜杠；`LOCK TABLES`；停止后 `PROCESSLIST` 里没有残留。
  - `sqlite_whole_file`：Unicode 大小写、`NOCASE` 列、没有类型的列里的整数、60 万行的表 30 毫秒后停止、文件查前查后逐字节相同（用 `examples/sample.sqlite` 的副本）。
  - `mongo_sampled_fields`、`redis_names_and_values`。
  - 五种库都再查一次不带库的请求（从还没连上的连接打开、窗口没有库列表时发的那种）：查的是连接里设的库；Redis 设的是 db 几就查 db 几，库名不是数字时报错，不悄悄查 db 0。前端 `findPanel.render.test.tsx`：没连上时每种库用连接设的库，没设库时按钮旁边的原因。
- `cargo test --test find_guard`：`redis_find_sends_only_its_reads`（`TEST_REDIS_OWN_URL`，测试自己的 Redis：用 `MONITOR` 看查找的连接登录之后发的每条命令都在单子上；在查找的连接上写、`FLUSHDB`、`EVAL`、导出导入 key 都被拒，`MONITOR` 里看不到，key 不变）、`redis_cluster_find_connection_refuses_writes`（`TEST_REDIS_CLUSTER`，每个节点都拒写）、`mongo_find_runs_only_its_commands`（`TEST_MONGO_URL`，自己的库开 profiler：查找发的只有 `find` / `aggregate`，都带时限和本次标记；经白名单发插入、更新、删除、`drop`、`$out`、`$merge`、`$where` 都被拒，profiler 里没有）。
- 没设对应的环境变量时打印 `SKIPPED`。
