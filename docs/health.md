# 数据库体检（1.13.0）设计

面向不懂数据库、靠 AI 写项目的人：点一下「体检」，几秒内用大白话说出库里哪里有问题、后果是什么、怎么修，每条附一段可以直接贴给 Cursor / Claude Code 的修复说明。

代码位置：后端 `src-tauri/src/health/`（`mod.rs` 调度、`model.rs` 结果和存储、`pg.rs`、`mysql.rs`、`sqlite.rs`、`mongo.rs`、`redis.rs`、`common.rs` 访问安全和备份、`sample.rs` 抽样判断、`project.rs` 项目文件扫描、`fix.rs` 修复 SQL），命令在 `src-tauri/src/commands/health.rs`；前端 `src/components/health/`（按需加载）、`src/lib/health.ts`、字典 `src/i18n/{zh,en}/health.ts`。

## 0. 原则

1. **只读由数据库保证，不只靠我们自己不写**：PG / MySQL 每一步都在只读事务里；SQLite 只读打开；MongoDB / Redis 只发白名单里的命令，白名单在发送前的唯一出口检查。
2. **不拖慢库**：先看统计信息和系统表；要看数据只抽样（每列最多 200 个非空值），每条语句、每一项、整次体检都有时间上限，可以取消；表太多时只查一部分并写明。
3. **查不了的不算正常**：每一项的结果只有四种——危险、建议、正常（真的查过、没发现问题）、没查成（写明原因和怎么才能查）。代码里没有“出错就当没问题”的路径；未知情况按「没查成」或更严的一级处理。
4. **敏感值不出内存**：抽样到的值只在判断函数里用，判断完就丢；结果、存储、导出、日志、AI 里只有表名、列名、个数和比例。项目文件里的 key 只报文件和行号。
5. **体检从不改库**：修复要用户点，先预览，再走查询编辑器同一条执行路径（危险语句确认、生产确认、1.12.0 改之前备份）。

## 1. 入口

- 侧栏连接右键「体检…」，命令面板（⌘K）「数据库体检」，菜单 工具 › 数据库体检。打开一个「体检 · <连接名>」标签页（新标签页种类 `health`，组件按需加载）。
- 「连接页」：现在没有单独的连接页，放在两处（已确认）：
  - 编辑连接对话框底部加「体检…」按钮（已保存的连接才有）；
  - 「服务器状态」标签页工具栏加「体检」。
- 项目页（「打开项目文件夹」的列表，`ProjectDialog`）：标「已添加」的那一行加「体检」按钮。
- 标签页打开后先显示上次的结果（有的话）和「上次体检：3 天前」，不自动开始，点「开始体检」才连库。

## 2. 每次体检怎么跑

- 用一条**专用连接**（`state.open_dedicated`，和收集事实一样），跑完关掉，不占标签页的会话。
- 各项**按顺序**一项一项跑（一条连接、不并发，对库的压力最小）；每做完一项就经事件 `health-progress` 把这一项的结果推给前端，界面一条条出现，顶上有进度（第 3 / 14 项：检查行级权限…）和「停止」。
- **时间上限**：
  - 每条语句 3 秒（PG `SET LOCAL statement_timeout = 3000`，MySQL `max_execution_time = 3000`，MariaDB `max_statement_time = 3`，SQLite progress handler 截止时间，Mongo `maxTimeMS: 3000`，Redis 客户端 3 秒超时）。MySQL 连接上按 `SELECT VERSION()` 认 MariaDB；服务器不接受这个上限时（2.0.0），这一轮什么都不查，每一项都是「没查成」，写明原因，不会没有上限地跑下去。1.18.0 在 MariaDB 上发的是 `max_execution_time`，失败了不管，语句没有上限；
  - 每一项 10 秒（超时的那一项标「没查成：超时」，后面的照常跑）；
  - 整次 60 秒（到时间后剩下的项标「没查成：整次体检超时」）。
- **取消**：停止时取消正在跑的语句（`rel.cancel()`），已经出来的结果保留，没跑的标「没查成：已停止」；被停止的一次不覆盖「上次结果」里的完整一次，只作为“未完成”的一次另存（见 §8）。
- **库的范围**：PG / MySQL 体检连接上选中的库（默认连接配置里的库，标签页里可以换）；PG 查所有非系统 schema（排除 `pg_catalog`、`information_schema`、`pg_toast*`、`pg_temp*`，以及扩展自己的对象）；MongoDB 查所有非系统库（最多 20 个）；Redis 查 db 0 和连接配置里的库。

### 2.1 只读，由数据库保证

| 库 | 做法 |
| --- | --- |
| PostgreSQL | 每一项一个事务：`BEGIN READ ONLY` → 沿用 `agent::conns::pg_read_locals`（`SET LOCAL statement_timeout`、`lock_timeout = 1000`、`idle_in_transaction_session_timeout`）→ 查询 → `ROLLBACK`。只有 `SET LOCAL`，没有会话级 `SET` / `RESET`，事务模式连接池上也安全；不建临时表、不用 advisory lock、不用命名预处理语句（目录查询走现有的不命名语句）。拿不到锁（比如有人正在 `ALTER TABLE`）1 秒后放弃，那张表标「没查成：表被锁住」。 |
| MySQL | `SET SESSION max_execution_time = 3000`（MariaDB `max_statement_time = 3`，设不上就不查，见上面「时间上限」）、`lock_wait_timeout = 2`（专用连接，用完即关；MySQL 没有事务池），每一项 `START TRANSACTION READ ONLY` … `ROLLBACK`。另外只发 `SELECT` / `SHOW` / `WITH` 开头的语句：MySQL 的 DDL（`CREATE`、`ALTER`、`DROP`…）会隐式提交只读事务后照样执行（实测 `CREATE TABLE` 在 `START TRANSACTION READ ONLY` 里成功），只读事务挡不住。每次只发一条：顶层出现第二条语句（`SELECT 1; CREATE TABLE …`）在发送前就拒绝；每条读都用预处理语句（`COM_STMT_PREPARE`）发，服务器只接受一条，所以客户端的多语句支持（`CLIENT_MULTI_STATEMENTS`，驱动 mysql_async 固定打开、不能单独关）对体检的读不起作用。 |
| SQLite | 另开一个只读连接（`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = 1`，沿用 agent 的只读打开方式），截止时间由 progress handler 中断。 |
| MongoDB | 所有命令经 `health::mongo::run(cmd)` 发出，它先查白名单（第一个键）：`hello`、`buildInfo`、`connectionStatus`（`showPrivileges`）、`listDatabases`（`nameOnly`）、`listCollections`、`getCmdLineOpts`、`count`；`aggregate` 只允许 `$sample`、`$project`、`$limit` 三种阶段并必须带 `maxTimeMS`。其他（`insert`、`update`、`delete`、`drop`、`$out`、`$merge`、`createUser`…）直接拒绝，不发到服务器。 |
| Redis | 所有命令经 `health::redis::run(argv)` 发出，白名单：`INFO <section>`、`CONFIG GET <参数>`（参数只能是 `protected-mode`、`bind`、`save`、`appendonly`、`port`；**`requirepass`、`masterauth` 等会返回密码的不在里面**）、`ACL WHOAMI`、`ACL GETUSER <当前用户>`（解析时直接丢掉 `passwords` 字段，只留 flags、commands、keys）、`DBSIZE`。其他（`SET`、`DEL`、`FLUSHALL`、`CONFIG SET`、`ACL LIST`、`EVAL`、`SCAN`…）拒绝。 |

白名单各有单元测试（写命令、改配置、读密码的命令都被拒绝），集成测试对比体检前后的数据和计数（§12）。

**测试守着只读**：PostgreSQL 每一项在 `SET LOCAL` 之后先查 `current_setting('transaction_read_only')`，不是 `on` 就整项报错，去掉 `READ ONLY` 时所有检查都会「没查成」，测试立刻失败。MySQL 的 `START TRANSACTION READ ONLY` 不反映在 `@@transaction_read_only` 里（实测仍是 0），所以反过来测：`tests/health_edge_cases.rs` 经体检同一条路径（`health::probe_read_only`）发 `INSERT` / `UPDATE` / `CREATE TABLE`，确认都被拒绝、行数不变；PostgreSQL 同样测 `CREATE TABLE`、`INSERT` 和 `nextval`。

**统计信息**：体检只读，不跑 `ANALYZE`（`tests/health_edge_cases.rs` 检查体检代码里没有 `ANALYZE`）、不重置统计（`pg_stat_reset*`、`FLUSH STATUS`），不改任何设置。抽样本身是读，会让 PG 的扫描计数（`pg_stat_user_tables` 的 `seq_scan` / `idx_scan`）、MySQL 的 `Com_select`、`Handler_read*` 这类**读计数**增加几次，这是读数据本身的结果，无法避免，也不影响判断；**写计数**（PG `n_tup_ins/upd/del`、`n_mod_since_analyze`、`last_analyze`、`last_autoanalyze`，MySQL `Com_insert/update/delete/replace/create*/alter*/drop*/set_option` 之外的写类计数）前后不变，测试就比这些。看「大表缺索引」用的 `seq_scan` 在抽样之前读，不受体检自己影响。MySQL 8 读 `information_schema.TABLES.TABLE_ROWS` 可能刷新它的统计缓存（数据字典里的 `mysql.table_stats`），开发时实测；会写的话改用 `SET SESSION information_schema_stats_expiry` 的只读取法或换成 `SHOW TABLE STATUS`，结论写进本文。

### 2.2 不拖慢库

- 结构类检查只查系统表，一项一条（或几条）查询，按表数线性，千张表也是毫秒到百毫秒级。
- **表太多时**：每一项最多列出 200 处（再多写「还有 N 处没列出」）；需要逐表做的事（抽样）最多 60 张表、100 列；PG 的 RLS / 策略 / 函数 / 结构查询最多读 5000 行、视图 2000 个，MySQL 结构检查 3000 张、SQLite 3000 张：查询里用 `count(*) OVER ()` 拿真实总数，超过时结果写「查了 5000 / 7200 处」并标 `capped`，「正常」时只说「看过的 5000 处里没发现问题」，没看的部分不算正常、上次在那里的发现也不算修好。两种抽样（密码、个人信息）各算各的候选列数。
- **抽样**：只抽「列名像密码 / 手机号 / 身份证 / 银行卡」的列，每列最多 200 个非空值，值截到前 200 个字符（`left(col::text, 200)`）。
  - PG：估计行数超过 5 万的表用 `TABLESAMPLE SYSTEM (p)`（p 按估计行数算出约 3000 行），再 `WHERE col IS NOT NULL LIMIT 200`；小表直接 `LIMIT 200`。
  - MySQL：`SELECT LEFT(col, 200) FROM t WHERE col IS NOT NULL LIMIT 200`（3 秒上限兜底）。
  - SQLite：同上，`LIMIT 200`。
  - MongoDB：每个集合 `$sample` 200 个文档，`$project` 只取候选字段。
  - Redis：不读值。
- 一张表一条语句，一条超时只影响这一列（标「没查成：抽样超时」）。

## 3. 结果的四级和每一条的内容

- **危险**（红）：现在就可能被人读走 / 改掉 / 丢数据。
- **建议**（黄）：不改也能跑，但有隐患或会慢；或者“可能是故意的，请确认”。
- **正常**（绿）：这一项真的查过、没发现问题；写明查了什么（「查了 public 里的 12 张表」）。
- **没查成**（灰）：没权限 / 超时 / 版本不支持 / 连接断了 / 已停止。写明原因代码和「怎么才能查」（如「换一个有权限读 pg_hba_file_rules 的账号（超级用户）」「这一项需要 PostgreSQL 15 以上」）。汇总里单独计数，从不并入「正常」。

不适用的项（MySQL 上的 RLS 检查）不显示。

**结果页的排列**（1.13.0 界面检查后）：发现按检查项分组，组名后写一共几条（含超过上限没列出的）；组名旁边写这一项的说明（「查了 N / M 张表」「还有 N 处没列出」「N 列没抽样成」），「没查成」的项也写。每组先显示 5 条，其余「还有 N 条，展开」；只有第一组的前 3 条危险默认展开。顶上和状态栏的危险 / 建议数包括没列出的（按同一项已列出的级别计）。停止或没查成的项，上一次完整体检（同一个库）在那里的发现照样显示在「上次的结果（时间）」里，可以复制给 AI、忽略，不能直接修。抽样时进度写「第 n / m 张表」（MongoDB 按字段），进度条在这一步里也会动。「只抽样了一部分行」只在读的值到了上限（PostgreSQL 还有超过 5 万行用 TABLESAMPLE）时写。

每条发现回答四件事，全部由前端按「检查代码 + 结构化参数」翻译生成，存储里没有界面文字：
1. 出了什么问题（标题，一句话）；
2. 会有什么后果（一两句大白话）；
3. 怎么修（步骤；能用 SQL 修的附 SQL）；
4. 依据（哪个 schema / 表 / 列 / 设置 / 文件和行号，以及判断用到的事实，比如「anon 有 SELECT、INSERT 权限；行级权限：关」「抽样 200 行里 37 行不像哈希」「seq_scan 12,000 次，idx_scan 3 次，统计自 2026-11-02 起」）。

## 4. 检查项清单

表头：**适用**、**怎么判断**、**级别**、**误报 / 漏报和对策**。检查代码（如 `rls_disabled`）是存储里的结构化键。

### 4.1 Supabase 式的行级权限（PostgreSQL）

**什么时候算 Supabase 式**：库里有 `anon` 和 `authenticated` 两个角色（不看主机名，所以本机 Supabase、自建 PostgREST 都算）。不是的话这一组不显示。

**对外暴露的 schema**：PostgREST 的 `authenticator` 角色设置里的 `pgrst.db_schemas`（`pg_db_role_setting`，读得到就用）；读不到时按 Supabase 默认 `public`、`graphql_public`，并在依据里写「按默认的 public 判断」。项目里有 `supabase/config.toml` 的 `[api] schemas` 时也算进来。

| 代码 | 怎么判断 | 级别 | 误报 / 漏报 |
| --- | --- | --- | --- |
| `rls_disabled` | 暴露 schema 里的表（`relkind in ('r','p','f')`）`relrowsecurity = false`，而 `anon` 或 `authenticated` 有 `SELECT/INSERT/UPDATE/DELETE` 中任何一种：SELECT / INSERT / UPDATE 用 `has_any_column_privilege`（只给了几列也算），DELETE 用 `has_table_privilege`，都含经 PUBLIC 和角色继承（INHERIT）得到的。只给了几列时依据里列出 anon 能读 / 能写的列，邮箱列只在 anon 能读的列里找。表的所有者是 anon / authenticated（或它们继承的角色）且没开 FORCE 时，所有者跳过 RLS，按没开算；依据按实际写「开着，但所有者是 anon」或「没开，而且所有者是 anon」（`rlsOn`）；修复：RLS 开着时 `FORCE ROW LEVEL SECURITY`，没开时一条 `ALTER TABLE … ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY`，执行一次就修好。外部表（`f`）RLS 不起作用，也按没开算（不生成 SQL）。标题按实际权限写「能读」「能往里写」或「能读写」 | 危险（anon 能读写）；只有 authenticated 有权限时也是危险（任何注册用户能读写全表） | 扩展自己的表（`pg_depend` deptype `e`，如 PostGIS 的 `spatial_ref_sys`）单独归成一条「建议」，说明来自扩展；分区表的子分区一并检查（直接查分区能绕过父表）。没有权限时不报，因为 PostgREST 也读不到。 |
| `rls_policy_always_true` | `pg_policy` 里 permissive 策略，作用于 `anon` / `public`（或 `authenticated`，或它们继承权限的角色：`pg_has_role(…, 'USAGE')`，Supabase 的 anon / authenticated 是 NOINHERIT，只是成员不算），同一张表、同一角色和命令上有不恒真的 restrictive 策略时不报，命令是 INSERT/UPDATE/DELETE/ALL，`USING` 或 `WITH CHECK` 规范化后（`pg_get_expr` 去掉括号和空格、不区分大小写）就是 `true`，并且该角色有相应的表权限 | 危险（写）；只读（SELECT）的 `true` 策略 → 建议：「所有人都能读这张表，确认是不是故意的（比如公开的商品列表）」 | 写成 `1 = 1`、`'a' = 'a'` 这类恒真也认（只认常量比较，不做表达式求值）；`auth.uid() IS NOT NULL` 这种「登录就能写全表」对 authenticated 报建议，认 `(select auth.uid()) is not null`、类型转换、`auth.role() = 'authenticated'`、`auth.jwt() ->> 'role'`、`current_setting('request.jwt.claim.role')` 这些写法；读策略「登录就能读全部」报 `rls_policy_public_read` 建议（依据写邮箱列）。`(select auth.uid()) = user_id` 这类按用户隔离的不报。restrictive 策略不算放宽。 |
| （补充） | 表能被 anon 读到（没开 RLS，或有 `USING (true)` 的读策略），而表里有邮箱列（列名含 `email` / `e_mail` / `邮箱`）时，在那条 RLS 发现的依据里写上「这张表里有邮箱列（列名），谁都能拿到你的用户邮箱列表」 | — | 只看列名，不读值。 |
| `rls_no_policy` | `relrowsecurity = true`、`anon` / `authenticated` 有权限，但这张表没有它们能用的 permissive 策略（只有 restrictive 策略时同样什么都不放行，依据里写明；有 permissive 策略但都是给 service_role 这类别的角色的，依据写「有策略，但都是给别的角色的」） | 建议：解释「库里有数据、页面上是空的」是因为行级权限打开后没有策略，默认谁都读不到 | `FORCE ROW LEVEL SECURITY` 一并说明；只有 service_role 用的表（anon / authenticated 都没权限）不报。 |
| `rls_bypass_view` | 暴露 schema 里的视图和物化视图，`anon` / `authenticated` 能读（`has_any_column_privilege`），视图没设 `security_invoker = true`（PG 15+ 看 `reloptions`；PG 14 及以下视图总是按 owner 执行），并且经视图套视图（`pg_depend` / `pg_rewrite` 递归，最多 8 层）找到的底层表里有一张是这个角色自己读不全的：在不对外暴露的 schema 里、它没有读权限、只能读部分列而视图用到了别的列（按 `pg_depend` 里视图规则引用的列 `refobjsubid`，视图套视图和表达式里的列如 `upper(secret)` 都算；整行引用如 `to_jsonb(t)`、`row_to_json(t)`、`f(t)`、`t::text` 在 `pg_depend` 里只记整张表，改看视图规则 `pg_rewrite.ev_action` 里有没有类型是这张表行类型、`varattno 0` 的 Var，有就把这个角色在表上读不到的列全算上，事实 `wholeRowTables`，依据写「整行引用…可能交出全部列」）、或开着 RLS 而视图 owner 跳过 RLS（superuser、BYPASSRLS，或是表的 owner 且没 FORCE） | 危险。依据写：通过这个视图谁能读到哪些列、哪些表在不暴露的 schema 里 / 本来没权限 / 开着 RLS、在表上没权限读却经视图能读到的列、视图里的邮箱列 | 底层表 anon 本来就能整张读（没开 RLS、有权限）时不报。开着 RLS 的底层表对这个角色有恒真的 permissive SELECT 策略、又没有 restrictive 策略：经视图拿到的不比直接读表多，降成「建议」，标题写「视图用创建者的权限读表」，不说「绕过」（以后把策略改严了视图不会跟着变，所以仍然建议设 `security_invoker`）。物化视图不看 `security_invoker`（RLS 对它不起作用），规则同上，也是危险。 |
| `rls_bypass_function` | 暴露 schema 里 `prosecdef = true` 的函数，`anon`（或 PUBLIC）有 EXECUTE；返回 `trigger` / `event_trigger` 的函数不报（不能经 RPC 调用），扩展的函数不报 | 危险（anon 能调）；只有 authenticated 能调 → 建议 | 函数里自己做了权限判断时也会报（我们不读函数体做判断），文字写「请确认函数里自己检查了调用者」；同时报没设 `search_path` 的 SECURITY DEFINER 函数（建议）。 |
| `service_role_in_frontend` | 见 §5 项目文件扫描 | 危险；判断不出是前端还是后端的文件 → 建议 | 见 §5 |

### 4.2 敏感数据（PG、MySQL、SQLite、MongoDB）

候选列只按名字选（不读不像的列）：

- 密码：列名分词后含 `password`、`passwd`、`pwd`、`pass`（整词）、`密码`；排除类型不是文本的（布尔、数字、日期），以及名字表示“关于密码的信息”的：以 `_at`、`_on`、`_time`、`_date`、`_count`、`_expires`、`_required`、`_set`、`_changed` 结尾，或含 `reset`、`hint`、`policy`、`strength`、`length`。
- 手机号：`phone`、`mobile`、`tel`、`telephone`、`cell`、`手机`、`电话`；身份证：`id_card`、`idcard`、`id_number`、`identity`、`national_id`、`ssn`、`身份证`；银行卡：`card_no`、`card_number`、`bank_card`、`bank_account`、`pan`、`卡号`。

| 代码 | 怎么判断 | 级别 | 误报 / 漏报 |
| --- | --- | --- | --- |
| `plaintext_password` | 抽样的非空值逐个看是不是哈希：bcrypt（`$2a$/$2b$/$2y$/$2x$` + 两位 cost + 53 位）、argon2（`$argon2id$`/`$argon2i$`/`$argon2d$`）、scrypt（`$scrypt$`、`$7$`）、PBKDF2（Django `pbkdf2_sha256$…`、passlib `$pbkdf2-sha256$`、Werkzeug `pbkdf2:sha256:…`、`scrypt:…`）、sha-crypt / md5-crypt（`$5$`、`$6$`、`$1$`）、Django `bcrypt_sha256$`、`argon2$`。空串、`!`、`*` 开头的锁定标记不算。有不是哈希的值 → 报 | 危险（有任何一个不像哈希的值）；全是 32 / 40 / 64 位十六进制（无盐的 MD5 / SHA）→ 建议「是哈希，但很容易被破解」 | 列名叫 password 里面是 bcrypt：不报（测试覆盖）。加密（可逆）而不是哈希的值会被报成明文——文字里写「如果这是加密过的，请确认密钥不在库里」。抽样只看 200 行，后面的行是明文时会漏报，依据里写「抽样 N 行」。 |
| `personal_data`（`facts.kind`：`phone` / `id_number` / `bank_card`） | 非空值里像的比例 ≥ 60% 且至少 5 个才报。手机号：去掉空格、`-`、括号后是 `+` 加 8–15 位数字，或中国大陆 `1[3-9]` 开头的 11 位（可带 `+86`），或带分隔符的号码（`(415) 555-2671`、`020-8888 6666`）；抽样的列名都已经像电话，所以 9–15 位纯数字（可带前导 0，美国 `4155552671`、英国 `07911123456`、澳洲 `0412345678`）也算（订单号这类靠列名排除，`mobile_order_no` 不抽样）；身份证：18 位且末位校验码对（GB 11643 加权模 11），或 15 位老号码且出生日期合法，或 `ssn` 列上 `ddd-dd-dddd`；银行卡：13–19 位数字且 Luhn 校验通过 | 建议：提醒别把这些列给 AI 或公开读；在 Supabase 式库上，这张表又能被 anon 读时升为危险 | 列名 phone、里面是产品编号（`P-10023`、`SKU8812`）：像的比例低，不报（测试覆盖）。纯数字的 ID 偶然过 Luhn 约 10%，靠 60% 的门槛挡掉。只认上面这些格式，别国的身份证号会漏报。 |

结果只写：表、列、「抽样 200 行，37 行不像哈希」/「抽样 200 行里 180 行像手机号」。修复建议：密码列 → 用 bcrypt / argon2 重新存，并把现有用户迁移（登录时重哈希或强制重置）；个人信息 → 在 DBCubby 里标成敏感（1.7.0 的开关，AI agent 和 AI 写查询都看不到值），Supabase 上收回 anon 的读权限或加按用户的策略。「标为敏感」按钮打开这个连接设置里的 AI agent 页，由用户自己勾上这一列（改的是本机设置，不改库；不替用户勾，免得悄悄改设置）。

### 4.3 访问安全

**先判断主机是不是公网**（不发任何包，只看地址）：

- 经 SSH 隧道的连接 → 按「经隧道」处理，不算公网（库的地址相对于跳板机）。
- IP 字面量：回环、私有（10/8、172.16/12、192.168/16）、CGNAT 100.64/10、链路本地、`fc00::/7`、`fe80::/10` → 非公网；其他 → 公网。
- 主机名：`localhost`、`*.local`、`*.internal`、`*.localhost`、单个词（如 docker compose 的 `db`）→ 非公网；1.11.0 认出的托管服务 → 公网；其他主机名用系统解析（连接本来就要解析，`tokio::net::lookup_host`，不另发任何连接），全部解析成非公网地址才算非公网，否则算公网。解析失败 → 按公网处理（看不出就按不安全）。

| 代码 | 适用 | 怎么判断 | 级别 | 误报 / 漏报 |
| --- | --- | --- | --- | --- |
| `no_password` | Redis | 连接没有密码就连上了，并且 `ACL GETUSER <当前用户>` 的 flags 有 `nopass`（Redis 6 以下：没有密码就能连 = 没设密码） | 公网 → 危险；本机 / 内网 → 建议（服务器 `bind` 是 `*` / `0.0.0.0` 且 `protected-mode no` 时写明「同一网络里的其他电脑也能连」） | 本机 docker 的官方 Redis 镜像默认 `protected-mode no`，所以本机只报建议不报危险。`CONFIG GET` 被禁用（托管服务常见）时只用前一条判断，并写明。 |
| `no_password` | MongoDB | 连接没有用户名就能 `listDatabases` → 认证没开；有用户名时看 `getCmdLineOpts` 的 `security.authorization`（没权限读它就是「认证开着」的证据，不算没查成） | 同上 | — |
| `empty_password_account` | MySQL | `SELECT user, host FROM mysql.user WHERE authentication_string = '' AND plugin IN ('mysql_native_password','caching_sha2_password','sha256_password','') AND ssl_type NOT IN ('X509','SPECIFIED')`（只选这两列，不读哈希；只看靠密码登录的插件，`auth_socket` 等外部认证和必须出示客户端证书的账号不算空密码，锁住的账号也不算）。MariaDB 10.4 起账号存在 `mysql.global_priv`（`mysql.user` 只是视图，看不到锁没锁），从这里按 JSON 读（2.0.0，`health/mysql.rs` 的 `MARIADB_EMPTY_PASSWORD`）：不算角色、锁住的和要客户端证书的；`IDENTIFIED VIA unix_socket OR mysql_native_password` 这样几种方式里有一种是不带密码的本地密码，也算；10.4 以前读 `mysql.user`，看旧的 `Password` 列。1.18.0 在 MariaDB 上这一项总是没查成（错误代码按文字比，退一步的查法没跑过）。没权限 → 没查成「换一个能读 mysql.user 的账号」 | host 是 `%` 或非本机 → 危险；只限 localhost → 建议 | — |
| `trust_auth` | PostgreSQL | `pg_hba_file_rules` 里 `auth_method = 'trust'` 的行（PG 10+，一般只有超级用户能读，没权限 → 没查成） | 地址不是本机（`host` 行且 address 不是 127.0.0.1/::1）→ 危险；只有 `local` / 本机 → 不报（本机开发常见） | PG 不允许空密码登录（md5 / scram 拒绝空口令），所以 PG 的「空密码」就是 trust。 |
| `default_password` | 全部（有保存密码的） | 只拿**这个连接自己保存的密码**在本机和一小份常见默认密码表比对（`postgres`、`password`、`root`、`123456`、`12345678`、`admin`、`mysql`、`redis`、`mongo`、`changeme`、`secret`、`example`、`test`、`pass`、`qwerty`、`letmein`，以及和用户名相同），比对用定长时间比较，比完清零。**从不用任何猜的密码去尝试登录。** | 公网 → 危险；其他 → 建议 | 结果里不写是哪一个，只写「这个连接的密码在常见默认密码表里」。 |
| `public_exposed` | 全部（SQLite 除外） | 主机是公网，并且（没密码或没 TLS）；再结合服务器自己的设置作为依据：Redis `protected-mode` / `bind`，MySQL `@@bind_address`，PG `listen_addresses`，MongoDB `net.bindIp` / `bindIpAll` | 危险 | **不做端口扫描**。只连本来就要连的这一个地址。托管服务（Supabase 等）有密码和 TLS 时不报。 |
| `no_tls` | PG、MySQL、MongoDB、Redis | 主机不是本机、不经 SSH 隧道，而这条连接实际没走 TLS：PG 看这条连接自己握手的结果（客户端一侧，不看 `pg_stat_ssl`：经 PgBouncer、Supavisor 等连接池时那是连接池到数据库那一段）；看不出时「没查成」；MySQL `SHOW SESSION STATUS LIKE 'Ssl_cipher'` 为空；MongoDB / Redis 看连接配置是否开了 TLS | 公网 → 危险（密码和数据明文过网络）；内网 → 建议 | 认出的托管服务给具体做法（1.11.0 的服务商表：Supabase 选 require 或下载 CA 改 verify-full，并提示控制台 Database › Settings › SSL Enforcement；Neon / PlanetScale / Atlas / Upstash 用 verify-full）。 |

### 4.4 账号

| 代码 | 适用 | 怎么判断 | 级别 |
| --- | --- | --- | --- |
| `superuser_account` | PG | 当前用户 `rolsuper`、`rolbypassrls`（Supabase 的 `postgres` 就是非 superuser + BYPASSRLS：「这个账号能绕过所有行级权限」）或 `rolcreaterole`（能建账号、改别的账号的密码，PG 16 以前还能把自己加进任何非 superuser 角色，包括表的 owner——比应用需要的多得多，所以也报） | 建议 |
| | MySQL | `SHOW GRANTS FOR CURRENT_USER()` 里有 `ALL PRIVILEGES ON *.*` 或 `SUPER`，或用户名是 `root`；或对 `*.*` 有写权限，同时有 CREATE USER、FILE、SHUTDOWN、RELOAD、GRANT OPTION、`*_ADMIN` 这类管理权限（依据里列出） | 建议 |
| | MongoDB | `connectionStatus` 的角色里有 `root`、`__system`、`atlasAdmin`、`userAdminAnyDatabase`、`dbAdminAnyDatabase` + `readWriteAnyDatabase` | 建议 |
| | Redis | `ACL GETUSER <当前用户>` 是 `+@all`（或 `allcommands`）、没有排除整类命令（`-@…`；只排除几条命令如 `-flushall` 仍算）且 `~*`；`ACL WHOAMI` 只在「unknown command」时推断成 Redis 6 以下（一定是），NOPERM 等其他错误是「没查成」 | 建议 |

连接是从项目文件夹建的（`projects.json` 里有这个连接的链接）时，标题改为「你的应用正在用超级管理员账号连库」，依据写「来自 `.env.production` 的 `DATABASE_URL`」（只写文件名和变量名）。修复：给出建低权限账号的步骤和 SQL 模板（密码写成 `<自己设一个>`），按钮「打开用户和权限」（1.5.0 的页面，走那边已有的预览和确认）；体检这里不执行。Supabase 上说明应用应该用 anon key + RLS，`postgres` 账号只给迁移用。

### 4.5 表结构

| 代码 | 适用 | 怎么判断 | 级别 | 误报 / 漏报 |
| --- | --- | --- | --- | --- |
| `no_primary_key` | PG、MySQL、SQLite | 没有主键。**有唯一约束 / 唯一索引、而且所有列都 NOT NULL 的表不报**（它能起主键的作用：InnoDB 会拿它当聚簇索引，DBCubby 的表格编辑也能用它定位行）；唯一键里有可空列的照样报，依据写「有唯一约束 uq_x，但列可以为空，不能可靠地找到一行」。SQLite 的 rowid 表没有主键也报（rowid 在 VACUUM 时可能变），`WITHOUT ROWID` 表必有主键 | 建议 | 日志类只追加的表也会报，文字写「如果这张表只追加、从不按行修改，可以忽略」。 |
| `fk_without_index` | PG、SQLite（MySQL InnoDB 自动建，不查） | 每个外键：有没有索引的前 n 列正好是外键的列（顺序不限，部分索引不算） | 建议；子表估计行数 < 1000 时不报 | 子表很小时不报，减少噪音。 |
| `seq_scan_heavy` | PG | `pg_stat_user_tables`：估计行数 ≥ 10 万，`seq_scan` ≥ 1000，`seq_scan` > 10 ×（`idx_scan` + 1），平均每次顺序扫描读的行数（`seq_tup_read / seq_scan`）≥ 1 万 | 建议；依据写这几个数和统计开始的时间（`pg_stat_database.stats_reset`），并写明「统计信息可能不准（重启、主从切换后会清零）」 | 夜间报表这种本来就要全表扫的任务会误报，文字里说明。不给具体索引（不知道查询条件），建议用「为什么慢」（1.9.0）看具体的查询。 |
| `seq_scan_heavy` | MySQL | `performance_schema.table_io_waits_summary_by_index_usage` 里 `index_name IS NULL` 的 `count_read` 远大于走索引的读，且表估计行数 ≥ 10 万 | 建议 | performance_schema 没开或没权限 → 没查成。 |
| `sqlite_foreign_keys_off` | SQLite | 库里声明了外键，而 SQLite 默认不检查外键（`foreign_keys` 是每条连接自己的设置，库文件里看不出你的应用开没开）。另外在文件 ≤ 200 MB 时跑 `PRAGMA foreign_key_check`（只读，有截止时间），找到孤儿行就写「已经有 N 行指向不存在的记录，说明你的应用很可能没打开」 | 建议 | 文字明确说「库文件里看不出应用有没有打开，请确认连接时执行了 `PRAGMA foreign_keys = ON`」。 |
| `sqlite_public_dir` | SQLite | 库文件路径在连接所属项目文件夹的 `public/`、`static/`、`www/`、`wwwroot/`、`public_html/`、`dist/`、`build/`、`out/` 下；没有项目链接时看路径里有没有 `public` / `public_html` / `www` / `wwwroot` 这一级 | 危险（网站会把它当静态文件发出去，任何人都能下载整个库） | 只看路径，不访问网站。 |

### 4.6 备份

| 代码 | 怎么判断 | 级别 |
| --- | --- | --- |
| `no_local_snapshot` | 1.12.0 的 `backups/policy.json`：定期快照没打开；或打开了但最近一次成功的**完整**快照（有数据的，`Content::Full`）早于两个周期（依据写最近一份的时间）；或从没成功过。只存了结构的快照（库超过快照大小上限）、只有部分表数据的快照不算数据备份：报「只备份了结构，数据没有备份」/「只备份了部分表的数据」，修法写调高「设置 › 备份」的快照大小上限或用服务商的备份 | 建议。本机的开发库（主机是本机、或 SQLite，且环境不是生产）归到「正常」，写「本机开发库，没开定期快照；如果里面的数据要紧，建议打开」；开着但最近没有成功的完整快照时写最近一份的时间或「最近一次失败了」，只存了结构时也照实写。例外，照样按建议报：连接标成生产（不管在不在本机）；SQLite 文件在项目文件夹里、项目像是直接拿它当正式数据用（`.env.production` 之类生产环境的配置指向它） |
| `redis_no_persistence` | `CONFIG GET save` 为空且 `CONFIG GET appendonly` 为 `no`（`INFO persistence` 的 `aof_enabled:0` 作旁证） | 危险（重启就丢数据）；`CONFIG` 被禁用时 → 没查成，托管服务按服务商写「Upstash 自带持久化」之类 |
| `provider_backup` | 认出的托管服务（1.12.0 的 `providers::BACKUP_DOC_LINKS`）：查不了服务商自己的备份，**不要 API 令牌**，只写「去控制台哪里看」和官方链接 | 建议（只是提醒去看一眼），没认出服务商时不出现 |

## 5. 扫描项目文件（只为 `service_role_in_frontend`）

- **只在**这个连接是从项目文件夹建的（`projects.json` 有链接）、而且是 PostgreSQL 时做；项目文件夹不在了 → 没查成「找不到项目文件夹」。
- **范围**：沿用 1.11.0 的 `SKIP_DIRS`（`node_modules`、`.git`、`dist`、`build`、`.next`…），最深 12 层（Next 的 `app/(group)/a/[id]/…` 很容易超过 8 层），更深的目录不进去，结果标「只看了一部分」并写有几个文件夹太深；只看文本类扩展名：`.js .jsx .ts .tsx .mjs .cjs .vue .svelte .astro .html .htm .json`（只看 `public/`、`static/` 下的）和 `.env*`。
- **上限**：最多看 30,000 个目录项、读 5,000 个文件；单个文件超过 1 MiB 跳过（记数）；总共最多读 64 MiB；整项 5 秒；可以取消。符号链接一律不跟随（不管指向哪里，也就不会有环）。到上限时结果写「只看了 N 个文件」，并且这一项最多是「正常（部分）」——写明没看完，不当成完整的正常。
- **找 key**：
  1. JWT：`eyJ…​.eyJ…​.…`（三段 base64url，每段 10–4096 字符），解码第二段（用已有的 `data-encoding`，上限 4 KB），JSON 里 `role` 是 `service_role` 才算；`ref` 和连接的 Supabase 项目对得上时依据里写「就是这个项目的」。
  2. Supabase 新式密钥：`sb_secret_` 开头。
  3. 变量名：`.env*` 里或代码里 `NEXT_PUBLIC_*SERVICE_ROLE*`、`VITE_*SERVICE_ROLE*` 等带前端前缀、名字含 `SERVICE_ROLE` / `SECRET` 的变量有非空值。
- **前端还是后端**（只报前端）：
  - `.env*` 只看带前端前缀的那几行（`NEXT_PUBLIC_`、`VITE_`、`EXPO_PUBLIC_`、`PUBLIC_`、`NUXT_PUBLIC_`、`REACT_APP_`、`GATSBY_`）：别的行（`STRIPE_SECRET_KEY`、`OPENAI_API_KEY`、`SUPABASE_SERVICE_ROLE_KEY`…）读到就丢，值不看、不进任何结构和日志，读文件的缓冲区用 `Zeroizing`，用完清零。这和 1.11.0「.env 只读数据库相关的行」一样严，没有放宽。
  - 打进前端的配置：`next.config.*` 的 `env: { … }`（和 `publicRuntimeConfig`）、`vite.config.*` 的 `define: { … }` 里的值会被打进前端包 → 危险「会被打进前端」；同一个文件里别的位置的 → 建议（判断不出）。其他配置文件仍按后端。
  - 前端：`.env*` 里带上面前缀的变量；`public/`、`static/` 下的文件和 `.html`；有 `'use client'` 的文件；`.vue`、`.svelte`、`.astro` 组件（排除 `*.server.*`）；Next `pages/` 下（`pages/api/` 除外）；Vite 项目（根目录有 `vite.config.*`）`src/` 下的文件（排除 `server/`、`api/` 目录）。
  - 后端（不报）：`.env*` 里不带前端前缀的变量；`server/`、`api/`、`pages/api/`、`supabase/functions/`、`functions/`、`backend/` 下；`*.server.ts`、`+page.server.ts`、`+server.ts`、`route.ts`、`middleware.ts`；有 `'use server'` 或 `import 'server-only'` 的文件；`.py`、`.rb`、`.go` 等不在扫描范围里。
  - 判断不出（比如 Next `app/` 下没有指令的 `lib/supabase.ts`，可能被前端组件引用）→ **建议**「这个文件可能会被打包进前端，请确认只在服务器上用」，不算正常放过。
- **key 的值不出这个函数**：匹配到就只记文件相对路径、行号、种类（`jwt_service_role` / `sb_secret` / `public_env_name`）和变量名；值不进结果、不进日志、不进 AI、不进导出，内存里的缓冲区读完即丢。

## 6. 修复

### 6.1 「复制给你的 AI」

每条发现都有。前端按界面语言从模板生成，内容：
- 问题和后果（一句话）、涉及的 schema / 表 / 列 / 设置 / 文件和行号；
- 建议的改法（有 SQL 时附上）和注意事项（比如开 RLS 后要加策略，否则前端读不到）；
- 「请用项目自己的迁移方式改（比如 `supabase migration new`、Prisma migrate、Drizzle Kit），不要直接改线上库」；体检时会顺便看项目里有没有 `supabase/migrations`、`prisma/schema.prisma`、`drizzle.config.*`，有就点名（只看文件在不在，不读内容）；
- **不包含**任何密码、key、抽样到的值、主机地址、用户名。生成函数只接收结构化的发现（里面本来就没有这些），另有测试把模板跑一遍检查。

### 6.2 能用 SQL 修的

| 发现 | SQL | 确认框里的大白话 |
| --- | --- | --- |
| `rls_disabled` | `ALTER TABLE s.t ENABLE ROW LEVEL SECURITY;` | 「打开后，没有策略的话前端（anon / 登录用户）就**读不到也写不了**这张表了，页面可能突然变空。」并给出一条最基本的策略（按用户隔离：`CREATE POLICY "own rows" ON s.t FOR ALL TO authenticated USING (auth.uid() = user_id) WITH CHECK (auth.uid() = user_id);`，有 `user_id` / `owner_id` 这类 uuid 列时用它，否则写成注释让用户改列名；表上已经有叫 `own rows` 的策略时换成 `own rows 2`、`own rows 3`…。表上已经有策略、只是 RLS 没开时，依据里写「表上已经有 N 条策略，但行级权限没开，策略现在不起作用」），默认只执行开 RLS，策略作为可选勾选项。先查 `auth.uid()` 在不在（查 `pg_proc` / `pg_namespace` 目录表：`to_regprocedure` 在账号没有 `auth` schema 的 USAGE 权限时会报错，整段上下文就读不到了），不在（自建 PostgREST）就整条策略写成注释，让用户自己改条件 |
| `rls_policy_always_true` | 不自动生成（要知道正确的条件），给模板 | — |
| `rls_bypass_view` | `ALTER VIEW s.v SET (security_invoker = true);`（PG 15+） | 「之后按查询者的权限读，前端可能读到的行变少」 |
| `rls_bypass_function` | `REVOKE EXECUTE ON FUNCTION s.f(args) FROM anon, public;` | 「前端调用这个函数会报没有权限。收回 PUBLIC 的权限也会连带去掉登录用户（authenticated）经 PUBLIC 得到的权限」；另给一条可选的 `GRANT EXECUTE ON FUNCTION s.f(args) TO authenticated;`，供「只想让登录用户调用」时勾选 |
| `fk_without_index` | `CREATE INDEX CONCURRENTLY ix_t_col ON s.t (col);`（SQLite：`CREATE INDEX`） | 「建索引期间会占一些 CPU 和磁盘，大表要几分钟；CONCURRENTLY 不锁写」；事务模式连接池上改成普通 `CREATE INDEX` 并写明会锁写 |
| `no_primary_key` | 有唯一且非空的列时 `ALTER TABLE s.t ADD PRIMARY KEY (col);`；否则 `ADD COLUMN id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY`（PG）/ `ADD COLUMN id BIGINT AUTO_INCREMENT PRIMARY KEY FIRST`（MySQL） | 「会重写整张表并锁住它，大表要很久；请在没人用的时候做」 |

**执行路径**：结果页「用 SQL 修…」打开预览框（SQL、后果、生产库的红条）。点「执行」后**交给查询编辑器同一条路径**：新开一个查询标签页放入这段 SQL 并执行，于是自动经过危险语句确认、生产库确认（输入库名）和 1.12.0 的改之前备份（确认框里那一行「改之前会先备份 …」）。体检不另开一条执行路径，也从不自动执行。生产库上点「执行」时，先弹一次生产库确认（列出语句），取消就不开标签页、不执行；之后查询编辑器还会照常做它自己的确认。修复的标签页总是切到自动提交，执行完不会留下锁着表的打开事务（`fix_leaves_no_lock` 测试执行完查 `pg_locks` 没有这张表的锁）。备份的顺序：改结构的语句（开 RLS、加主键、建索引）是先另开连接做结构备份，备份成功才执行，备份和语句不在同一个事务里；备份失败时语句不执行。修复有多条语句时（开 RLS + 策略、REVOKE + GRANT），作为一段 `BEGIN; …; COMMIT;` 发，走 1.12.0 的「整段一个事务」：中间一条失败就全部回滚（这时什么都没改，1.12.0 照常删掉为它做的备份）；`CREATE INDEX CONCURRENTLY` 不能放进事务，照旧单独执行；MySQL 的 DDL 会自己提交，也单独执行。执行完回到体检标签页时顶上提示「改完了？重新体检看看修好没有」，点一下重新跑整次体检（整次也只要几秒，比只重跑一项简单可靠）。

### 6.3 忽略

每条可以「我知道，忽略」。存成结构化的键（检查代码 + 目标：schema / 表 / 列 / 设置名 / 文件），按连接存在结果文件里（§8）；被忽略的折叠到列表底部「已忽略 N 条」，点开可以「恢复显示」。忽略的发现不计入顶上的危险 / 建议数。

## 7. 查不了时怎么显示

「没查成」的原因代码和对应的「怎么才能查」：

| 代码 | 什么时候 | 显示 |
| --- | --- | --- |
| `no_permission` | SQLSTATE 42501、MySQL 1142/1227/1044、Mongo Unauthorized（13）、Redis NOPERM | 「这个账号没有权限读 X」→「换一个有权限的账号（比如 …）再查」 |
| `timeout` | 语句超时（57014、MySQL 3024）、这一项超过 10 秒 | 「没在时限内查完（每条语句 3 秒，每项 10 秒），可能是库很忙、表很大，或者表被锁住了」（走查时改：这一项超过 10 秒也是这个原因，原来只写 3 秒；后来加上「表被锁住」：抽样每张表等锁 1 秒，十几张表被锁也会攒到 10 秒）→「换个不忙的时候再查」 |
| `locked` | lock_timeout（55P03）、MySQL 1205 | 「表被别的操作锁住了」 |
| `unsupported_version` | 版本太老（PG < 10 没有 `pg_hba_file_rules`，PG < 15 没有 `security_invoker` 时改写成按 owner 判断不算这条） | 「需要 PostgreSQL 10 以上」 |
| `disabled_command` | Redis 的 `CONFIG` / `ACL` 被托管服务禁用（ERR unknown command） | 「服务商不允许读这个设置」→ 服务商控制台的位置 |
| `stopped` / `overall_timeout` | 用户停止 / 整次 60 秒到了 | 「没来得及查」 |
| `project_missing` | 项目文件夹不在了 | 「重新打开项目文件夹」 |
| `error` | 其他错误 | 错误的第一行（引号里的内容换成 `…`，沿用 AI 报错的脱敏函数），不带 DETAIL |

## 8. 结果存在哪里、什么格式

- 数据目录（开发版 `.dev` 那个）下 `health/<连接 id>.json`，先写临时文件再改名，0600；删除连接时一起删。不写进 `connections.json`、`policy.json` 等已有文件，所以 1.12.0 读到的已有文件和以前一模一样，`health/` 目录它根本不看。
- 不加密：里面只有结构（表名、列名、文件相对路径、计数），和 `notes/` 一样；没有任何值、密码、key。
- 格式（只有代码和数字，显示时再翻译）：

```json
{
  "version": 1,
  "last": {
    "at": 1765600000000, "durationMs": 2400, "complete": true, "appVersion": "1.13.0",
    "database": "postgres", "kind": "postgres",
    "checks": [
      { "check": "rls_disabled", "status": "findings", "checked": 42, "total": 42 },
      { "check": "trust_auth", "status": "notChecked", "reason": "no_permission", "detail": "pg_hba_file_rules" }
    ],
    "findings": [
      { "check": "rls_disabled", "level": "danger",
        "target": { "schema": "public", "table": "orders" },
        "facts": { "privileges": ["SELECT", "INSERT"], "roles": ["anon"] } },
      { "check": "plaintext_password", "level": "danger",
        "target": { "schema": "public", "table": "users", "column": "password" },
        "facts": { "sampled": 200, "matched": 37 } }
    ]
  },
  "previous": { "…上一次完整的体检，同样格式…": "" },
  "ignored": [ { "check": "no_primary_key", "target": { "schema": "public", "table": "events" }, "at": 1765600000000 } ]
}
```

- **新出现 / 已修好**：每条发现的指纹 = 检查代码 + 目标（不含 facts）。和 `previous` 比：这次有、上次没有 → 「新」；上次有、这次是「正常」→ 「已修好」（上次有、这次那一项没查成的不算修好）。被停止的一次只存进 `last` 并标 `complete: false`，不挤掉 `previous` 里的完整那次，比较时用最近一次完整的。
- 读的时候：认不出的检查代码、等级、字段一律忽略（以后加检查项时上一版还能读）；`version` 比自己新时只读认得的部分，不改写文件。文件坏了：`version` 不比自己新时改名成 `.bak` 当作没有；比自己新（以后的版本改了字段类型）时原样留着、不写，当作没有上次结果。
- `checks[].unseen`（后来加的，可选，没有时不写）：这次没能看的地方（被锁、超时、没权限的表或列）。「已修好」逐个目标判断：只有这次确实又看了那个地方、没再发现，才算修好；在 `unseen` 里的、检查带 `capped`（超过上限只看了一部分）却没有 `unseenListed` 的、带 `unseenMore`（没看成的太多没记全）的、发现条数超过上限（`more`）的、带 `partial` 却没有 `unseen` 列表的（加这个字段以前写的文件）都不算。只和同一个库的上一次完整结果比（标签页里切了库不会跟另一个库比）。1.12.0 和更早的 1.13.0 读到这个字段会忽略。抽样（明文密码、个人信息）超过 60 张表的上限时，没抽到的列也逐个写进 `unseen`（200 处以内），并加注记 `unseenListed`，表示没看的地方都列全了，其余这次看过的就能显示「已修好」；超过 200 处写 `unseenMore`，整项不算。
- 兼容测试：`tests/compat_1_12.rs` 的 `newer_health_file_is_read_not_overwritten` 喂一份「以后的版本」写的文件（多出的字段、认不出的等级 / 状态 / 原因、`version: 2`），确认读得出、认不出的显示成「没查成」、改动被拒绝且文件原样不动；发布前用 1.12.0 的代码打开 1.13.0 写过的数据目录（有 `health/`），读写设置、连接、密码，打开 SQLite 连接执行查询和带备份的 DELETE、删除一个连接，确认 `health/` 一个字节没变；再用 1.13.0 读回体检记录（包括忽略的那条）并再体检一次。1.12.0 删除连接时不知道要删 `health/<id>.json`，会留下一个用不到的小文件（连接 id 是随机的，不会被别的连接用上），无害。

## 9. 导出

结果页「导出 Markdown…」（应用自己的保存面板），中英文跟着界面语言：标题、体检时间、库、汇总、按危险 / 建议 / 没查成 / 上次的结果 / 正常分组，每条四件事和 SQL；「没查成」写原因和这一项的说明（和界面一样），这次没查成的项上一次完整体检的发现写在「上次的结果（时间）」里。和界面同一套生成函数（前端），所以同样没有密码、key、抽样值；被忽略的单独列在最后。

## 10. 体积

- **不加新的 crate**。JWT 的 base64url 解码用已有的 `data-encoding`，JSON 用 `serde_json`，地址判断用 `std::net`，哈希格式、Luhn、身份证校验位手写（几十行，不用 regex），目录遍历沿用 1.11.0 的扫描代码。
- 后端新代码估计 +150～250 KiB（release，主要是 SQL 文本和中英字典）；前端新标签页单独一个按需加载的 chunk（估计 30～50 KB 未压缩），主包只多入口（菜单项、命令、标签页类型）。按 1.12.0 的基准（.app 23384 KiB，见 docs/performance.md），预计增加 < 0.5 MiB，超过 1 MiB 会先问。

## 11. 不可信的输入和崩溃

- 新模块全部 `#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]`。
- 外部输入：库返回的名字、策略表达式、Redis `INFO` / `ACL GETUSER`、Mongo 文档、项目文件、JWT 段，都有长度上限（行 64 KB 以内处理、JWT 段 4 KB、`INFO` 1 MB、Mongo 文档按驱动上限、项目文件 §5 的上限），解析不了的按「没查成：看不懂服务器的返回」，不当成正常。
- 发现条数每项最多 200 条，策略 / 视图递归最多 8 层。

## 12. 测试计划

- **单元测试**：哈希格式（各种哈希、明文、十六进制、空、锁定标记）；手机号 / 身份证（校验位对 / 错）/ Luhn；列名候选和排除（`password_reset_at` 不选）；主机分类；默认密码表；JWT 解码（service_role / anon / 坏的 base64 / 超长）；前端 / 后端文件分类；Redis / Mongo 白名单（写命令、`CONFIG SET`、`CONFIG GET requirepass`、`ACL LIST`、`EVAL`、`$out`、`$merge`、`insert` 都被拒绝）；结果文件读写、旧结构读新文件、新 / 已修好的指纹比较；AI 修复文字和导出里没有值。
- **集成测试**（`tests/health.rs`，对象都叫 `n113_…`，跑完删掉）：
  - PG 模拟 Supabase：用 docker-compose 里专用的 `supabase-pg` 容器（PostgreSQL 17，端口 5434，环境变量 `TEST_SUPA_PG_URL`，没设时打印 SKIPPED），初始化脚本建 `anon`、`authenticated`、`service_role`、`authenticator` 角色（`authenticator` 上设 `pgrst.db_schemas = 'public, api'`），`auth` schema、`auth.users` 和 `auth.uid()`。共用的测试库里不建任何全局角色。测试自己的表、视图、函数、角色都叫 `n113_…`，放在这个专用容器的 `public` / `api` schema 里（PostgREST 暴露的就是这两个，放进别的库就测不到「对外暴露」），跑完删掉。表：没开 RLS、开了没策略、`USING (true)` 写策略、只读公开策略、按用户隔离的策略（不该报）、绕过 RLS 的视图、`security_invoker` 视图（不该报）、SECURITY DEFINER 函数（anon 能调 / 收回了权限）、trigger 函数（不该报）。
  - 每项会报和不该报的例子：password 列 bcrypt（不报）/ 明文（报）/ MD5（建议）；phone 列手机号（报）/ 产品编号（不报）；身份证校验位对 / 错；没主键 / 有唯一非空键（不报）/ 唯一键可空（报）；外键有 / 没索引；SQLite foreign_keys、放在 public/ 下。
  - 项目文件：scratch 目录里造 Next、Vite、SvelteKit 几个假项目，前端和后端各放一个假的 service_role JWT（测试里现签的假 key），只报前端那个；结果、事件、存储、导出、AI 文字、日志里搜不到 key 的任何片段；超大文件、3 万个文件、`node_modules`、符号链接环都在上限内结束。
  - 低权限账号 `n113_low` 跑一遍：没权限的项是「没查成」，没有一项因此变成「正常」，体检不报错退出。
  - 只读：体检前后比较各表的行数和内容校验和，PG `pg_stat_user_tables` 的写计数和 `last_analyze`，MySQL 的写类 `Com_*`，Mongo 的 `serverStatus.opcounters`（insert/update/delete），Redis 的 `DBSIZE` 和 `INFO commandstats` 里的写命令，都不变。
  - MongoDB / Redis 的访问安全：dbclient 账号（有认证）和无密码的 Redis（报）、带 ACL 密码的 redis-aclfile（不报）、Redis 持久化开 / 关（在测试 Redis 上**不改**配置，持久化关的情况用单元测试喂 `CONFIG GET` 的返回）。
  - 事务模式连接池（pgbouncer）上跑一遍，确认没有会话级语句（沿用 1.11.0 的检查方式）。
  - 性能：示例库（SQLite `examples/sample.sqlite` 的副本、PG 示例库）和建 1,200 张表的 schema `n113_many` 各量一次整次体检的用时，写进 docs/performance.md。
- **发布前发现的问题的回归测试**（`tests/health_edge_cases.rs`，对象叫 `n113r_…`）：1.13.0 发布前发现的每一个问题都有一个会失败的例子，大多是当时的探测改成断言：经视图拿到不暴露 schema / 没权限 / 开着 RLS 的表（含视图套视图、物化视图、只给登录用户的视图）；列级、经 PUBLIC、经继承角色的权限（NOINHERIT 的成员不算）；anon 是表的所有者；restrictive 和 permissive 混用；「登录就能读全部」的六种写法和两种按用户隔离的写法；外部表；`{SSHA}`、`{bcrypt}`、`password_token`、`pw`、`!` 开头的明文、订单号；BYPASSRLS / CREATEROLE 账号；只读事务拒绝写（PG、MySQL）；体检前后 `n_tup_*`、`analyze_count`、`last_analyze` 不变；锁住的表进 `unseen`；5100 张表时写明上限；别的库的 `pgrst.db_schemas` 不算；客户端一侧的 TLS（直连和经 PgBouncer）；MySQL 管理权限、锁住的表；MongoDB 只能列集合的账号（「没查成」）；Redis 别的 ACL 用户 + default 无密码、`+@all -flushall`、NOPERM；SQLite 3100 张表；项目里 12 层目录、`next.config.js` 的 `env`、`vite.config` 的 `define`、句号紧跟的 JWT、`.env` 里不读的行。前端：`src/lib/healthFixed.test.ts`（夹具是锁表后两次体检的真实文件）测逐个目标的「已修好」和只跟同一个库比。
- **再检查时发现的问题的回归测试**（同一个文件里，对象叫 `n113r2_…`）：anon 拥有、RLS 没开（还有 RLS 开着、经继承角色拥有）的表，执行修复后 `relrowsecurity` 和 `relforcerowsecurity` 都是 t，再体检不报；视图交出 anon 读不到的列（直接、`upper(secret)`、视图套视图、只给登录用户），只用了能读的列时不报；只有给 service_role 的策略；美国 / 英国 / 澳洲的纯数字号码；底表策略恒真（`USING (true)`、`USING (1 = 1)`、给 PUBLIC）降成建议，有 restrictive 或按用户隔离时仍是危险；修复脚本中间失败时整段回滚、备份目录不可写时一条都不执行；MySQL 的六种多语句写法都被拒绝、表没建出来，字符串里的 `;` 和结尾的 `;` 照常；71 张表（单独的库里，免得挤掉别的测试的表）时没抽到的写进 `unseen` 并带 `unseenListed`，修好又抽到的表不在里面；体检的 TLS 来自连接自己的握手（`health::probe_access`，没 TLS 的库在公网地址上报危险，有 TLS 时不报），只有结构快照时报「只备份了结构」。这些测试先在修复以前的代码上跑过，都失败（TLS 那两条除外：那是缺测试，代码本来是对的，由变异测试证明它们守得住）。

## 13. 这次不做

- 不读函数体、不分析策略表达式的语义（只认恒真常量）。
- 不查服务商自己的备份 / 设置（不要 API 令牌）。
- 不扫描端口、不从外网探测。
- 不自动修复；批量修复（一次修所有表）不做。
- 邮箱列不单独报（几乎每个用户表都有，报出来是噪音）；只在能被 anon 读到的表的 RLS 发现里写进依据（§4.1）。

### 已知限制

- `rls_bypass_view` 不分视图的输出列和过滤列：只在 `WHERE`、`ORDER BY`、`JOIN … ON` 里用到、没有输出的列（如 `SELECT id FROM t WHERE is_public`），也按「通过它能读到本来没给的列」报危险。这时会多报：anon 读不到这一列的值，最多能按它筛行。按建议给视图设 `security_invoker = true` 无害，只是之后按查询者的权限读，前端拿到的行和列可能变少。要分开得解析 `ev_action` 的目标列表，这次不做。
- 抽样超时后，上次的结果可能不显示（这版不改存盘格式）。体检文件只存最近两次（`last`、`previous`），「上次的结果」取最近一次完整体检里这一项的发现：
  1. 连续两次抽样超时后，上次的明文密码、手机号这类结果就不再显示（两次存下的都是超时的体检）。
  2. 抽样只完成一部分时，没抽到的那几列（在 `unseen` 里）上次的结果不显示：这一项这次算「有问题」不算「没查成」，不进「上次的结果」；那几列这次没看，也不算「已修好」。
  3. 页面会写「没查成」和原因（或者「有 N 列没能抽样」），不会出现假的「已修好」。数据库里的问题还在，抽样一成功就会重新报出来。

  「新」只在底（上一次完整体检）里这一项真的查过、而且这个位置不在底的 `unseen` 里时才标（只改前端：`compare()` 里的「新」多了一个 `lookedAgain(base, f)` 条件，`lookedAgain` 本身没改），所以超时一次之后再查到的老问题不会被标成「新」。反过来，上次没看全的项（抽样没看到的位置超过 200 个、表超过上限、问题超过 200 条，或者上次超时），这次在没看到的位置出现的问题不标「新」，哪怕它真是新出现的。要彻底修好需要在体检文件里按检查项存「最近一次真正查过时的结果」（只加字段），放到以后的版本。
- 电话列里的时间戳：列名带 `ts`、`created`、`updated`、`epoch`、`imei`、`seq`、`ext`、`build`、`device`、`serial` 的不当电话列；值是纯数字、10 位落在 2001–2100 年的秒级时间戳范围（并且不像北美号码）或 13 位落在毫秒范围的不算手机号，14 位以 `YYYYMMDD` 开头的、几乎全是 0 的也不算；一列里匹配上的值全落在秒级范围的（2033 年以后的时间戳一个个看像北美号码），整列不算。北美号码的区号不以 1 开头，而 2001 年 9 月到 2033 年 5 月的秒级时间戳都以 1 开头，所以这段时间戳一个个就能排除，北美号码照样认。
