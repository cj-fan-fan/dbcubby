# 项目文件夹、连接串和托管数据库（1.11.0）

这一页说明 1.11.0「连上你的项目」读什么、不读什么，粘贴连接串能认哪些写法，以及对几家托管数据库做了哪些专门处理、依据是哪篇官方文档。代码里对应的位置：`src-tauri/src/project/`（`envfile.rs`、`frameworks.rs`、`scan.rs`、`connstr.rs`、`providers.rs`、`diagnose.rs`）。

## 打开项目文件夹

入口：菜单 文件 › 打开项目文件夹…、命令面板、空白页上的「打开项目文件夹」按钮，或者把文件夹拖到窗口上。

**只做静态读取，从不运行项目里的代码**：不执行 `drizzle.config.ts`、`knexfile.js`、`settings.py`、`database.yml` 里的 ERB，也不调用 node / python / ruby。认不出来的写法（函数调用、拼接、条件判断）在列表里标「没能自动识别」，并给出文件和行号，让你自己在新建连接对话框里补全。

### 读哪些文件

| 来源 | 文件 | 读什么 |
| --- | --- | --- |
| .env | `.env`、`.env.local`、`.env.development`、`.env.development.local`、`.env.production`、`.env.production.local`、`.env.test`、`.env.test.local`、`.env.staging` 等 `.env.*` | 只读下面清单里的变量 |
| .env 模板 | `.env.example`、`.env.sample`、`.env.template`、`.env.dist` | 只显示为「模板」，不会用占位值建连接 |
| Prisma | `schema.prisma`（含 `prisma/schema/*.prisma`） | `datasource` 块的 `provider`、`url`、`directUrl`（`env("X")` 到 .env 里找） |
| Drizzle | `drizzle.config.ts` / `.js` / `.mjs` / `.cjs` | `dialect`、`dbCredentials.url` 或 host / port / user / password / database 字面量和 `process.env.X` |
| Supabase | `supabase/config.toml`，以及 .env 里的 Supabase 变量 | 本地开发库端口（`[db] port`）；项目地址 `https://<ref>.supabase.co` 只说明是哪个项目，密码要自己填 |
| Knex | `knexfile.js` / `.ts` / `.mjs` / `.cjs` | 各环境的 `client` 和 `connection`（字符串或对象字面量、`process.env.X`） |
| Django | `settings.py`（含 `settings/*.py`） | `DATABASES` 字面量、`os.environ[...]` / `os.getenv(...)` / `env(...)`、`dj_database_url.config(...)` / `.parse(...)` |
| Rails | `config/database.yml` | 各环境的 adapter / host / port / database / username / password / url，`<%= ENV['X'] %>`、`ENV.fetch('X', ...)`、YAML 锚点和 `<<:` |
| SQLite | `*.db`、`*.sqlite`、`*.sqlite3` | 只在文件头是 `SQLite format 3` 时算数据库，只读前 16 个字节 |

### 不读哪些

- 跳过的文件夹：`node_modules`、`.git`、`.hg`、`.svn`、`vendor`、`venv`、`.venv`、`dist`、`build`、`target`、`.next`、`.nuxt`、`.svelte-kit`、`.output`、`.turbo`、`.cache`、`.parcel-cache`、`coverage`、`__pycache__`、`.mypy_cache`、`.pytest_cache`、`.tox`、`bower_components`、`.yarn`、`.pnpm-store`、`Pods`、`.gradle`、`.terraform`、`.vercel`、`.netlify`、`.expo`、`.idea`、`DerivedData`、`site-packages`、`.bundle`、`tmp`、`log`、`logs`。
- 深度最多 8 层，最多看 30 万个目录项（到上限会停下并在列表底部说明）。
- 超过 256 KB 的配置文件整个跳过（列表底部「跳过的文件」里列出）。
- 不跟随指向项目文件夹外面的符号链接。
- 扫描在后台进行，可以随时取消（关掉对话框就取消）。

### `.env` 里读哪些变量

只看变量名，**名字不在清单里的行读到就丢**：值不复制、不保存、不写日志、不传给界面。清单和代码里的 `envfile::EXACT`、`envfile::is_db_var` 一致（改了一边要改另一边）。

按名字精确匹配：

- 通用 / Prisma / Drizzle / Laravel / Rails：`DATABASE_URL`、`DIRECT_URL`、`DIRECT_DATABASE_URL`、`SHADOW_DATABASE_URL`、`DATABASE_URL_UNPOOLED`、`DATABASE_PUBLIC_URL`、`DATABASE_PRIVATE_URL`、`DATABASE_HOST`、`DATABASE_PORT`、`DATABASE_USER`、`DATABASE_USERNAME`、`DATABASE_PASSWORD`、`DATABASE_NAME`、`DATABASE_SSLMODE`、`DB_URL`、`DB_CONNECTION`、`DB_HOST`、`DB_PORT`、`DB_USER`、`DB_USERNAME`、`DB_PASSWORD`、`DB_PASS`、`DB_NAME`、`DB_DATABASE`、`DB_SSLMODE`、`DB_DIALECT`、`DB_CLIENT`、`DB_ENGINE`、`DB_FILE`、`DB_PATH`、`SQLITE_PATH`、`SQLITE_FILE`、`SQLITE_DB`
- libpq：`PGHOST`、`PGHOSTADDR`、`PGPORT`、`PGUSER`、`PGPASSWORD`、`PGDATABASE`、`PGSSLMODE`
- MongoDB：`MONGODB_URI`、`MONGODB_URL`、`MONGO_URI`、`MONGO_URL`、`MONGO_PUBLIC_URL`、`MONGODB_DB`、`MONGODB_DATABASE`、`MONGO_DB`
- Redis / Vercel KV / Upstash：`REDIS_URL`、`REDIS_TLS_URL`、`REDIS_PUBLIC_URL`、`REDIS_PRIVATE_URL`、`REDIS_HOST`、`REDIS_PORT`、`REDIS_USER`、`REDIS_USERNAME`、`REDIS_PASSWORD`、`REDIS_DB`、`KV_URL`、`UPSTASH_REDIS_URL`
- Supabase：`SUPABASE_URL`、`NEXT_PUBLIC_SUPABASE_URL`、`VITE_SUPABASE_URL`、`SUPABASE_DB_URL`、`SUPABASE_DB_PASSWORD`、`SUPABASE_DATABASE_URL`
- Vercel Postgres / Neon：`POSTGRES_URL`、`POSTGRES_PRISMA_URL`、`POSTGRES_URL_NON_POOLING`、`POSTGRES_URL_NO_SSL`、`POSTGRES_HOST`、`POSTGRES_PORT`、`POSTGRES_USER`、`POSTGRES_PASSWORD`、`POSTGRES_DATABASE`、`POSTGRES_DB`、`NEON_DATABASE_URL`、`PGHOST_UNPOOLED`
- MySQL / PlanetScale / Railway：`MYSQL_URL`、`MYSQL_PUBLIC_URL`、`MYSQL_PRIVATE_URL`、`MYSQL_HOST`、`MYSQL_PORT`、`MYSQL_USER`、`MYSQL_PASSWORD`、`MYSQL_DATABASE`、`MYSQL_ROOT_PASSWORD`、`MYSQLHOST`、`MYSQLPORT`、`MYSQLUSER`、`MYSQLPASSWORD`、`MYSQLDATABASE`、`PLANETSCALE_DATABASE_URL`

按形状匹配（只限大写字母、数字、下划线组成的名字）：以 `_DATABASE_URL` 或 `_DB_URL` 结尾，或者以 `POSTGRES_`、`MYSQL_`、`MONGODB_`、`MONGO_`、`REDIS_` 开头。名字里含 `REST`、`TOKEN`、`API_KEY` 的一律不读（比如 `UPSTASH_REDIS_REST_TOKEN`，那是 HTTP 接口的令牌，不是数据库密码）。

`${VAR}` / `$VAR` 只在清单内的变量之间展开；引用了清单外或没定义的变量时，这一项标「有一部分没能识别」，并说明是哪个变量（只说名字）。

### 上限（1.11.0 发布前检查后）

互相引用、很深的嵌套或故意构造的文件不会卡住、不会占满内存，也不会让应用崩溃。超过上限的那一项标「有一部分没能识别」，其余照常显示：

| 上限 | 数值 |
| --- | --- |
| 单个值展开后的长度 | 8 KiB |
| 一个 .env 文件所有展开加起来 | 1 MiB |
| YAML（Rails `database.yml`）节点数，`<<:` 合并进来的也算 | 100 000；锚点 / 别名共享同一份，不复制 |
| JS / TS / Python 配置里表达式的嵌套深度（`a || b || …` 链上每一环都算一层） | 64 |
| 单个文件的解析步数（发布前第二次检查后，主要的保护） | 1 000 000 步，超过就放弃这个文件，标「文件太复杂，没有读完」。步数和机器忙不忙无关，同一个文件每次结果一样；250 KB 的正常 `.env` 约 4 700 步，250 KB 的 `database.yml` 约 2.7 万步 |
| 单个文件的解析时间（最后一道兜底） | 2 秒（墙钟），超过标「读这个文件用的时间太长（电脑可能正忙），没有读完」，旁边有「重试」 |
| 读 Compose 文件 | 和别的配置文件一样受大小、节点数、步数、时间和「取消」的限制 |
| 单个配置文件大小 | 256 KB（更大的跳过） |

解析阶段也检查「取消」，扫描任何时候都能取消。

### 不读哪些文件夹

下面这些文件夹本身不扫描，提示「请选择具体的项目文件夹」：`/`；个人主目录和它的每一级上级（`/Users`）；`/Volumes` 和下面的每个磁盘（`/Volumes/X`）；系统文件夹 `/System`（含下级）、`/Library`、`/Applications`、`/private`、`/private/var`、`/private/tmp`、`/private/etc`、`/usr`、`/usr/local`、`/bin`、`/sbin`、`/opt`、`/opt/homebrew`、`/cores`、`/dev`、`/etc`、`/var`、`/tmp`；所有应用的临时文件夹 `/var/folders`（`/private/var/folders`）、它下面的一级和两级、每个用户的 `T`（也就是 `$TMPDIR`）和 `C`，以及 `$TMPDIR` 本身。大小写不同、末尾带 `/`、`..`、符号链接都按实际指向判断。这些文件夹里面的具体项目照常扫描（比如 `/private/tmp/my-app`、`mktemp -d` 在 `$TMPDIR` 里建的文件夹）。「文稿」「下载」「桌面」本身要先确认才扫描。拖进来的是 SQLite 数据库文件（按文件头判断，不看扩展名）时，直接打开「用这个文件新建 SQLite 连接」。

### 开发库还是生产库

每一项都给出判断理由：文件名（`.env.production`）、变量名（`PROD_DATABASE_URL`）、配置里的环境段（`production:`）、地址。**拿不准的一律按生产库处理**，并写明「拿不准，按生产库处理」，可以在列表里改。

名字（文件名、变量名、环境段）说是开发 / 测试时，只有地址在本机才按名字算：`localhost`、IPv4 的 `127.x.x.x`（只认真正的地址，`127.db.example.com` 这种域名不算）、`::1`、unix socket、`host.docker.internal`、项目里的 SQLite 文件，以及项目里 Compose 文件定义的服务。

Compose 服务（发布前第二次检查后）：扫描时静态读取项目里所有的 Compose 文件（`compose.yml`、`compose.*.yml`、`docker-compose.yml`、`docker-compose.*.yml`，以及对应的 `.yaml`，子文件夹里的也算；发布前第三次检查后 `composer.yml` 这类名字不算），收集 `services:` 下的服务名，以及每个服务的 `container_name`、`hostname` 和网络别名（`networks: … aliases:`）。不带点的主机名只有和其中一个对上才算本机的服务；`pgprod`、`corpdb`、`dbserver01`、Render 内部地址 `dpg-…-a` 这类对不上的，看不出在不在这台电脑上，一律按生产库处理。公司内网常用这种不带点的主机名（DNS 搜索域、/etc/hosts、VPN），可能就是共享的生产库。文件名或路径里有 `prod` / `production` 的 Compose 文件（`docker-compose.prod.yml`、`deploy/prod/docker-compose.yml`）是用来部署生产的，它定义的服务不算开发的证据。`extends` / `include` 引用的文件不读，那里定义的服务对不上，按生产库处理（安全的方向）。

地址不在本机（云上的托管服务商、局域网地址、对不上 Compose 的主机名）时按生产库处理，理由只写确实知道的事，例如「名字像开发库，但看不出地址 pgprod 在这台电脑上，按生产库保护；如果确定是开发库，可以改」（测试库同样写「名字像测试库」）。名字说是生产的，不管地址都按生产库。生产段不会拿 `.env.development` / `.env.test` 的值来填，找不到就标「没有解析出来」。按生产库建的连接会打开已有的「生产」标记和对应的保护（危险语句确认、AI 和 agent 的只读限制等）。

### 密码

扫描读到的密码只留在 Rust 这边：界面只拿到「已找到密码」这个标记和一个不透明的编号。点「添加」时由 Rust 直接把密码写进钥匙串（开发版写 `~/Library/Application Support/dev.dbclient.desktop.dev/passwords.json`，权限 0600），connections.json、日志、历史、错误信息、AI 请求和 MCP 输出里都不会出现。扫描结果在对话框关闭时丢弃。agent（MCP）没有扫描项目的能力。

### 记住打开过的项目

`projects.json`（和历史、设置同一个数据目录）只记路径、名字、建过的连接（连接 id 和来源，比如 `.env.production:DATABASE_URL`）、打开时间，最多 30 个；不记密码，也不记 .env 的内容。1.10.0 不认识这个文件，直接忽略。重新打开时会重新扫描：连接已经存在的标「已添加」；记过的项目里地址或密码变了，标出来并问你要不要更新，确认之后才改，从不悄悄改。

更新时，如果这次判断比连接现在的环境更严格（比如从开发变成生产），确认框里写明「这次判断为生产库」，默认一起升级；不想升级要自己勾「保留现在的环境」。连接的环境以前被手动改过的，确认框里也会说。判断变宽松时从不放宽，保留原来的环境。`projects.json` 里每个连接多记一个可选的 `judged`（上次的判断），用来判断「这次是不是更严格了」；同一个判断你选了保留，下次不会再问。

## 粘贴连接串

在新建连接对话框里粘贴（选类型那一步和「常规」页都有输入框），或者在空白页、侧栏上直接按 ⌘V（只响应粘贴事件，不会主动读剪贴板）。能认的写法：

- `postgres://`、`postgresql://`，含百分号编码、IPv6 `[::1]`、多主机 `h1,h2:5433`（用第一个，其余在说明里列出）、unix socket（`%2Fvar%2Frun%2Fpostgresql` 或 `?host=/tmp`）、`sslmode`、`sslrootcert` / `sslcert` / `sslkey`、`connect_timeout`、Prisma 的 `pgbouncer=true` / `schema` / `connection_limit`
- libpq 的 `key=value` 写法：`host=… port=… dbname=… user=… password='…' sslmode=…`
- `mysql://`、`mariadb://`，`ssl-mode`、`sslaccept`、`ssl={"rejectUnauthorized":true}`、`tls=true`、`?socket=/tmp/mysql.sock`
- `mongodb://`、`mongodb+srv://`（密码从 URI 里拿出来，存进钥匙串）
- `redis://`、`rediss://`（`/3` 是库号）
- `sqlite:`、`sqlite:///`、`file:`
- JDBC：`jdbc:postgresql://…?user=…&password=…`、`jdbc:mysql://…?useSSL=true`
- SQLAlchemy：`postgresql+psycopg2://`、`postgresql+asyncpg://`、`mysql+pymysql://`、`sqlite+aiosqlite://`
- CockroachDB：`cockroachdb://` 按 PostgreSQL 连，并注明
- 暂不支持（会直接说）：SQL Server（`sqlserver://`、`mssql://`）、Turso / libSQL（`libsql://`）、Firebase、Cloudflare D1

用不上的参数（比如 `application_name`、`connection_limit`、`retryWrites`）会列出来，说明「已忽略」。显示出来的连接串里密码换成 `****`，名字里带 password、token、secret、key、auth、credential 的参数和认不出的参数，值也换成 `****`。空密码（`user:@host`）当作没有密码。像 `[YOUR-PASSWORD]`、`<password>` 这样的占位符不当密码。

密码里有 `@`、`:`、`/` 没编码时照样能认（用户信息到最后一个 `@` 为止）。有没编码的 `?`、`#`、`&`，分不清哪里是密码、哪里是参数时，不猜，直接说「看不懂，请把密码里的特殊字符编码」（比如 `#` 写成 `%23`），保证密码的任何一部分都不会进主机、端口、参数、显示的连接串或 connections.json。解析失败时粘贴框会清空。

粘贴的串本来就经过前端，所以解析出的密码会回填到对话框的密码框里（和手打的一样，保存时进钥匙串）；这和扫描项目不同，扫描读到的密码不回前端。回填的密码不进日志、撤销栈和错误信息。

粘贴的是下面这些托管服务商的地址时，新建的连接默认按生产库处理（名字起成「Supabase · postgres」这样），说明里写明“可以改”；编辑已有连接时粘贴不改它的开发 / 生产设置。

## 托管数据库

只按主机名识别。**不是下面这些服务商的地址，行为和 1.10.0 完全一样。** TLS 只会加强、从不减弱：连接串要求得更严就按连接串来。

| 服务商 | 怎么认 | 新建连接的 TLS | 其他 |
| --- | --- | --- | --- |
| Supabase | `*.supabase.co`、`*.pooler.supabase.com` | `require`（证书由 Supabase 自己的 CA 签发；要校验就在 SSL 页选它的 CA 文件，再改成 verify-full） | 直连 `db.<ref>.supabase.co:5432` 默认只有 IPv6；共享连接池 5432 是会话模式、6543 是事务模式；专用连接池 6543 是事务模式 |
| Neon | `*.neon.tech` | `verify-full`（公共 CA） | 主机名带 `-pooler` 的是事务模式连接池；计算节点闲置会休眠，默认连接超时放宽到 30 秒，测试连接和侧栏连接时都提示「可能在唤醒」 |
| PlanetScale | `*.psdb.cloud` | `verify-full`（公共 CA） | 密码可以限制 IP |
| Railway | `*.proxy.rlwy.net`（公网 TCP 代理）、`*.railway.internal`（只在 Railway 内网可达） | `require`（Railway 的 Postgres 镜像用自己生成的证书） | 内网地址在列表里标「没能自动识别」并说明要用公网 TCP 代理地址 |
| Render | `*.render.com`（外部地址）、`dpg-…`、`red-…`（内部地址，只在 Render 内网可达） | Postgres、Key Value：`require` | 外部连接要在 Access Control 里放行 IP |
| Upstash | `*.upstash.io` | Redis：`verify-full`（公共 CA） | 可以设 IP 白名单 |
| MongoDB Atlas | `*.mongodb.net` | `verify-full`（公共 CA） | 要在 Network Access 里放行 IP |
| CockroachDB Cloud | `*.cockroachlabs.cloud` | 不改（按连接串） | 按 PostgreSQL 连，注明 |

### 事务模式连接池（PgBouncer、Supavisor 6543、Neon `-pooler`）

事务模式下，每个事务可能落在不同的服务器连接上，所以跨事务的会话状态（`SET`、临时表、`LISTEN`、会话级 advisory lock）和命名预处理语句都不可靠。1.11.0 对这种连接：

- 自动识别（Supabase 6543、Neon `-pooler`、连接串里的 `pgbouncer=true`），也可以在连接对话框「高级」页手动选「事务模式连接池：自动 / 是 / 否」。这个字段（`transactionPool`）是新加的可选字段，1.10.0 读到会忽略，保存时丢掉（回到按地址自动判断）。
- 目录查询改用不命名的语句；带参数的查询、表格编辑、导入、看结果形状这些需要预处理的操作，把「准备 + 执行」包在同一个事务里做完。
- 手动提交模式（BEGIN…COMMIT）照常可用：事务期间连接池会一直把同一个服务器连接留给你。
- 做不了的：**数据对比**（需要跨多条语句保持一致的快照），会直接说「事务模式连接池不支持，请改用直连或会话模式地址」。

1.11.0 发布前检查后，所有会留下会话状态的地方都查过一遍。事务模式下，任何会话级语句都会落在当时空闲的那条服务器连接上，并留给之后拿到它的别的客户端（包括线上应用），所以：

| 地方 | 做法 |
| --- | --- |
| agent 读数据 | 不再发会话级 `SET`、`RESET ALL`、`pg_advisory_unlock_all()`；只读、`statement_timeout`、`lock_timeout`、`idle_in_transaction_session_timeout` 都在每次 `BEGIN READ ONLY` 之后用 `SET LOCAL` 设。读之前记下这条服务器连接已经持有的会话级 advisory lock，读完在同一个事务里（`ROLLBACK` 之前）只放掉这次读新拿的（比如 STABLE 自定义函数里加的锁），别的客户端留在这条连接上的锁不动；读出错时先回到读之前的 savepoint 再放（发布前第二次检查后）。发布前第三次检查后：同一把锁拿了很多次时，在服务器上用一个 `DO` 循环一次放完，不再一次一个来回；savepoint 名字带随机后缀 |
| agent 写数据（批准后） | 会留下会话状态的语句在请求批准之前就拒绝，并说明原因：不带 `LOCAL` 的 `SET`、`RESET`、`LISTEN`、`UNLISTEN`、`PREPARE`、`DEALLOCATE`、`DISCARD`、`DECLARE`（agent 用不到游标，全部拒绝）、`LOAD`、临时表 / 视图 / 序列（`ON COMMIT DROP` 的除外）、`SELECT … INTO TEMP`、会话级 advisory lock、第三个参数不是字面量 `true` 的 `set_config`、`dblink_connect`，以及 `DO` 块里的这些（见下面「怎么认」） |
| 设计表、结构同步、用户和权限、批量加注释 | `lock_timeout` 改在各自的 `BEGIN` 之后用 `SET LOCAL` |
| 结构快照（从 .sql 文件） | 临时 schema 的建、跑、读都在一个事务里，读完 `ROLLBACK`，直连也这样；建临时库的方式在事务池上也包在一个事务里。发布前第二次检查后：`CREATE INDEX CONCURRENTLY`、`DROP INDEX CONCURRENTLY`、`REINDEX … CONCURRENTLY`、`REFRESH MATERIALIZED VIEW CONCURRENTLY`、`DETACH PARTITION … CONCURRENTLY` 去掉 `CONCURRENTLY` 再执行，结构一样；文件里的事务语句照文件的意思生效：顶层的 `BEGIN` / `START TRANSACTION` 换成一个 savepoint，`COMMIT` / `END` 换成释放它，`ROLLBACK` / `ABORT` 换成回滚到它，文件自己的 `SAVEPOINT`、`ROLLBACK TO`、`RELEASE` 原样执行，所以文件回滚掉的表不会出现在快照里（发布前第三次检查后，内部 savepoint 名字带随机后缀，文件里自己叫 `dbclient_file_tx` 的 savepoint 不会和它混在一起）；`SET TRANSACTION …`、`SET SESSION CHARACTERISTICS …` 在快照的事务里已经太晚，跳过并在备注里写明；`VACUUM`、`ANALYZE`、`CHECKPOINT`、`CLUSTER`、`ALTER SYSTEM`、`REINDEX DATABASE / SCHEMA / SYSTEM`、`PREPARE TRANSACTION` 这类和结构无关的维护命令跳过，在备注里单独写明；对象太多、一个事务里锁不够（53200 / out of shared memory）时，说明原因（每建一个对象占一个锁），建议调大 `max_locks_per_transaction` 或者把文件拆开，不留任何改动 |
| 导出 SQL | 整个导出包在一个只读事务里，`search_path` 用 `set_config(…, true)` |
| 查询编辑器 | 和 agent 写数据同一套规则（只有 `DECLARE` 不同：只拦 `DECLARE … WITH HOLD`，事务里的普通游标照常），不执行，说明原因并建议用 `SET LOCAL` 或直连 |
| 执行 SQL 文件 | 遇到上面这类语句时停下，说明是第几行（pg_dump 文件开头就有几条 `SET`，请改用直连地址） |
| 数据对比 | 照旧直接拒绝 |
| 命名预处理语句 | 照旧：包在同一个事务里准备并执行 |

怎么认（发布前第二次检查后）：查询编辑器、执行 SQL 文件和 agent 用同一个分词器，字符串和注释里的字不算，函数按调用（`名字(`）认，大小写、中间夹注释、带 schema 前缀（`pg_catalog.`）、加引号的名字、CTE、子查询、`EXPLAIN ANALYZE` 里都认得出。`set_config` 只在第三个参数不是字面量 `true`（或 `is_local => true`）时拦。`CREATE FUNCTION` 只是把函数体存起来，函数体里有什么都不拦。`DO` 块会拆开看：块里的语句（`SET`、`RESET`…）、调用的函数、`EXECUTE` 执行的字符串（以及字符串里再执行的 `DO` 块），有会话状态就拦。发布前第三次检查后：`DO` 块按线性时间拆解，几百 KB 的块也只要几毫秒；看不出来的动态 SQL 一律拦，提示「这段动态 SQL 看不出会不会留下会话状态，事务模式连接池上不能执行；请改用直连或 session 池」，包括 `EXECUTE` 后面不是单个字符串字面量（拼接 `'SE' || 'T …'`、变量、`format(…)` 等）、字符串里套字符串超过 4 层。

已知的限制：自定义函数内部加的会话级 advisory lock（或别的会话状态），从调用 `SELECT my_func()` 上看不出来，查询编辑器和 agent 写数据都拦不住。agent 读数据有上面那条兜底（读完放掉新拿的锁）；查询编辑器和 agent 写数据上，请在函数里用 `pg_advisory_xact_lock`，或者改用直连地址。

已知的限制：动态 SQL（`EXECUTE` 拼接的字符串、变量、`format(…)`）在执行之前看不出内容，事务模式连接池上一律拦下，哪怕实际执行的语句没有会话状态；需要的话请改用直连或 session 模式的连接池。agent 读数据按键和模式认「新拿的锁」：别的客户端正好在这条服务器连接上留了同一个键的锁、读又重入拿了一次时，这一次放不掉。

MySQL、SQLite、MongoDB、Redis 没有这种连接池模式，不受影响。

测试环境：`docker-compose.yml` 里的 `pgbouncer` 服务（事务模式、`max_prepared_statements = 0`，端口 6432），集成测试 `tests/pgbouncer.rs`（`TEST_PGBOUNCER_URL`）。

### 连不上时的说明

「测试连接」失败、或者从侧栏打开连接失败时（侧栏错误下面的「怎么办」），都用同一套说明，给出三段：出了什么事、可能的原因、怎么办；原始错误放在「技术细节」里（密码换成 `****`）。分类：用户名或密码错误、连接池用户名格式不对（Supabase `postgres.<ref>`）、找不到主机（服务商域名拼错时给出「是不是…」，可以一键替换）、Supabase 项目已暂停、连接被拒绝（本机的库没启动）、超时（IP 白名单，指出在服务商控制台的哪里设置）、只有 IPv6、服务器要求 SSL、`no pg_hba.conf entry … SSL off`（服务器可能要求 SSL，也可能是你的 IP 不在允许名单里：两种都说，按服务商的实际情况排先后：要求 TLS 的服务商先说 SSL，其余先说 IP）、数据库不存在、连接数满了、内网地址。不会自动重试。

给 agent（MCP）的错误文字不变，和 1.10.0 一字不差。

### 官方文档

下面是规则的依据，也是界面里「查看文档」能打开的链接（界面只能打开 `diagnose::DOC_LINKS` 里的地址）：

- Supabase
  - 连接方式、直连 / 会话 / 事务连接池、IPv6：<https://supabase.com/docs/guides/database/connecting-to-postgres>
  - SSL：<https://supabase.com/docs/guides/platform/ssl-enforcement>
  - 网络限制（IP 白名单）：<https://supabase.com/docs/guides/platform/network-restrictions>
  - 项目暂停 / 恢复：<https://supabase.com/docs/guides/platform/upgrading>
  - Tenant or user not found：<https://supabase.com/docs/guides/troubleshooting/tenant-or-user-not-found>
- Neon
  - 连接池（`-pooler`、事务模式）：<https://neon.com/docs/connect/connection-pooling>
  - 安全连接（`sslmode`）：<https://neon.com/docs/connect/connect-securely>
  - 休眠和唤醒：<https://neon.com/docs/introduction/scale-to-zero>
  - IP 白名单：<https://neon.com/docs/introduction/ip-allow>
  - 连接错误：<https://neon.com/docs/connect/connection-errors>
- PlanetScale：安全连接 <https://planetscale.com/docs/vitess/connecting/secure-connections>
- 几个项目共用一个地址、靠账号区分的（`providers::shared_by_projects`，恢复前判断“是不是同一个地方”时比整个账号；账号里有点号的，不管什么地址都比）
  - Supabase 共享连接池 `*.pooler.supabase.com`，账号 `postgres.<项目>`：<https://supabase.com/docs/guides/database/connecting-to-postgres>
  - PlanetScale `*.psdb.cloud`，每个密码只属于一个分支；PostgreSQL 的账号是 `<角色>.<分支>`：<https://planetscale.com/docs/vitess/connecting/connection-strings>、<https://planetscale.com/docs/postgres/connecting>
  - TiDB Cloud 共用网关 `*.tidbcloud.com`，账号 `<前缀>.<账号>`：<https://docs.pingcap.com/tidbcloud/select-cluster-tier/#user-name-prefix>
  - Prisma Postgres `db.prisma.io`、`pooled.db.prisma.io`：同一个库的每份凭据账号都一样，只有密码不同，所以账号不同就是另一个库：<https://www.prisma.io/docs/postgres/database/direct-connections>
- Railway
  - 内网：<https://docs.railway.com/reference/private-networking>
  - PostgreSQL：<https://docs.railway.com/guides/postgresql>
  - TCP 代理：<https://docs.railway.com/reference/tcp-proxy>
  - Postgres 镜像的证书：<https://github.com/railwayapp-templates/postgres-ssl>
- Render
  - 创建和连接 PostgreSQL：<https://render.com/docs/postgresql-creating-connecting>
  - 内网：<https://render.com/docs/private-network>
  - Key Value：<https://render.com/docs/key-value>
- Upstash：安全（TLS、IP 白名单）<https://upstash.com/docs/redis/features/security>
- MongoDB Atlas
  - 安全常见问题：<https://www.mongodb.com/docs/atlas/reference/faq/security/>
  - IP 访问列表：<https://www.mongodb.com/docs/atlas/security/ip-access-list/>

## 服务商自带的备份（1.12.0）

「备份和恢复」页对认出来的托管数据库显示一段说明：服务商自己有没有备份、留多久、在控制台哪里恢复，附官方页面链接（界面只能打开 `providers::BACKUP_DOC_LINKS` 里的地址），并写明「以官方页面为准」。只是文字，不用任何 API 令牌，也不连服务商的接口。

以下内容 **2026-12-13** 按官方文档核对；价格和套餐会变，以官方页面为准。

- **Supabase**（<https://supabase.com/docs/guides/platform/backups>）：免费版没有自动备份，官方建议自己定期导出（如 `supabase db dump`）。Pro 保留最近 7 天的每日备份，Team 14 天，Enterprise 最多 30 天；时间点恢复（PITR）是付费附加项，打开后不再做每日备份。恢复会替换当前库，期间项目不可用；Storage 里的文件、自建角色的密码不在备份里。位置：Dashboard › Database › Backups。
- **Neon**（<https://neon.com/docs/introduction/branch-restore>，<https://neon.com/docs/postgres/backup-restore/history-window>，<https://neon.com/docs/introduction/plans>）：可以把分支恢复到历史窗口内的任意时间点（精确到毫秒）。Free 最多 6 小时（最多 1 GB 改动），Launch 最多 7 天，Scale 最多 30 天；另有手动快照，付费套餐有定时备份。恢复会覆盖该分支上的所有数据库，旧状态另存为 `{branch}_old_{时间}` 分支（占分支数和存储）。位置：Console › 分支 › Backup & Restore。
- **PlanetScale**（<https://planetscale.com/docs/postgres/backups>，<https://planetscale.com/docs/vitess/backups>，<https://planetscale.com/pricing>）：没有免费版。Postgres 每 12 小时自动备份，默认保留 2 天，可以恢复到时间点；Vitess 也有自动备份（官方页面对频率的说法不一致，以页面为准）。恢复会建一个新分支，不覆盖原来的；Postgres 恢复不带扩展，角色密码会重置。位置：数据库 › Backups。
- **Railway**（<https://docs.railway.com/reference/backups>，<https://docs.railway.com/reference/pricing/plans>）：按卷备份。Pro / Enterprise 工作区新建的数据库默认打开每天（留 6 天）、每周（留 27 天）、每月（留 89 天）三种计划，其他套餐默认没有；按卷价格计费。恢复会挂上一个新卷，原来的卷留在项目里；清空卷会删掉它的全部备份。免费 / 试用 / Hobby 能不能用备份，官方页面没写清楚。位置：服务设置 › Backups。
- **Render**（<https://render.com/docs/postgresql-backups>，<https://render.com/docs/key-value>）：免费版 Postgres 没有恢复功能，要自己用 `pg_dump`。Hobby 可以恢复到过去 3 天内，Pro 及以上 7 天，恢复会新建一个数据库实例；手动导出（逻辑备份）保留 7 天。Key Value 没有备份，只有付费版的磁盘持久化，免费版没有持久化。位置：数据库 › Recovery。
- **Upstash**（<https://upstash.com/docs/redis/features/backup>，<https://upstash.com/docs/redis/help/production-checklist>）：每日自动备份要自己打开，付费套餐才有，保留 1 或 3 天（3 天需要 Prod Pack）；Enterprise 可以每小时备份。恢复前会先删掉目标库的全部数据。位置：数据库详情 › Backups。
- **MongoDB Atlas**（<https://www.mongodb.com/docs/atlas/backup-restore-cluster/>，<https://www.mongodb.com/docs/atlas/backup/cloud-backup/free-cluster-backup/>，<https://www.mongodb.com/docs/atlas/backup/cloud-backup/configure-backup-policy/>）：免费 M0 的每日快照是付费可选项（预览中，留最近 4 份）；Flex 每天自动快照，保留最多 8 天；专用集群（M10 及以上）默认打开云备份，按小时（每 6 小时，留 7 天）、天、周、月、年分别保留；连续备份（PITR）另外付费。需要 Project Backup Manager 或 Project Owner 角色。位置：Database › Backup。

CockroachDB Cloud 没有写（不在这次核对范围内）。

## 暂不支持

- **Turso / libSQL**：评估过，这一版不做，原因见 CHANGELOG 1.11.0。
- **Firebase**（不是 SQL 数据库）、**Cloudflare D1**（只能经 Cloudflare 的 HTTP API 访问）、**SQL Server**：粘贴或扫描到时直接说「暂不支持」。
