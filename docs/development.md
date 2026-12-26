# 开发：测试、测试库、打包和签名

给想改代码、跑测试的人。怎么准备环境、运行开发版、打包，先看首页的[「从源码运行」](../README.md#from-source)和[「开发与验证」](../README.md#development)；提交前要过的四条也在那里。这里是更细的部分：界面文字怎么加，每一组测试测什么、要哪些环境变量，测试库怎么起，打包和签名的细节。

下面的命令除了特别写明的，都在 `src-tauri/` 里执行。测试只用编造的数据和一次性的测试账号；连数据库的测试在库里建带固定前缀的表、库或 key，跑完删掉，请用专门的测试库。

## 界面语言

1.10.0 起界面有中文和英文。设置 › 通用 › 语言：跟随系统（默认）/ 中文 / English。跟随系统时，macOS 的首选语言是中文（`zh-*`，简体繁体都算）就用简体中文，其他语言一律用英文。

- **切换立即生效**：界面重新画一遍（标签页、结果、没保存的改动都在 store 里，不会丢；标签页标题也换成新语言），原生菜单栏同时重建，后端之后的报错、提示、通知、agent 批准窗口也用新语言。切换前检查所有标签页：有没保存的改动（表格编辑、结构设计、用户和权限的改动等），或者只在页面自己手里的草稿（正在写的表说明、Redis 字符串值、数据对比 / 结构对比 / 库的说明里没保存的输入、打开的对话框里填了一半的内容、AI 栏里正在进行的请求、没采纳的结果、没发出的问题或多轮对话），就不让切换，设置页列出是哪个标签页的哪一份、请先保存或放弃（`src/lib/switchGuard.ts`、`src/lib/localDrafts.ts`）。开发版里切换用时 59–157 毫秒（8 次，含重画整个窗口）。
- **要下次启动才换的**：macOS 自己画的面板——打开 / 保存文件的对话框、文本框的右键菜单（拼写、替换这些）。它们的语言由 macOS 在应用启动时按 `AppleLanguages` 决定，进程运行中改不了；所以切换时应用把选择写进自己的 `AppleLanguages`（选“跟随系统”时删掉），设置页上写明这一点。`Info.plist` 声明了 `en` 和 `zh-Hans` 两种本地化。
- **不翻译的**：你的数据和你写的东西（库的说明、收藏、查询、结果）；发给 AI agent 的 MCP 工具说明、错误和结果说明（agent 读中文没有问题，改了会让已经写好的 agent 提示失效；agent 活动面板按界面语言显示翻译后的文字，详情里能看到发给 agent 的原文，1.10.0 以前的记录照旧显示原文），agent 自己写的理由；保存的数据格式（设置、`connections.json`、`.dbconn`、定时任务、历史都只存代码和英文键，从不存界面文字）。
- **退回 1.9.0 是安全的**：1.10.0 写的文件 1.9.0 都读得了。设置里新加的 `language` 和 agent 活动记录新加的 `made` 列 1.9.0 不认识，会忽略；定时任务的危险语句照旧存成一行行文字（`dangers`，1.9.0 读它、显示它），按语言显示用的结构化结果另存在 `dangerItems`，1.9.0 忽略（`src-tauri/src/schedule/model.rs` 里有一份 1.9.0 的结构定义，测试用它读 1.10.0 写的 `schedules.json`）。退回后 1.9.0 显示的危险语句是确认时的语言；英文界面导出的库的说明（Markdown）1.9.0 导入不了；在 1.10.0 选过语言的话，macOS 面板的语言在 1.9.0 里也还是那个（`defaults delete db-client AppleLanguages` 可以清掉）。
- **AI 跟着界面语言**：⌘I 的说明和假设、解释这条、为什么慢、出错了帮我改都用界面语言回答；「核对 SQL」的提示也翻译了。
- **库的说明导出**：Markdown 的标题跟着界面语言；导入时中文、英文标题都认（包括 1.9.0 及以前导出的中文文件），可以混着写。
- **输入库名确认**的危险操作照旧要输入库名（不是翻译过的词）。
- 日期和时间按界面语言的写法（`zh-CN` / `en-US`）；数字的千分位两种语言一样；字节大小用 B / KB / MB。英文比中文长，被截断的文字悬停时显示全文。
- **速度**：只加载当前语言的字典（前端按语言分成两个按需加载的文件，后端两种语言都编进二进制）。冷启动（`main` 到窗口出现，6 次中位数，release 优化的 `relperf` 构建，三者交替跑）1.9.0 297.6 毫秒、1.10.0 中文 299.8 / 英文 296.4 毫秒；开发版 1.9.0 384.6 毫秒、1.10.0 中文 383.2 / 英文 401.3 毫秒（5 次）。
- **准确率**：⌘I 小测里 10 道题另有英文问题和英文说明（`AI_LANG=en`），本机 Claude Code（claude-opus-5-5，effort low）英文界面 10/10、同样 10 题中文界面 10/10，都是第一次就答对；英文界面下 AI 的说明和假设是英文。
- 用词和大小写见 [docs/i18n-glossary.md](i18n-glossary.md)：菜单和按钮 Title Case，说明 sentence case，和 macOS 原生应用一致。

## 怎么加一条界面文字

界面上给人看的文字（按钮、菜单、提示、toast、tooltip、placeholder、`aria-label`、`title`、后端的报错和提示）都放在字典里，代码里不写中文。

**前端**（`src/i18n/`）：

1. 在 `src/i18n/zh/<模块>.ts` 和 `src/i18n/en/<模块>.ts` 里各加一条，键名一样：驼峰，说这条文字是什么（`rowRange`、`deleteRowsConfirm`），不用 `text2`、`rows3` 这种编号。英文照 [docs/i18n-glossary.md](i18n-glossary.md) 用词：按钮 Title Case，句子 sentence case。
2. 参数写成 `{name}`，名字说明放的是什么（`{from}`、`{to}`，不用 `{p0}`），两边的参数要一样；英文的数量用 `{count, plural, one {# row} other {# rows}}`，中文直接 `{count} 行`。
3. 代码里 `tr("模块.键", { name })` 得到字符串；句子中间要放 React 元素（`<kbd>`、链接）时用 `trx`。例子（状态栏的行范围）：

   ```ts
   // src/i18n/zh/layout.ts
   rowRange: "第 {from}–{to} 行",
   // src/i18n/en/layout.ts
   rowRange: "Rows {from}–{to}",
   // src/components/layout/StatusBar.tsx
   tr("layout.rowRange", { from: formatCount(from + 1), to: formatCount(from + tab.result.rows.length) })
   ```
4. 不要拿翻译后的文字做判断（`startsWith(tr(…))`、`=== tr(…)`、在提示文字里找某个词）：后端返回结构化字段（种类、标志），前端按字段决定样式和行为，文字只用来显示。
5. 不要在模块顶层（import 时就执行的常量）调用 `tr`：那时字典还没加载，切换语言后也不会更新。放进函数或组件里。
6. 跑 `npx tsc --noEmit` 和 `npm test`。

**后端**（`src-tauri/src/i18n/`）：

1. 在 `src-tauri/src/i18n/msg/<模块>.rs` 的 `msgs!` 里加一行 `KEY: "中文", "English";`，键名用模块前缀加意思（`DRIVERS_NOT_VALID_HEX_PAIR`），参数同样写有意义的 `{name}`（不用 `{p0}`），例如 `DRIVERS_NOT_VALID_HEX_PAIR: "不是有效的十六进制：{pair}", "Not valid hex: {pair}";`。
2. 用 `tr!(KEY, name = value)` 得到 `String`（上面的例子：`tr!(DRIVERS_NOT_VALID_HEX_PAIR, pair = &hex[i..i + 2])`），没有参数时 `trs!(KEY)` 得到 `&'static str`。要字面的花括号时，有参数的条目写 `{{` / `}}`（`"不认识的字段 {{{other}}}"` 显示成 `不认识的字段 {when}`）；没有参数的条目不经过格式化，直接写 `{` / `}`。不要拿翻译过的文字当存储的键或拿来比较：要比较就两边都用 `trs!`，或者比代码；要保存的就存结构化数据，显示时再翻译（定时任务的危险操作就是这样）。
3. `tr!` 跟着当前语言：后台任务要用 `i18n::spawn` / `i18n::spawn_blocking` 起，才会带上发起者的语言（`tokio::spawn` 不带）。`src-tauri/clippy.toml` 禁止在 i18n 模块以外直接用 `tokio::spawn`、`tokio::task::spawn_blocking`、`std::thread::spawn`，真要用的地方加 `#[allow(clippy::disallowed_methods)]` 并写明原因。
4. 发给 AI agent 的文字（MCP 工具说明、错误、结果说明）不翻译：放进 `msg/agent_mcp.rs`，用 `tra!(KEY, …)` / `tras!(KEY)`，总是中文，和界面语言无关，也不受线程或任务切换影响；同时记下键和参数，活动面板按界面语言显示翻译后的文字，详情里能看到「发给 agent 的原文」。
5. 跑 `cargo test` 和 `cargo clippy --all-targets -- -D warnings`。

**检查**（任何一条不对，测试就失败）：

- 中英文字典的键一一对应（少一条 `tsc` 就报错；Rust 由 `msgs!` 宏保证），参数相同（`src/i18n/i18n.test.ts`、`src-tauri/src/i18n/tests.rs`），英文里没有中文。
- `src/` 里字典以外不能有中文字面量（注释和测试除外；写成 `\u4e2d` 这类转义的也算），例外写在 `src/i18n/allowlist.ts`，每条写明原因；`src-tauri/src/` 同样（`src-tauri/src/i18n/scan.rs`，例外表在同一个文件里，按文件写明数量和原因：主要是发给 agent 的文字和生成测试数据用的中文词库）。
- 不能在模块顶层调用 `tr`（`i18n.test.ts` 用 TypeScript 的语法树检查）。
- 英文界面的渲染检查（`src/i18n/render.en.test.tsx`）：主窗口（侧栏、标签栏、状态栏、空白页和快捷键列表）、连接对话框（选类型、常规、SSH、SSL）、设置的每一页、AI / AI agent 设置、agent 批准窗口、查询编辑器和结果（有结果、出错、空）、表格、ER 图、导入、导出、服务器状态、库的说明用英文画出来，文字和 `title`、`aria-label`、`placeholder`、`alt` 里都不能有中文，也不能有没找到的键。`RENDER_LANG=zh` 用中文画同样的视图，`RENDER_DUMP=文件` 把画出来的文字写进文件，改名前后各跑一次可以比对。
- `scripts/registered-fuzz.py`：随机拼出的 AI 工具配置文件上，「更新」除了那一个路径什么都没改（改 `agent/registered.rs` 后要跑，不需要数据库）。
- agent 的输出不随界面语言变：`scripts/agent-lang-diff.py` 在中文和英文界面下各跑一遍 agent 测试（PostgreSQL、MySQL、MongoDB、Redis、SQLite，含出错路径），比对发给 agent 的文字逐字相同。
- 后端每个 `tr!` / `tra!` / `trs!` / `tras!` 调用的参数名和条目里的占位符一一对应（`src-tauri/src/i18n/params_tests.rs` 扫描源码），中英文占位符相同；故意写成字面花括号又不想转义的条目在同一个文件的白名单里写明原因。

提到访达、钥匙串、Mac、Dock、`~/` 这些的，还要写 Windows 的说法，见 [docs/windows.md](windows.md#加一条文字)；忘了测试会失败。

## 检查与测试

```sh
npm run build                                   # TypeScript 类型检查 + 前端打包
npm test                                        # 前端单元测试（vitest）：语句切分、DELIMITER、光标所在语句；表格编辑（改动记录、撤销、值检查、TSV）；导入导出（默认文件名、按扩展名认格式、类型标签、字节大小）、输入的密码什么时候忘掉；表结构设计（删列连带删引用、主键、列顺序、比较、各方言能做什么）；执行计划（行数缩写、估算偏差、热度、树的折叠和 5000 个节点的速度、问题按节点分组、对比、图的布局不重叠）；ER 图（只显示键 / 表名、隐藏孤立的表、以某张表为中心的层数、推断的关系开关、方框尺寸、Mermaid 文本和标识符、布局不重叠且每次一样、300 张表的排版速度、schema 分框、连线端点、跨好几列的关系留通道、交叉数比按名字排少）；ER 图绕线（线不穿过任何方框、同一侧出去的线错开不重叠、并排的线分开、挨得很近的两张表直接连、拖动时只重走受影响的线且结果和整体重走一样不穿方框、100 张表 150 条关系整体绕线和每次拖动的用时）；虚拟关系（一对一 / 一对多、表或列不在了、建议去掉已有的和已忽略的、加进图里和隐藏孤立的表、拖线时的方向、Mermaid 虚线）；图表（1.3.0：列类型、自动选图和自动分组、聚合、时间分桶和刻度、带时区的时间和夏令时、前 N 个 + “其他”、LTTB 保留极值、10 万行的整理用时、收藏按语句匹配、表格的命令不挡住编辑器的命令）
cd src-tauri
cargo test                                      # 单元测试 + sample.sqlite 端到端测试
cargo clippy --all-targets -- -D warnings
cargo test -- --ignored keychain_roundtrip      # 可选：会读写登录钥匙串（服务名 dev.dbclient.desktop.test，测试项会自动删除）
```

前端测试默认在 node 里跑：把组件画成文字（`renderToStaticMarkup`）再比。要像鼠标那样点按钮、看两次渲染之间发生了什么的测试，用 happy-dom：文件名以 `.click.test.tsx` 结尾，第一行写 `// @vitest-environment happy-dom`，用 `src/test/clicks.tsx` 里的 `mount`、`click`（`detail` 是 1，双击的第二下传 2）、`keyClick`（`detail` 是 0，等于回车、空格）和 `fakeClock`、`wait`（假的钟，`performance.now()` 也是假的）。happy-dom 按下鼠标时不动焦点，`click` 里的按下照两种 WebView 的做法动它：默认是 WebView2（没被 `preventDefault` 的按下把焦点给按钮），`setBrowser("wkwebview")` 换成 WKWebView（按钮不拿焦点，原来有焦点的地方失去焦点）；看焦点的测试两种都跑。`release`、`releaseElsewhere` 是分开的松开（按下以后过一会儿松开、拖到别处松开）。只有这样的文件用它，别的测试照旧在 node 里跑。

Mac 上编 debug 版（`cargo test`、`cargo build`）时，链接可能打出一行 `ld: warning: … __eh_frame section too large …`。这只是链接器的警告：测试照常跑完，结果不受影响；release 版没有这行，安装包也不受影响。

GitHub 上跑 CI 的机器只有 3 核，算得慢，定时器也慢：SQLite 的“等 5 秒”是把每次要睡的时间加起来算的，那里每次都睡过头，实际超过 6.5 秒。所以测试里不要拿测试自己的钟去对程序里的等待（比如“过 6.5 秒放开文件”，程序那边可能还在等），改成等同一种事情：例如另开一个连接去等同一个文件，等的时间比程序的长一些（比如多 2.5 秒），它放弃的时候程序那边早已放弃了。本机可以放慢了跑，看出这类问题：`RUST_TEST_THREADS=3 taskpolicy -c utility cargo test --no-fail-fast`，再用 `taskpolicy -b` 代替 `taskpolicy -c utility` 跑一次更慢的。CI 的两个 `cargo test` 也带 `--no-fail-fast`：一个测试程序没过，后面的照样跑，一次看到全部没过的。

PostgreSQL / MySQL / Redis / MongoDB 集成测试只在设置了对应环境变量时运行，否则直接跳过（先按下一节启动测试库）：

```sh
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient cargo test --test postgres -- --nocapture
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test mysql -- --nocapture
TEST_MYSQL_URL='mysql://dbclient:dbclient@localhost:3306/dbclient?ssl=require' cargo test --test mysql   # 全程走 TLS

TEST_REDIS_URL=redis://localhost:6379/15 cargo test --test redis -- --nocapture
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test mongodb -- --nocapture

# MongoDB 文档编辑：各种 BSON 类型改值 / 换类型后读回来比较、只写改过的路径、冲突和强制覆盖、新增 / 复制 / 删除、
# 中途出错、历史、结果能不能编辑。库叫 dbclient_edit_<随机>，跑完（断言失败也一样）会删掉。
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test mongo_edit -- --nocapture

# 项目文件夹（1.11.0）：tests/fixtures/projects/ 下每种框架一个样例项目和难处理的写法（引号、注释、多行、${VAR}、
# 模板、符号链接指向项目外、超过 256 KB、没能识别的写法、中文路径），以及 2.7 万个文件的中型项目的扫描用时（总是跑）
cargo test --test project_scan -- --nocapture
# 泄露检查（必须）：.env 里放 STRIPE_SECRET_KEY=n111_canary_stripe、OPENAI_API_KEY=n111_canary_ai 和数据库密码，
# 扫描、添加、连接、查询、连接失败、AI 请求（本机假的 OpenAI 兼容服务）、MCP 调用之后，界面拿到的、错误、诊断、MCP 输出、
# AI 请求和数据目录里的每个文件都没有无关的密钥，数据库密码只在密码文件里。给了 TEST_PG_URL 才跑连接那部分
# （建登录角色 n111_app 和库 n111_shop，跑完删掉）
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient cargo test --test project_leak
# 扫描后添加的连接走 TLS、粘贴的各种连接串（URL、key=value、JDBC、SQLAlchemy、MySQL ssl-mode）真的连得上；
# TEST_TLS 时再测 sslmode=verify-full + sslrootcert 和用错的 CA 被拒绝
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test project_connect
# 事务模式 PgBouncer（docker-compose.yml 的 pgbouncer 服务）：6 个客户端并发，浏览、带参数查询（含类型推断不出时的重试）、
# 表格编辑、分页、结果形状、BEGIN / ROLLBACK、COPY 批量写入都正常；对照组（不按事务模式处理）确实会出错。表 n111_pool_<pid> 跑完删掉
TEST_PGBOUNCER_URL=postgres://dbclient:dbclient@localhost:6432/dbclient cargo test --test pgbouncer

# 安全网（1.12.0）：改之前备份的范围和大小（每种库）、完整类型的往返恢复、只有部分行的备份恢复时不删别的行、
# 恢复成新表、撤销、PostgreSQL 恢复后权限 / RLS / 触发器 / 被引用的外键 / 视图都在、MongoDB / Redis 快照和恢复（TTL）、
# Mongo 删集合和 Redis FLUSHDB 之前的备份、各入口（表格保存、设计表、侧栏清空 / 删除）、备份目录坏了时不执行、
# 外面的改动（中英文说法、自己的改动不误报）、导出成 .sql 能在新库里跑回来、经 PgBouncer 事务模式不留会话状态、
# 写备份时 kill -9 之后已有的备份都能读、半截文件被清掉。SQLite 总是跑；对象都叫 n112_<随机>…，跑完删掉；
# Redis 用 db 11（不空就跳过 FLUSHDB 那个测试）、12、13，只碰 n112: 开头的 key
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_PGBOUNCER_URL=postgres://dbclient:dbclient@localhost:6432/dbclient cargo test --test backup
# 安全网的全部测试：tests/ 里 backup 开头的每个文件（每一处修复都有回归测试，修了什么见 docs/backup.md）。MySQL 触发器、
# 换表中途退出这几条要 root 才能建触发器：没设 TEST_MYSQL_ROOT_URL 时它们在终端打出 “SKIPPED <测试名>: …” 然后返回，不算测过。
# 发布前必须全部变量都设上跑
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_PGBOUNCER_URL=postgres://dbclient:dbclient@localhost:6432/dbclient \
cargo test $(for f in tests/backup*.rs; do printf -- '--test %s ' "$(basename "$f" .rs)"; done) --test schedule --test transactions --test compat_1_11
# 数据库体检（1.13.0）：每一项会报和不该报的例子、低权限账号（都是「没查成」）、项目文件只报前端的 key、
# PgBouncer 事务模式、1200 张表、停止，以及体检前后行数、内容和各库写计数都不变；health_edge_cases 是体检
# 每一处修复的回归测试（对象叫 n113r_… 和 n113r2_…，有一条会临时建一个库 n113r2_capdb）。模拟 Supabase 的 PostgreSQL 是 docker-compose 的 supabase-pg（端口 5434）；
# 对象都叫 n113_…，跑完删掉；没设某个变量时那一段打印 SKIPPED。TEST_TLS=1 那段（客户端一侧的 TLS）要 SSH / TLS
# 测试环境的证书：TEST_SECRETS_DIR 指向它们，或先跑 scripts/gen-test-secrets.sh（见下面「SSH / TLS 测试环境」）
TEST_SUPA_PG_URL=postgres://dbclient:dbclient@localhost:5434/dbclient \
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_PGBOUNCER_URL=postgres://dbclient:dbclient@localhost:6432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_REDIS_ACLFILE_URL=redis://:dbclient@localhost:6393/0 \
TEST_TLS=1 cargo test --test health --test health_edge_cases -- --nocapture
# 问答（1.14.0）：自动运行 / 生产只给查询 / 写的问题不执行、绕过只读的写法和每个有副作用的函数、执行计划拦下大查询、
# 超时和停止后服务器上没有残留、按来源判断能不能发给 AI、追问不带结果、历史里没有结果值。SQLite 总是跑；对象都叫 n114_…，
# 跑完删掉；没设某个变量时那一段打印 SKIPPED。假的 OpenAI 兼容服务代替模型
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_PGBOUNCER_URL=postgres://dbclient:dbclient@localhost:6432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
cargo test --test qa -- --nocapture
# 问答的准确率小测（要用模型，默认不跑）：1.9.0 示例库的 20 题经问答的提问和执行路径，比结果集，打印 AI 用时和查询用时
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
AI_SOURCE=claude CLAUDE_BIN=$(command -v claude) cargo test --test ai_accuracy qa_accuracy_run -- --ignored --nocapture
# 新手界面（1.15.0）：外键名称（每张被引用表一条语句、值走参数、只读、敏感列不用、生产库默认关、锁住时放弃、
# 没权限静默、PgBouncer 不留会话状态）；五种库的真实报错（生成前端分类测试的夹具）；名字和显示规则不进 AI / agent 代码。
# SQLite 总是跑；对象都叫 n115_…，跑完删掉；没设某个变量时那一段打印 SKIPPED
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_PGBOUNCER_URL=postgres://dbclient:dbclient@localhost:6432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 \
cargo test --test novice_fk --test novice_plain --test novice_isolation -- --nocapture
# 1.17.0：在库里查找（tests/find.rs，每个整库查找都在自己建的 v117_find_… 库里，跑完删掉；见 docs/find.md 7）和
# MariaDB / MySQL 5.7 两步换表（tests/backup_swap_servers.rs：恢复、第二步失败改回、停在每一步以后 1.16.0 看到什么、
# 下次启动改回或做完、换表时别的会话在写）。MariaDB、MySQL 5.7、NO_BACKSLASH_ESCAPES 的 MySQL 用自己起的容器，例如
# docker run -d --name v117_mariadb -e MARIADB_ROOT_PASSWORD=… -p 127.0.0.1:33206:3306 mariadb:11
# docker run -d --name v117_mysql57 -e MYSQL_ROOT_PASSWORD=… -p 127.0.0.1:33257:3306 mysql:5.7（arm64 上加 --platform linux/amd64）
# docker run -d --name v117_mysql_nbe -e MYSQL_ROOT_PASSWORD=… -p 127.0.0.1:33384:3306 mysql:8.4 --sql-mode=ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION,NO_BACKSLASH_ESCAPES
# 都要 root（建库、锁表）；没设某个变量时那一段打印 SKIPPED
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_MARIADB_URL=mysql://root:…@127.0.0.1:33206/mysql \
TEST_MYSQL57_URL=mysql://root:…@127.0.0.1:33257/mysql \
TEST_MYSQL_NBE_URL=mysql://root:…@127.0.0.1:33384/mysql \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 \
cargo test --test find --test backup_swap_servers -- --nocapture
# 应用内更新（1.18.0）：核对签名、读更新信息、比版本号，下载中断 / 跳转 / 代理，Mac 上换 .app 的每一步，AI 工具跨过更新接着用，打包脚本的核对。签名工具的测试会真的开伪终端粘贴（假的）密钥，看屏幕、shell 和历史里都没有。
# 不联网：测试自己在 127.0.0.1 上开服务器，密钥是测试自己的
cargo test --lib -- update:: agent::relay agent::shim
(cd ../tools/update-signer && cargo test)
# 整个更新走一遍：编两个版本的测试包，从这台电脑上的服务器更新（怎么用见脚本开头；测试包和正式包分得开，scripts/check-build.sh 会拦）
#   sh ../scripts/update-test.sh prepare /tmp/ut && sh ../scripts/update-test.sh mac /tmp/ut 1.18.0 …
# 读旧版的数据：新版写出的数据文件，旧版必须还能读。下面三个用旧版的结构定义读问答、体检和备份的文件（总是跑）；
# 发布前还会用上一版自己的代码实际读写一次新版的数据目录，见 docs/release-steps.md 的「打包之前」
cargo test --test compat_1_13 --test compat_1_12 --test compat_1_11
# 1.17.0 退回 1.16.0（只在 Mac 上）：要一份 1.16.0 的 dmg（从 Releases 下载，路径写在参数里），脚本拷一份、只读挂载、
# 把 .app 拷出来，用临时 HOME，在 MariaDB / 5.7 换表的每一步停下后打开真的 1.16.0，核对原表还在、再开 1.17.0 表名和数据对；
# MySQL 8 一次，另有一个对照。每个情况约 70 秒（1.16.0 启动 60 秒后才清理）；要上面三个 root URL
sh ../scripts/downgrade-1.16.0.sh <1.16.0 的 dmg>

# 参数占位符（1.1.0；SQLite 总是跑）：文本 / 数字 / 布尔 / 日期时间 / NULL 都按绑定参数传（拼接注入的值查不到行）、
# 带参数的“加载更多”、历史里原语句和参数值分开存；危险语句确认用的行数估算（统计信息）。表叫 params_test_<随机>，跑完删掉。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test params -- --nocapture

# 事务（SQLite 总是跑；PostgreSQL / MySQL 要环境变量）：提交后另一个连接看得到、回滚后没了、
# PostgreSQL 出错后事务中止、自动提交模式下手写 BEGIN、断线后事务丢失、会话设置不开事务、历史记录
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test transactions -- --nocapture

# 表数据编辑（SQLite 总是跑，用的是 examples/sample.sqlite 在临时目录里的副本；PostgreSQL / MySQL 要环境变量）：
# 新增（默认值）、修改（NULL 和空字符串、DEFAULT、改键）、删除、复合键 / 唯一键、只读表、别的会话改过或删掉的行（整批回滚）、
# 数据库报错、BIGINT / DECIMAL / JSON / 中文 emoji、手动提交（提交、回滚、第二次保存失败）、历史。
# 建的表都叫 edit_test_<随机>…，跑完（断言失败也一样）会删掉。各方言生成的 SQL 另有单元测试（src/edit.rs）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test table_edit -- --nocapture

# 查询结果编辑（SQLite 总是跑，用 examples/sample.sqlite 在临时目录里的副本；PostgreSQL / MySQL 要环境变量）：
# 能不能改（单表、别名、表达式、聚合、视图、缺键、JOIN 两张表都能改 / 只有一张能改、自连接、UNION、无键表、SQLite rowid），
# 单表的新增 / 修改 / 删除、JOIN 两张表一起保存、别的会话先改了这一行（整批回滚）、手动提交后提交 / 回滚、表结构变了拒绝保存、
# BIGINT 最大值、高精度 DECIMAL、中文 emoji。建的表都叫 result_test_<随机>_…，跑完（断言失败也一样）会删掉。
# 判断规则另有单元测试（src/result_edit.rs），前端的键、重复行、保存分组有 vitest（src/lib/resultEdit.test.ts）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test result_edit -- --nocapture

# 导入导出（SQLite 总是跑，用临时目录里的数据库；PostgreSQL / MySQL / MongoDB 要环境变量）：每种导出格式再导入回来逐值比较
# （中文、emoji、引号换行制表符、文本 NULL 和 NULL、BIGINT 边界、30 位 DECIMAL、JSON、微秒时间戳、布尔）、转储载入新库后数据相同且
# 再转储得到同样的文件、追加 / 清空 / 按主键更新、跳过（错误文件）、全部回滚、停止（表不变、没写完的文件删掉）、按推断的类型新建表、
# GBK 编码的 CSV、SQL 文件出错时跳过 / 中止、DELIMITER；MongoDB 的 Relaxed / Canonical、JSON Lines、CSV、按 _id 更新、跳过、回滚。
# TEST_MYSQL_ROOT_URL（可选）再测整个库转储后载入新建的库；不给时只测按表转储，载入到测试用户的另一个库 TEST_MYSQL_OTHER_DB（默认 inventory）。
# 建的表、库、集合都叫 xfer_test_<随机>…，跑完（断言失败也一样）会删掉。Redis 的 key 导出导入在下面的 tests/redis_cluster.rs 里。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test transfer -- --nocapture

# 性能（默认忽略；release 编译，SQLite 总是跑，给了 TEST_PG_URL / TEST_MYSQL_URL 也测这两个）：
# 10 万 / 100 万行导出 CSV 和 Excel、导入 10 万行 CSV，打印用时、文件大小和内存峰值
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --release --test transfer perf -- --ignored --nocapture

# 表结构设计（SQLite 总是跑，用 examples/sample.sqlite 在临时目录里的副本，跑完检查原文件没变；PostgreSQL / MySQL 要环境变量）：
# 建表后逐项改（列、类型、默认值、自增、索引、外键、检查、注释、选项），每次保存后重新读回来、和预期一样、再比较是零条语句；
# 示例库里每张表读回来零条语句；PostgreSQL 数组 / serial / 枚举类型 / 排序规则 / 表达式和部分索引 / INCLUDE / gin、USING、CONCURRENTLY、
# 中途出错整体回滚；MySQL UNSIGNED / ENUM / 字符集 / ON UPDATE / FULLTEXT / 前缀索引 / AUTO_INCREMENT、调整列顺序、中途出错（已执行 / 失败 / 未执行）；
# SQLite 重建（带触发器、视图、外键、AUTOINCREMENT）、会弄坏视图的删列被拒绝并回滚；预检；侧栏的复制 / 清空 / 改名 / 删除；历史；
# 没改的列原样保留：SQLite 改一列触发重建，sqlite_master 里其余列的定义（数字 / 字符串 / 表达式默认值、主键写法）和值前后一致，
# PostgreSQL 不碰没改的列，MySQL 倒排全部列（MODIFY … AFTER 整列重写）后 SHOW CREATE TABLE 里每列一样。
# 建的表和类型都叫 design_test_<随机>…，跑完（断言失败也一样）会删掉。DDL 和差异另有单元测试（src/design/ddl.rs 等）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test design -- --nocapture

# 执行计划（SQLite 总是跑，用 examples/sample.sqlite 在临时目录里的副本；PostgreSQL / MySQL / MongoDB 要环境变量）：
# 3 万行的表按条件查是全表扫描、给出那一列的索引建议，建索引后计划用上索引、建议消失；UPDATE / DELETE 实际执行后数据不变，
# 在自己打开的事务里走保存点、事务和之前的改动还在；MySQL MyISAM 表上的写语句被拒绝；实际执行可以停止、到时间自己停；
# 生产连接上的写语句没有第二次确认被拒绝；历史标 EXPLAIN / ANALYZE。各格式的解析和问题判断另有单元测试（src/explain/，样本在 fixtures/）。
# 建的表都叫 explain_test_<随机>…，MongoDB 的库叫 dbclient_explain_<随机>，跑完（断言失败也一样）会删掉。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test explain -- --nocapture

# ER 图（SQLite 总是跑，用一个新文件和 examples/sample.sqlite 在临时目录里的副本，跑完检查原文件没变；PostgreSQL / MySQL 要环境变量）：
# 读回来的模型和建的一样：必须 / 可选的一对多、经唯一列和经主键的一对一、复合外键、自引用、ON DELETE / ON UPDATE、
# 按列名推断的关系、表和列的注释、跨 schema（PostgreSQL）/ 跨库（MySQL）的外键。关系、推断规则另有单元测试（src/er/）。
# 虚拟关系（三种库各一条）：在没有外键的几张表上确认全部建议、改备注、删一条、从磁盘重新读回，
# 再读一遍数据库，确认库里还是没有外键、建议还在（虚拟关系只存在临时的应用数据目录里）。存储的单元测试在 src/store/virtual_relations.rs。
# PostgreSQL 用两个 schema er_test_<随机> / er_test_<随机>_b，MySQL 用 er_test_<随机>_… 表，跑完（断言失败也一样）会删掉。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test er -- --nocapture
# 性能（默认忽略）：在单独的 schema 里建 300 张带外键的表，打印读模型的用时，跑完删掉
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient cargo test --release --test er er_perf -- --ignored --nocapture

# 结构对比和同步（SQLite 总是跑，用 examples/sample.sqlite 在临时目录里的副本，跑完检查原文件没变；PostgreSQL 要 TEST_PG_URL，
# MySQL 要 TEST_MYSQL_ROOT_URL，因为要建库）：同一个库和自己比、同样的 DDL 建两遍再比、用应用的“导出 SQL”转储再载入空库后比，都是没有差异；
# 目标上做了各种改动（列、类型、默认值、索引、改名、外键、检查、注释、视图、枚举、序列…）后同步，重新对比没有差异，改过的表数据还在；
# PostgreSQL 中途出错整体回滚；MySQL 中途出错列出已执行 / 失败 / 未执行。SD_SHOW=1 打印生成的脚本。
# PostgreSQL 用 schema sd_test_<随机>_…，MySQL 用库 sd_test_<随机>_…，跑完（断言失败也一样）会删掉。
# 规范化、各种差异、排序、风险、改名另有单元测试（src/schema_diff/）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient cargo test --test schema_diff -- --nocapture
# 性能（默认忽略；release 编译）：两份各 500 张表（带索引和外键）对比，打印读取和对比的用时，跑完删掉
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient cargo test --release --test schema_diff perf -- --ignored --nocapture
# 结构快照和 .sql 文件也在 tests/schema_diff.rs 里（*_snapshots_and_sql_files）：快照后和在线库对比没有差异、导出再导入不变、
# tests/fixtures/schema_snapshot_v1.json（第一版格式的样例）能读；应用的“导出 SQL”和 pg_dump / mysqldump 风格的文件在临时库里执行后
# 和原库对比没有差异；文件中途出错、取消之后临时库（dbclient_tmp_…）都已删掉；指向别的库 / schema 的语句和生产连接被拒绝；
# PostgreSQL 没有建库权限时改用临时 schema；MySQL 的普通账号（TEST_MYSQL_URL）建不了库时报错；用快照恢复后没有差异。
# 快照的存储、保留 20 份、索引重建、拒绝陌生或更新的格式另有单元测试（src/store/schema_snapshots.rs），语句改写在 src/schema_diff/sqlfile.rs。
# 上面 perf 那条也会打印 500 张表时存快照、快照对比、.sql 文件对比的用时。

# 数据对比和同步（SQLite 总是跑，也用 examples/sample.sqlite 在临时目录里的副本，跑完检查原文件没变；PostgreSQL 要 TEST_PG_URL，
# MySQL 要 TEST_MYSQL_ROOT_URL，因为要建库）：同一个库和自己比没有差异；同一批值换种写法（不同小数位、浮点、-0、换了时区的时间、
# JSON 键的顺序、大写 UUID、补空格的 char…）没有差异，NULL → ''、末尾空格、多一行、少一行准确找出；忽略列、WHERE、忽略末尾空格；
# 用应用的“导出 SQL”转储再载入空库后比，没有差异；目标上要插入、更新、删除（外键、自引用、两张表成环、identity / 自增、生成列、二进制）
# 同步后重新对比没有差异、新插入的行 id 接在后面、历史里一行摘要；中途取消、中途出错（目标的唯一键）都整体回滚并报出那一行的键；生产确认。
# PostgreSQL 用 schema dd_test_<随机>_…，MySQL 用库 dd_test_<随机>_…，跑完（断言失败也一样）会删掉。DD_SHOW=1 打印生成的脚本。
# 规范化、排序、合并、脚本顺序另有单元测试（src/data_diff/），前端的选择和计数有 vitest（src/lib/dataDiff.test.ts）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient cargo test --test data_diff -- --nocapture
# 性能（默认忽略；release 编译）：两份 100 万行的表（几百行不同）对比，打印用时和内存峰值，跑完删掉
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient cargo test --release --test data_diff perf -- --ignored --nocapture --test-threads=1

# 生成测试数据（1.4.0；SQLite 总是跑，用临时文件；其余要环境变量）：几张有关联的表一起生成（被引用的先、外键、联合主键、唯一列、
# CHECK、ENUM / PostgreSQL enum、长度、跳过自增和生成列）、同一个种子同样的行、预览是正式生成的前几行、停止时回滚或保留已提交的批次、
# 被拒绝的行（停止 / 跳过）、唯一值不够时报错、生产连接被后端拒绝；MongoDB 推断模板、嵌套和数组、失败时删掉插入的文档；
# Redis 六种类型、TTL、集群按槽位分布。PostgreSQL 用 schema dg_test_<随机>，MySQL 用表 dg_test_<随机>_…，
# MongoDB 用库 dbclient_datagen_<随机>，Redis 用 key dbclient-test:<随机>:…，跑完（断言失败也一样）都删掉。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_REDIS_CLUSTER=redis://:dbclient@127.0.0.1:7001 cargo test --test datagen -- --nocapture
# 性能（默认忽略；release 编译，每个单独跑）：100 万行进 10 列、带唯一索引和外键的表（SQLite 总是跑），MongoDB 10 万个文档、
# Redis 10 万个 key，打印用时和峰值内存（RSS）；行数可以用 DATAGEN_PERF_ROWS 改
TEST_PG_URL=… TEST_MYSQL_URL=… TEST_MONGO_URL=… TEST_REDIS_URL=… TEST_REDIS_CLUSTER=… \
cargo test --release --test datagen perf -- --ignored --nocapture --test-threads=1

# 用户和权限（1.5.0；要环境变量，没给的那种库跳过）：每种库建用户（和角色）、授权、改密码、撤销、删除，中间真的用新用户登录，
# 看权限生效、旧密码不能用；当前账号权限不够时的提示；密码不进语句文本、历史和错误信息。PostgreSQL 建角色 ut_<随机>_… 和库
# ut_<随机>_db，MySQL 用 root 建库 ut_<随机> 和账号（TEST_MYSQL_URL 只用来看权限不够的提示），MongoDB 用库 dbclient_users_<随机>，
# Redis 单机 / 集群（每个节点都有）/ 哨兵（主节点和每个副本都有：ACL 不随复制同步；一个副本连不上时如实报出来；没有 aclfile 时
# ACL SAVE 在每个节点上都说清楚）/ 带 aclfile 的服务（ACL SAVE 真的写进文件）建 ACL 用户 ut_<随机>。1.6.1 起还有改名：PostgreSQL
# ALTER ROLE … RENAME TO、MySQL RENAME USER（名字和主机都改），新名字能登录、权限还在；PostgreSQL 整个 schema 的函数 / 存储过程
# 合成 ALL FUNCTIONS / ALL PROCEDURES IN SCHEMA 后授权和撤销。
# 跑完（断言失败也一样）全部删掉。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_REDIS_CLUSTER=redis://:dbclient@127.0.0.1:7001 \
TEST_REDIS_SENTINEL='redis-sentinel://:sentinelpw@127.0.0.1:26379,127.0.0.1:26380,127.0.0.1:26381/dbclient-master?password=dbclient' \
TEST_REDIS_ACLFILE_URL=redis://:dbclient@127.0.0.1:6393 cargo test --test users -- --nocapture
# 性能（默认忽略；release）：PostgreSQL 和 MySQL 各建 500 个用户 / 角色、5000 张表，打印用户列表、矩阵、实际权限的用时，跑完删掉
TEST_PG_URL=… TEST_MYSQL_ROOT_URL=… cargo test --release --test users -- --ignored --nocapture perf

# AI agent（1.7.0）：每种库从头到尾走一遍，真的启动 `db-client --mcp`（测试里的 rmcp 客户端），经 Unix socket 连到测试里的应用
# 服务：总开关关着时的提示、socket 和目录的权限、各级别看到的工具和被拒绝的调用、只读规则（每种库 10 条以上绕过的尝试，
# 跑完检查数据没变）、敏感列（SELECT *、别名、视图、子查询、计算列）、上限和截断、写入审批（批准 / 改后批准 / 拒绝 / 超时、
# 试运行的影响行数、一个连接只有一个待批准）、一键创建只读账号后真的用它连、暂停、调用记录。PostgreSQL 用 schema agt_<随机>，
# MySQL 用表 agt_<随机>_…，MongoDB 用库 dbclient_agt_<随机>，Redis 用 key agt:<随机>:…，建的账号都叫 agt_<随机>…，SQLite 用临时文件；
# 数据目录是 /tmp 下的临时目录（socket 路径不能太长）。跑完（断言失败也一样）全部删掉。也打印 list_tables 的往返用时。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 cargo test --test agent -- --nocapture
# 另有三组回归测试，每一条是一种曾经能绕过保护的写法，断言它们现在被拦下。第一组：嵌套 SQL、视图里的函数、自建函数、
# 试跑写入 MyISAM / 触发器 / 存储函数、敏感列的各种绕法和 WHERE 推断、口令哈希、先申请写再改生产、SQLite / PostgreSQL 超时后
# 马上再查和暂停、Redis 上限、降速和状态事件节流。PostgreSQL 用 schema rv_<随机>，MySQL 用表 rv_<随机>_…（触发器和函数用 root 建），
# MongoDB 用库 rv_<随机>，Redis 用 key rv<随机>:…，跑完删掉。
# 第二组（也包括以前误拦的写法）：别名 / 列别名列表 / HAVING 别名 / SQLite WHERE 别名推断敏感列，
# 连接自己的账号和专用账号各测一遍，专用账号直接在 agent 的读连接上验证数据库拒绝（42501 / 1142 / 1143），SQLite 直接用
# authorizer 连接验证读到的是 NULL；PostgreSQL 的运算符、类型转换、域约束（只读检查，受害会话存活）和 CHECK、域、级联子表
# 触发器（不试跑，序列号不变）；count(*)、窗口函数、EXPLAIN、UNION 按位置、MySQL processlist；专用账号的列级授权和同步；
# 75 个并发调用逐个放行。PostgreSQL 建临时库 rv2_<随机> 和角色 rv2_<随机>_ro，MySQL 建临时库 rv2_<随机> 和用户 rv2_<随机>_ro
# （用 root），跑完删掉。
# 第三组：PostgreSQL 多级分区和继承子表、生成列（包括生成列的统计）、删掉
# 重建的表和新分区在同步之前读不到、schema 新出现敏感列时撤掉默认权限、needs_sync 状态、pg_stat_activity.query；MySQL 生成列、
# 调用 DEFINER 函数的视图不授权（id 不再被当成敏感名）、直方图作为可选语句（勾选后删掉、专用账号读不到样本值）；SQLite 的
# VIRTUAL / STORED 生成列、外部内容 / 自存内容的 fts5 和 fts4、影子表和 MATCH、INDEXED BY。专用账号在 agent 的读连接上验证
# 数据库拒绝，SQLite 用 authorizer 连接验证读到 NULL 或直接报错。临时库、角色和用户同第二组，跑完删掉。
# 2.0.0 加的部分各要几种服务器，变量和怎么用 Docker 起见「测试库（Docker）」的「只有 Docker 时怎么跑」，没设的那一段打印 SKIPPED：
# AI 工具读 MariaDB（10.11 到 13.x 读、更早的不读、递归查询的“结果不全”、FederatedX 等引擎、批准窗口按计划估算），
# 认得的 MySQL 和只读核对（MySQL 5.7、8.0、8.4、9.x，MariaDB 各版本），标记按语句读到的库算、专用账号从别处拿到的权限
# （这两组会临时改整台服务器的授权，比如匿名用户，所以要自己的服务器），别的会话的语句和 PostgreSQL 放着口令的设置，
# PostgreSQL 外部表（postgres_fdw，要自己的超级用户），MongoDB 的视图（4.4、7、8）、管道的阶段名单（7、8）、没有列集合权限的账号、
# Atlas 搜索，Redis 模块（Redis 8 和 Redis Stack）和标错只读的模块。
# 没有测：“另一个 uid 的进程连 socket 被拒绝”——要用 sudo 换用户才能做到，测试里只检查了目录 0700、socket 0600 和同一 uid 能连。
# 规则本身（语句检查、敏感列、工具可见性、审批、账号语句、添加到 Claude Code 用假的 claude 脚本）在 `cargo test --lib agent` 里。
# 真的 Claude Code（默认忽略，会调用模型三次）：读结构和数据（邮箱、手机号回来是 [已隐藏]）、申请一次写入并批准、在生产连接上删数据被拒绝。
# 在临时目录里运行 claude -p --mcp-config <临时文件> --strict-mcp-config --no-session-persistence --setting-sources project，
# 不改 ~/.claude.json 的 MCP 配置和 ~/.claude/ 下的设置；只连 TEST_PG_URL 的测试库，schema agt_cc_<随机> 跑完删掉。
CLAUDE_E2E_BIN=$(command -v claude) TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
  cargo test --test agent claude_code_e2e -- --ignored --nocapture

# 库的说明（1.8.0）：SQLite 总是跑（临时文件）；PostgreSQL / MySQL / MongoDB / Redis 要环境变量。收集事实（行数估计、空值比例、
# 不同值、常见值、范围、状态码判断；敏感列和由它算出的生成列不出现在 SELECT 里，事实文件里也没有它的值；生产连接要先确认），
# 说明的读写、Markdown 导出再导入（冲突逐项选、来回一遍完全一样），PostgreSQL / MySQL 写回注释（预览、执行、读回来一致、
# MySQL 列定义不变、再预览是零条、生产库要输入库名）和从注释导入（只填空着的）；真的启动 `db-client --mcp` 调 get_notes、
# get_glossary、propose_notes 和带说明的 describe_table / search_schema（敏感值不出现、只看结构时没有常见值），提的建议不会
# 自己生效，接受（含改了再接受）、拒绝后 agent 读到的说明对得上，调用记录里有 propose_notes。另有 5000 张表的「库的说明」
# 用时（release 下要求 < 200 ms）。每一处修过的绕过都有一条回归测试：FTS 影子表不给值、
# MySQL 写回逐列核对 SHOW CREATE TABLE 且不静默重建、敏感列不写值含义、建议数量上限、并发写不丢、收集中途加的标记、
# 只取消当前范围的标记、大列只读前 101 个字符、生产库收集要令牌、导出默认不带敏感列的值含义、事实按库分文件。建的对象都叫 n18_<随机>…，数据目录是 /tmp 下的临时目录，跑完（断言失败也一样）删掉。
# 存储、Markdown、合并、状态码判断、敏感列不读这些另有单元测试（`cargo test --lib notes`），前端的有 vitest（src/lib/notes.test.ts）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 cargo test --test notes -- --nocapture
cargo test --release --test notes overview_with_5000_tables -- --nocapture
# 真的 Claude Code（默认忽略，调用模型一次）：在 SQLite 临时库上读说明、看 orders 表，再用 propose_notes 一次提表说明、
# status 的值含义和一个术语；检查说明在接受之前没变、接受之后对得上、调用记录里有 propose_notes、敏感列的值没出现。
# 和 1.7.0 一样在临时目录里运行，--strict-mcp-config --no-session-persistence --setting-sources project。
CLAUDE_E2E_BIN=$(command -v claude) cargo test --test notes claude_code_proposes_notes -- --ignored --nocapture

# AI 写查询（1.9.0）：用本机的假 HTTP 服务（OpenAI 兼容格式）代替 AI，不连任何外部服务、不用真的 key。
# SQLite 总是跑（examples/sample.sqlite 拷到临时目录）；PostgreSQL / MySQL / MongoDB 要环境变量。检查发出去的内容：
# 有表、列、说明、术语，没有主机、端口、用户名、密码、文件路径，敏感列和由它算出的生成列的样本、说明里的值含义都没有，
# 「不发」「只用本机或局域网模型」「生产连接不能发样本」被拒绝；AI 写的语句执行出来和标准答案一样；出错了帮我改；AI 补说明进待确认的建议
# （没有敏感列的值含义、不存在的列被去掉）；请求记录里有这一次而且没有 key；MySQL 读到 sql_mode；MongoDB 的字段路径和打码的样本；
# Redis 返回“还不支持”。修过的绕过各有一条回归测试：PostgreSQL 生产连接上类型转换错误和唯一约束错误里的值不发出去、
# 请求记录里也没有；Schema 级别下生成列副本的值含义不发；编辑器注释和字符串里连接串的用户名密码不发；视图进上下文；表注释包在 <db_comment> 里；
# key 不经 http 发给非本机地址（一个字节都不发）；预览之后发送的就是预览那一份，请求记录存的是它；MongoDB 名字像密码的字段不进样本。
# 多语句的执行计划一条也不执行在 tests/explain.rs（PostgreSQL / MySQL 测试库和生产库、SQLite）：三种写法
# （`'a\'; DELETE …; -- '`、`"a\"; DELETE …; -- "`、`/*! DELETE … */`），在默认、NO_BACKSLASH_ESCAPES、ANSI_QUOTES、两个都开的
# MySQL 会话和 standard_conforming_strings 开 / 关的 PostgreSQL 会话里，切分器那一层拒绝，跳过切分器直接交给服务器也只执行一条，表的行数不变。
# 视图引用带敏感列的表（包括视图的视图）时不发样本：tests/ai.rs 的 *_views_over_sensitive_columns_send_no_samples（SQLite / PostgreSQL / MySQL）。
# PL/pgSQL 的 RAISE 带着 CONTEXT，整条消息不发：tests/explain.rs 的 postgres_raise_errors_are_hidden_for_ai。
# SQLite 表名带空格、连字符、各种引号时视图照样认出来（sqlite_views_over_quoted_table_names_send_no_samples）；
# PostgreSQL 视图用 query_to_xml 读敏感表时不发样本（postgres_views_running_sql_text_send_no_samples）。
# 建的对象都叫 n19_<随机>…，数据目录是临时目录，跑完（断言失败也一样）删掉。
# 上下文、提示、回答解析、HTTP / SSE（重试、中途换模型、去掉可选字段后记录的请求）、请求记录、设置另有单元测试（`cargo test --lib ai::`），
# 核对规则有 vitest（src/lib/sqlLint.test.ts、50 条普通查询的误报 src/lib/sqlLint.samples.test.ts，LINT_REPORT=1 打印每一条；
# 另外单独写的 66 条用例 src/lib/sqlLint.variants.test.ts）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test ai -- --nocapture
# 准确率小测：30 个问题（tests/fixtures/ai_accuracy.json），比结果集不比 SQL。不带 AI 的两条总是跑（比较规则、标准答案还对）；
# 真的问 AI 的默认忽略：AI_SOURCE=claude 用本机 Claude Code（在空的临时目录里、--strict-mcp-config --no-session-persistence
# --setting-sources project），或 AI_SOURCE=openai + AI_OPENAI_URL + AI_MODEL。AI_IDS=pg01,lt05 只跑这几道，AI_REPORT=文件 存详细结果。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
AI_SOURCE=claude CLAUDE_BIN=$(command -v claude) cargo test --test ai_accuracy accuracy_run -- --ignored --nocapture

# 定时任务（1.6.0）：时间计算、cron 解析、夏令时、错过次数这些在 `cargo test --lib schedule` 里，用假时钟，不真的等。
# 下面每种任务各跑一次（和应用同一套代码，只用保存的密码）：SQLite 总是跑（examples/sample.sqlite 拷到临时目录，原文件
# 检查没变）；PostgreSQL / MySQL / MongoDB / Redis 要环境变量。保留策略的测试先在输出文件夹里放别的文件（不相关的名字、
# 像模板但不是这个任务写的、子文件夹、链接），检查它们一个字节都没变。表叫 sched_test_<随机>，MongoDB 的库叫
# dbclient_sched_<随机>，Redis 的 key 是 dbclient-test:<随机>:…，跑完（断言失败也一样）删掉。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_REDIS_URL=redis://localhost:6379/15 cargo test --test schedule -- --nocapture
# 磁盘满（默认忽略；macOS）：用 hdiutil 建一个 24 MiB 的内存盘，导出写满它，检查运行失败、写明原因、不留文件，最后卸掉
cargo test --test schedule -- --ignored disk_full

# 图表（1.3.0；SQLite 总是跑，用临时目录里的新文件；PostgreSQL / MySQL / MongoDB 要环境变量）：真的执行查询，检查日期、时间、
# 带时区的时间戳和各种数字都是图表认得的写法、列的类型对，结果写到 target/chart-fixtures/，npm test 里的
# src/lib/chart/realResults.test.ts 再用它们画图（自动选图、聚合、分桶）；没有这些文件时那几条跳过。
# 表叫 chart_test_<随机>，MongoDB 的库叫 dbclient_chart_<随机>，跑完（断言失败也一样）会删掉。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test chart_values -- --nocapture

# 连接的导出和导入（SQLite 总是跑，用 examples/sample.sqlite 在临时目录里的副本；其余要环境变量，SSH 要下一节的 SSH 测试环境）：
# 每个连接都带密码（Redis 是临时建的 ACL 用户 dbclient_xfer_<随机>，跑完删掉；SSH 有隧道密码、私钥口令、跳板机密码），
# 加密导出、换一台“机器”（两个临时目录）导入，再用导入的连接真的连上去；打印导出用时。不读写你自己的配置。
# SQLite 连接带一条 ER 图虚拟关系，选“包含虚拟关系”导出后在另一台“机器”上读回来。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
TEST_SSH=localhost:2223 TEST_SSH_JUMP=localhost:2222 cargo test --test conn_transfer -- --nocapture

# 服务器状态（SQLite 总是跑，用 examples/sample.sqlite 在临时目录里的副本，跑完检查原文件没变；其余要环境变量）：
# pg_sleep / SLEEP / 慢 $where 出现在列表里、运行时间对，取消（pg_cancel_backend / KILL QUERY / killOp）后真的停了；
# 两个会话改同一行，等的那个显示被谁阻塞，结束持锁的之后它就过去了；本应用的元数据连接和标签页会话标出来，结束元数据连接被拒绝；
# Redis 阻塞中的客户端 CLIENT KILL；SQLite 空闲页、完整性检查、ANALYZE、VACUUM；没权限的账号看到写明缺什么权限的提示、
# 结束别人的会话失败时也一样。PostgreSQL 建登录角色 status_test_<随机>，MongoDB 建用户和库 dbclient_status_<随机>，
# Redis 建 ACL 用户，跑完（断言失败也一样）会删掉。MySQL 的锁链和全部线程要 TEST_MYSQL_ROOT_URL。
# 各库结果的解析另有单元测试（src/server_status/），前端的锁链、速率、筛选排序有 vitest（src/lib/serverStatus.test.ts）。
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test server_status -- --nocapture

# Redis 集群和哨兵（docker compose 里的 redis-cluster、redis-sentinel）：连上集群发现 6 个节点、合并每个主节点的 SCAN；
# 把一个槽位真的从一个主节点迁到另一个，迁移中途读写跟随 ASK、迁完跟随 MOVED，最后迁回去；跨槽命令的提示；
# 哨兵找到主节点；SENTINEL FAILOVER 之后命令自动连到新主节点、收到一次切换通知；导出再导入（JSON Lines 和 DUMP 两种，
# 五种类型加 stream 和消费者组、二进制的值和 key、大 list / hash、TTL）在单机（TEST_REDIS_URL）、集群、哨兵上值和 TTL 都一样。
# 改动只发一次（1.18.0）：断线、闲着被断开、迁移槽位、主从切换、途中叫停，每条改动都只做一次（`cluster_changes_*`）。
# 只碰 dbclient-test:<随机> 开头的 key，跑完（断言失败也一样）删掉；各测试串行，因为故障切换会影响别的测试。
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_REDIS_CLUSTER=redis://:dbclient@127.0.0.1:7001 \
TEST_REDIS_SENTINEL='redis-sentinel://:sentinelpw@127.0.0.1:26379,127.0.0.1:26380,127.0.0.1:26381/dbclient-master?password=dbclient' \
cargo test --test redis_cluster -- --nocapture
# 性能（默认忽略；release 编译，给了 TEST_REDIS_URL / TEST_REDIS_CLUSTER 就测）：从文件导入 10 万个 key（9 万 string、1 万个 10 字段的 hash），
# 再按 JSON Lines 和 DUMP 各导出一次、用 DUMP 覆盖导入一次，打印用时和文件大小，跑完删掉
TEST_REDIS_URL=redis://localhost:6379/15 TEST_REDIS_CLUSTER=redis://:dbclient@127.0.0.1:7001 \
cargo test --release --test redis_cluster redis_transfer_perf -- --ignored --nocapture

# 一次全跑
TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient \
TEST_REDIS_URL=redis://localhost:6379/15 \
TEST_REDIS_CLUSTER=redis://:dbclient@127.0.0.1:7001 \
TEST_REDIS_SENTINEL='redis-sentinel://:sentinelpw@127.0.0.1:26379,127.0.0.1:26380,127.0.0.1:26381/dbclient-master?password=dbclient' \
TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test
```

SSH 隧道 / TLS 集成测试（`tests/ssh_tls.rs`）需要下一节的 [SSH / TLS 测试环境](#ssh--tls-测试环境)。密钥和证书不在仓库里：第一次先跑 `scripts/gen-test-secrets.sh`，或用 `TEST_SECRETS_DIR` 指向已经生成好的那份，否则这些测试会报「missing: run scripts/gen-test-secrets.sh」：

```sh
TEST_SSH=localhost:2223 TEST_SSH_JUMP=localhost:2222 TEST_TLS=1 cargo test --test ssh_tls
# 隧道断开后自动重连（会断掉 ssh-internal 上的 SSH 会话，单独跑）
TEST_SSH=localhost:2223 cargo test --test ssh_tls -- --ignored
```

- `TEST_SSH`：数据库前面的 SSH 服务器（`ssh-internal`）。经它按服务名访问数据库，数据库看到的客户端地址是 10.213.77.10，测试会检查这一点，所以不经隧道过不了。
- `TEST_SSH_JUMP`：跳板机（`ssh-bastion`），只能到达 `ssh-internal`。
- `TEST_TLS`：直连各库的 TLS / mTLS。

`TEST_REDIS_ACLFILE_URL`（1.5.0）是带 ACL 文件的 Redis（docker compose 里的 `redis-aclfile`，`redis://:dbclient@127.0.0.1:6393`），只给用户和权限的 ACL SAVE 测试用。`TEST_REDIS_CLUSTER` 是任一集群节点的 `redis://[用户名]:密码@主机:端口`；`TEST_REDIS_SENTINEL` 是 `redis-sentinel://[:哨兵密码]@哨兵1,哨兵2,…/主节点名字?password=数据节点密码`（可选 `&user=`）。`TEST_REDIS_CLUSTER_OWN`（1.18.0）和 `TEST_REDIS_CLUSTER` 一样写，要是一个没有别人用的集群：有一个测试会清空它（`FLUSHDB`）。`TEST_REDIS_MODULES_URL`（1.18.0）是带搜索、JSON 和时间序列模块的 Redis，可以写几个，用逗号隔开：Redis 8（`docker run -d -p 127.0.0.1:63328:6379 redis:8`）和 Redis Stack（`docker run -d -p 127.0.0.1:63338:6379 redis/redis-stack-server`）给模块命令写的标记不一样，最好两个都试；`tests/agent.rs` 的 `module_commands_keep_sensitive_keys_and_the_server` 用它，会建 `v118_…` 的 key 和索引，跑完删掉，还会试着改服务器的 `FT.CONFIG`（应该被拒绝），所以要用没有别人用的。没给时这些测试直接跳过。

集群和哨兵经 SSH 隧道（1.2.0 起有集成测试）：`docker-compose.ssh-tls.yml` 另起两份只在 `dbnet` 上的副本，节点报告的是 `dbnet` 里的地址，只有 `ssh-internal` 能连到（Mac 连不到，所以不经隧道过不了）：

- `redis-cluster-ssh`：10.213.77.21:7001–7006，3 主 3 从，密码 `dbclient`。
- `redis-sentinel-ssh`：10.213.77.22，数据节点 6390 / 6391（密码 `dbclient`），哨兵 26379–26381（密码 `sentinelpw`），主节点名字 `dbclient-master`。

两份都用同一个启动脚本（`docker/redis-cluster/start.sh`、`docker/redis-sentinel/start.sh`），只是环境变量 `ANNOUNCE_IP` 不同；原来那两份（报告 `127.0.0.1`、端口映射到 Mac）不变。用 `TEST_SSH` 开启：`tests/ssh_tls.rs` 的 `redis_cluster_through_tunnel`（测试连接每一步都过、发现 6 个节点、200 个 key 分到 3 个主节点、每个主节点看到的客户端地址都是 10.213.77.10、迁移槽位时经隧道跟随 ASK 和 MOVED，跑完把槽位迁回去）和 `redis_sentinel_through_tunnel`（经隧道找到主节点、哨兵节点列表、经隧道让哨兵 `SENTINEL FAILOVER` 后连接自己切到新主节点、数据还在）。key 都在 `dbclient-ssh:<随机>:` 下，跑完删掉。
- `TEST_SECRETS_DIR`：生成的密钥和证书所在目录，默认 `docker/secrets`。

覆盖：四种数据库经隧道（ed25519 / RSA PEM / ECDSA OpenSSH 和 PEM 私钥、密码、ssh-agent）、一跳跳板机、带口令的私钥、未知主机确认后记住、主机密钥不一致被拒绝、每一步失败的提示、verify-full / VERIFY_IDENTITY 成功、CA 不对失败、主机名不匹配失败、PostgreSQL / MySQL mTLS、MongoDB / Redis TLS、隧道 + TLS（主机名按数据库主机校验）。测试只用生成的测试密钥，不读 `~/.ssh` 里的任何东西（`DB_CLIENT_SSH_CONFIG` 指向不存在的文件，known_hosts 用生成的那份）；临时文件、隧道、测试用 ssh-agent、测试数据跑完都会清掉。

`DB_CLIENT_SSH_CONFIG=<文件>` 让应用读另一个 ssh config 代替 `~/.ssh/config`（测试和截图用）。


## 测试库（Docker）

`docker-compose.yml` 里有 PostgreSQL、MySQL、MongoDB、Redis，只用于集成测试和手动试用，应用本身运行不需要 Docker。要先装好 Docker（Docker Desktop、[OrbStack](https://orbstack.dev) 都行）。在 Mac 上用 OrbStack 的话：

```sh
brew install --cask orbstack
open -a OrbStack        # 第一次启动完成初始化，之后就能用 docker 命令
```

在仓库根目录：

```sh
docker compose up -d                 # 启动四个库、Redis 集群和哨兵，外加一次性的 Redis 示例数据加载（第一次会拉镜像）
docker compose up -d postgres mysql  # 只启动其中几个
docker compose up -d redis-cluster redis-sentinel   # 只启动 Redis 集群和哨兵
docker compose up -d redis-aclfile  # 带 ACL 文件的 Redis（1.5.0 用户和权限的 ACL SAVE 测试）
docker compose ps                    # STATUS 显示 (healthy) 就可以连了
docker compose stop                  # 停止，保留数据
docker compose down -v               # 停止并删除数据；下次 up 会重新灌示例数据
```

| 服务 | 镜像 | 地址 | 账号 / 密码 | 示例数据 |
| --- | --- | --- | --- | --- |
| PostgreSQL | `postgres:17-alpine` | `localhost:5432` | `dbclient` / `dbclient`，库 `dbclient` | `examples/postgres/01-sample.sql`：schema `public`（customers、products、orders、order_items、type_samples、视图 v_order_summary）和 `analytics`（events、物化视图 mv_daily_revenue） |
| MySQL | `mysql:8.4` | `localhost:3306` | `dbclient` / `dbclient`（root 密码也是 `dbclient`） | `examples/mysql/01-sample.sql`：库 `dbclient`（同上几张表 + 视图 + 返回 3 个结果集的存储过程 `customer_report`）和库 `inventory` |
| MongoDB | `mongo:8` | `localhost:27017` | `dbclient` / `dbclient`（认证库 `admin`） | `examples/mongodb/01-sample.js`：库 `shop`（customers 2000、products 300、orders 5000、各种 BSON 类型的 type_samples、视图 order_summary）和库 `analytics`（events 1500，Int64 用户 id 超过 2^53） |
| Redis 集群 | `redis:7-alpine` | `127.0.0.1:7001`–`7006` | 密码 `dbclient` | 空的。3 主 3 从（`docker/redis-cluster/start.sh`，一个容器里 6 个进程），每个节点报告 `127.0.0.1:自己的端口`，端口一比一映射到本机，所以 `CLUSTER SLOTS` 和 MOVED 里的地址在 Mac 上直接能连 |
| Redis 哨兵 | `redis:7-alpine` | 数据节点 `127.0.0.1:6390`（主）/ `6391`（从），哨兵 `26379`–`26381` | 数据节点 `dbclient`，哨兵 `sentinelpw`，主节点名字 `dbclient-master` | 空的。1 主 1 从 3 哨兵（`docker/redis-sentinel/start.sh`），都报告 `127.0.0.1`；故障切换测试之后主从会对调，这是正常的 |
| Redis | `redis:7-alpine` | `localhost:6379` | 无密码 | `examples/redis/seed.sh`（服务 `redis-seed` 在 Redis 就绪后跑一次）：db0 有所有值类型、最多六层的 `:` 分组、1 万个字段的 hash、2 万项的 list、二进制值、带 TTL 的 key、中文 key；db1、db2 各几个 key，db3–db15 为空（安全网的测试用 db11–13，见「检查与测试」） |
| Redis（ACL 文件） | `redis:7-alpine` | `127.0.0.1:6393` | `default` / `dbclient`（写在 ACL 文件里：`requirepass` 和 `aclfile` 不能一起用） | 空的。用 `--aclfile` 启动，给用户和权限的 ACL SAVE 测试用（1.5.0）；文件在容器的 `/tmp`，重启后回到初始状态 |
| PostgreSQL（模拟 Supabase） | `postgres:17-alpine` | `localhost:5434` | `dbclient` / `dbclient`，库 `dbclient` | `docker/supabase-pg/init.sql`：角色 `anon`、`authenticated`、`service_role`、`authenticator`，`auth` schema、`auth.users`、`auth.uid()`，`pgrst.db_schemas = 'public, api'`；表由体检测试自己建（1.13.0，`TEST_SUPA_PG_URL`）；`docker compose up -d supabase-pg` |
| PgBouncer（事务模式） | `alpine:3.20` + pgbouncer | `127.0.0.1:6432` | `dbclient` / `dbclient`，库 `dbclient`（连到上面的 PostgreSQL）、`postgres` | 没有自己的数据。`pool_mode = transaction`、`max_prepared_statements = 0`（`docker/pgbouncer/start.sh`），模拟 Supabase 6543 / Neon `-pooler` 这类事务模式连接池（1.11.0）；`docker compose up -d pgbouncer` |

示例 SQL / JS 挂载在容器的 `/docker-entrypoint-initdb.d`，只在数据卷为空的第一次启动时执行；Redis 的示例数据由 `redis-seed` 加载，看到标记 key `sample:loaded` 就跳过（不会覆盖你改过的数据）。想重来就 `docker compose down -v && docker compose up -d`。Redis 集成测试用连接串里的库（下面的命令用 db15），只碰 `dbclient-test:<随机>:` 开头的 key；MongoDB 集成测试用随机命名的库；跑完都会清掉。端口只绑定 127.0.0.1，账号是一次性的测试值。

### 只有 Docker 时怎么跑

只要装了 Docker，就能跑数据库的集成测试，不用别的服务。每个变量都可以不设：没设时，用到它的测试打印 `SKIPPED <测试名>: …` 后返回，不算失败，也不算测过。SQLite 的测试总是跑。

**第一步：上表的库，覆盖大部分测试。** 在仓库根目录：

```sh
docker compose up -d                                         # PostgreSQL、MySQL、MongoDB、Redis、Redis 集群和哨兵
docker compose up -d pgbouncer supabase-pg redis-aclfile     # 要测 PgBouncer、模拟 Supabase、ACL 文件时再起
docker compose ps                                            # 都是 (healthy) 再跑
cd src-tauri
export TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient
export TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient
export TEST_MYSQL_ROOT_URL=mysql://root:dbclient@localhost:3306/dbclient
export TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin'
export TEST_REDIS_URL=redis://localhost:6379/15
export TEST_REDIS_CLUSTER=redis://:dbclient@127.0.0.1:7001
export TEST_REDIS_SENTINEL='redis-sentinel://:sentinelpw@127.0.0.1:26379,127.0.0.1:26380,127.0.0.1:26381/dbclient-master?password=dbclient'
export TEST_PGBOUNCER_URL=postgres://dbclient:dbclient@localhost:6432/dbclient
export TEST_SUPA_PG_URL=postgres://dbclient:dbclient@localhost:5434/dbclient
export TEST_REDIS_ACLFILE_URL=redis://:dbclient@127.0.0.1:6393
cargo test
```

`TEST_MYSQL_OTHER_DB` 不用设（默认 `inventory`，示例数据里就有）。SSH 隧道和 TLS 的 `TEST_SSH`、`TEST_SSH_JUMP`、`TEST_TLS`、`TEST_SECRETS_DIR` 见下一节。`agent` 和 `agent_en` 两组测试用同样的库和对象前缀，不要同时跑（`cargo test` 一个一个跑测试文件，不会撞）。

**第二步（可以不做）：别的版本和特别的服务器。** 下面这些要自己用 `docker run` 起：名字自己取，端口只绑 127.0.0.1，密码换成自己的一次性值，用完 `docker rm -f -v <名字>` 连匿名卷一起删。标“自己的”的，测试会改整台服务器（加删账号、改全局授权、清空库），不要指向别人在用的服务器。

| 变量 | 要什么 | 用 Docker 起的例子 | 没设时 |
| --- | --- | --- | --- |
| `TEST_MYSQL57_URL` | MySQL 5.7，root，自己的 | `docker run -d --name t_mysql57 -e MYSQL_ROOT_PASSWORD=<密码> -e MYSQL_USER=dbclient -e MYSQL_PASSWORD=<密码> -e MYSQL_DATABASE=dbclient -p 127.0.0.1:33257:3306 mysql:5.7`（Apple 芯片的 Mac 上加 `--platform linux/amd64`），变量写 `mysql://root:<密码>@127.0.0.1:33257/mysql` | 5.7 上的两步换表、体检、在库里查找、AI 工具和问答的 5.7 部分跳过 |
| `TEST_MYSQL57_USER_URL` | 同一台 5.7 上的普通账号和库（相当于 5.7 上的 `TEST_MYSQL_URL`） | 上面那个容器的 `mysql://dbclient:<密码>@127.0.0.1:33257/dbclient` | 问答的 5.7 部分跳过 |
| `TEST_MYSQL80_URL`、`TEST_MYSQL84_URL`、`TEST_MYSQL9_URL` | MySQL 8.0、8.4、9.x，root，自己的（不能用 compose 里的 MySQL：测试会临时改匿名用户这类全服务器的授权） | `docker run -d --name t_mysql84 -e MYSQL_ROOT_PASSWORD=<密码> -p 127.0.0.1:33284:3306 mysql:8.4`，变量写 `mysql://root:<密码>@127.0.0.1:33284/mysql`；8.0 是 `docker run -d --name t_mysql80 -e MYSQL_ROOT_PASSWORD=<密码> -p 127.0.0.1:33280:3306 mysql:8.0`，9.x 是 `docker run -d --name t_mysql9 -e MYSQL_ROOT_PASSWORD=<密码> -p 127.0.0.1:33290:3306 mysql:9`，变量里的端口换成 33280、33290 | 这些版本上的 AI 工具和问答部分跳过 |
| `TEST_MYSQL_NBE_URL` | 开着 `NO_BACKSLASH_ESCAPES` 的 MySQL 8.4，root | `docker run -d --name t_mysql_nbe -e MYSQL_ROOT_PASSWORD=<密码> -p 127.0.0.1:33384:3306 mysql:8.4 --sql-mode=ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION,NO_BACKSLASH_ESCAPES`，变量写 `mysql://root:<密码>@127.0.0.1:33384/mysql` | 这种模式下的查找和字符串读法跳过 |
| `TEST_MARIADB_URL` | MariaDB 11.x（11.8 就行），root，自己的 | `docker run -d --name t_mariadb -e MARIADB_ROOT_PASSWORD=<密码> -p 127.0.0.1:33206:3306 mariadb:11.8`，变量写 `mysql://root:<密码>@127.0.0.1:33206/mysql`。镜像里有 FederatedX 引擎但默认没装：要跑 AI 工具测试里 FederatedX 那一段，命令最后加 `--plugin-load-add=ha_federatedx`，不加时那一段打印 SKIPPED | MariaDB 上的各部分（AI 工具、换表、体检、查找、说明）跳过 |
| `TEST_MARIADB1011_URL` | MariaDB 10.11，root，自己的 | `docker run -d --name t_mariadb1011 -e MARIADB_ROOT_PASSWORD=<密码> -p 127.0.0.1:33211:3306 mariadb:10.11`，变量写 `mysql://root:<密码>@127.0.0.1:33211/mysql` | 10.11 上的 AI 工具部分跳过 |
| `TEST_MARIADB_OLD_URL` | 10.11 以前的 MariaDB（比如 10.6），root | `docker run -d --name t_mariadb106 -e MARIADB_ROOT_PASSWORD=<密码> -p 127.0.0.1:33210:3306 mariadb:10.6`，变量写 `mysql://root:<密码>@127.0.0.1:33210/mysql` | “10.11 以前的不读”和只读核对的这一版跳过 |
| `TEST_PG_SCRATCH_URL` | PostgreSQL，超级用户，自己的，本机连接免密码（官方镜像默认就是这样；postgres_fdw 要连回自己；还有一条会临时改整台服务器的 `primary_conninfo`） | `docker run -d --name t_pg_scratch -e POSTGRES_PASSWORD=<密码> -p 127.0.0.1:55432:5432 postgres:17-alpine`，变量写 `postgres://postgres:<密码>@127.0.0.1:55432/postgres` | 外部表的标记、服务器设置不发给 AI（AI 工具和问答各一条）、PostgreSQL 上不同 schema 里同名视图的那几条跳过 |
| `TEST_MONGO_VIEW_URLS` | MongoDB 4.4、7、8，逗号隔开 | `docker run -d --name t_mongo44 -p 127.0.0.1:27044:27017 mongo:4.4` 和 `docker run -d --name t_mongo7 -p 127.0.0.1:27047:27017 mongo:7`，变量写 `mongodb://127.0.0.1:27044,mongodb://127.0.0.1:27047`；8 可以再加上 compose 里的那个（和 `TEST_MONGO_URL` 一样写） | 视图的测试只在 `TEST_MONGO_URL` 上跑 |
| `TEST_MONGO_URLS` | MongoDB 7 和 8，逗号隔开 | 上面那个 7，变量写 `mongodb://127.0.0.1:27047`；8 同样可以加上 compose 里的那个 | 阶段名单的测试只在 `TEST_MONGO_URL` 上跑 |
| `TEST_MONGO_AUTH_URL` | 开着认证的 MongoDB，账号能在测试自己的库里建用户和角色 | 可以写和 `TEST_MONGO_URL` 一样的（compose 里的 MongoDB 开着认证，`dbclient` 是 root） | 没有列集合权限的账号读视图那一条跳过 |
| `TEST_MONGO_ATLAS_URL` | Atlas，或者本机的 Atlas 镜像 | `docker run -d --name t_atlas -p 127.0.0.1:27778:27017 mongodb/mongodb-atlas-local`，变量写 `mongodb://127.0.0.1:27778/?directConnection=true` | Atlas 搜索的几条跳过 |
| `TEST_MONGO_SHARDED_URL` | 分片集群 | 要自己搭（mongos、config server 和 shard），平常不跑：这条测试默认忽略，要 `cargo test --test backup_docs sharded -- --ignored` | 不跑 |
| `TEST_REDIS_OWN_URL` | 自己的 Redis（测试用 `MONITOR` 看所有命令，会清空 db15；会临时把 `maxmemory` 设成 1、把 `proto-max-bulk-len` 设成 1mb、加删 ACL 账号，用的是 db0、db11 和 db12） | `docker run -d --name t_redis_own -p 127.0.0.1:6400:6379 redis:7-alpine`，变量写 `redis://127.0.0.1:6400` | 查找只发读命令、大库查找的两组跳过；覆盖时原来的 key 没了的几条（恢复、导入、生成测试数据）单机这一遍跳过；导入覆盖以后从总结说的备份恢复、写到一半连接断开的两条跳过 |
| `TEST_REDIS_SENTINEL_OWN` | 和 `TEST_REDIS_SENTINEL` 一样写，一组没有别人用的哨兵（测试会临时改主节点的 `maxmemory`、`proto-max-bulk-len`，加删 ACL 账号；`tests/backup.rs` 用 db12，要是空的） | 照 `docker/redis-sentinel/start.sh` 换一组端口起一份 | 覆盖时原来的 key 没了的几条、写到一半连接断开那条哨兵这一遍跳过 |
| `TEST_REDIS_MODULES_URL` | 带模块的 Redis，逗号隔开，最好 Redis 8 和 Redis Stack 都有（见「检查与测试」里讲这个变量的那一段），没有别人用的 | `docker run -d --name t_redis8 -p 127.0.0.1:63328:6379 redis:8` 和 `docker run -d --name t_redis_stack -p 127.0.0.1:63338:6379 redis/redis-stack-server`，变量写 `redis://127.0.0.1:63328,redis://127.0.0.1:63338` | 模块命令的测试跳过 |
| `TEST_REDIS_MISLABELED_URL` | 装了 `tests/fixtures/redis-module/mislabeled.c` 的 Redis（命令改数据、却标成只读） | 在 Alpine 容器里按文件开头写的编译，`redis-server --loadmodule …/mislabeled.so` 起 | 标错只读的模块那一条跳过 |
| `TEST_REDIS_CLUSTER_OWN` | 和 `TEST_REDIS_CLUSTER` 一样写，一个没有别人用的集群（测试会清空它，临时改主节点的 `maxmemory`、`proto-max-bulk-len`，加删 ACL 账号） | 只有你自己用时，写 compose 里的集群就行 | 清空集群那几条、覆盖时原来的 key 没了的几条、写到一半连接断开那条集群这一遍跳过 |
| `TEST_REDIS_CLUSTER_SPARE` | 开了集群模式、还不在任何集群里的一个节点，`主机:端口`，密码和 `TEST_REDIS_CLUSTER_OWN` 一样 | 要和那个集群在同一个网络里，`redis-server --cluster-enabled yes --requirepass … --masterauth …` | 新节点加入的那一条跳过 |
| `TEST_REDIS_CLUSTER_HOSTNAMES` | 按主机名走的集群（`cluster-announce-hostname`，`cluster-preferred-endpoint-type hostname`） | 照 `docker/redis-cluster/start.sh` 改，节点加上这两个设置 | 主机名集群那一条跳过 |
| `TEST_REDIS_CLUSTER_TLS` | 只说 TLS 的集群，变量照样写 `redis://` | 照 `docker/redis-cluster/start.sh` 改，节点开 `tls-port`、`tls-cluster yes` | TLS 集群那一条跳过 |
| `TEST_REDIS_CLUSTER_NOPASS` | 没有密码的集群（测试会让节点暂停几秒） | 照 `docker/redis-cluster/start.sh` 改，去掉 `--requirepass`、`--masterauth`，换一组端口 | 节点不答话时按时停下的那几条跳过 |

发布前要把全部变量都设上跑一遍；平常改了哪一块，设上那一块用到的就行（每个测试文件开头写着它用哪些变量）。

### SSH / TLS 测试环境

`docker-compose.ssh-tls.yml` 叠加在 `docker-compose.yml` 上：给四个库开 TLS，再加两台 SSH 服务器。先生成一次性的密钥和证书（在 alpine 容器里生成，不依赖本机的 openssl 版本），放在 `docker/secrets/`，这个目录在 `.gitignore` 里，**里面的私钥不能提交**：

```sh
scripts/gen-test-secrets.sh                 # 第一次；--force 重新生成（之后重启容器）
docker compose -f docker-compose.yml -f docker-compose.ssh-tls.yml up -d --build
docker compose -f docker-compose.yml -f docker-compose.ssh-tls.yml down     # 收起（加 -v 连数据一起删）
```

| 服务 | 地址 | 说明 |
| --- | --- | --- |
| ssh-bastion | `127.0.0.1:2222` | 跳板机，只能到达 ssh-internal |
| ssh-internal | `127.0.0.1:2223` | 隧道的 SSH 服务器，和数据库同在内部网络 `dbnet`（固定地址 10.213.77.10）；经它用服务名 `postgres:5432`、`mysql:3306`、`mongodb:27017`、`redis:6379` 访问数据库 |
| PostgreSQL | `localhost:5432` | `ssl=on`；用户 `certuser` 只能用客户端证书登录（`pg_hba.conf` 里 `hostssl … cert`） |
| MySQL | `localhost:3306` | `--ssl-ca/cert/key`；用户 `certuser` 要求 X509 |
| MongoDB | `localhost:27017` | `preferTLS`，客户端证书可选 |
| Redis | `localhost:6380`（TLS），6379 仍是明文 | 客户端证书可选 |
| redis-cluster-ssh | 只在 `dbnet`：10.213.77.21:7001–7006 | 集群（3 主 3 从），节点报告 `dbnet` 地址，只能经隧道访问（1.2.0） |
| redis-sentinel-ssh | 只在 `dbnet`：10.213.77.22（6390 / 6391，哨兵 26379–26381） | 哨兵，报告 `dbnet` 地址，只能经隧道访问（1.2.0） |

两台 SSH 服务器的用户都是 `tunnel`，密码 `tunnelpw`，也接受 `docker/secrets/ssh/client_*` 里的所有测试私钥（带口令的两把口令是 `sshpass`）。证书：`docker/secrets/ca/ca.crt` 是测试 CA，`other-ca.crt` 是不相关的 CA（“CA 不对”用）；服务器证书的 SAN 是 `localhost` 和服务名，**不含 127.0.0.1**（“主机名不匹配”用）；客户端证书 `client/certuser.crt`，私钥 `certuser.key`，加密版 `certuser-enc.key` 口令 `keypass`。`docker/secrets/ssh/config` 是几个测试用的 Host 别名（staging-bastion、经它跳转的 staging-db-gw 等），开发版里可以 `DB_CLIENT_SSH_CONFIG=$PWD/docker/secrets/ssh/config npm run tauri dev` 试「从 ~/.ssh/config 选择」。`certuser` 两个账号由集成测试在第一次运行时创建。


## 打包

```sh
npm run tauri build
# → src-tauri/target/release/bundle/macos/DBCubby.app
npm run tauri build -- --bundles dmg            # 需要 .dmg 时
```

签名见下面「签名与钥匙串」；不管有没有证书都能打包。这样打出来的是自己编译的版本：「关于」里写着「自己编译」，不检查更新，也不会被正式版的更新换掉。得到的 .app 只适合本机使用，分发给别人还需要 Developer ID 证书和公证。

正式发布用的是 `npm run release`（Windows 是 `scripts/windows-package.sh`）：它固定用临时签名，打出来的是正式版，带更新用的公钥，会检查更新，也会被正式版的更新换掉。改过代码的版本请用上面的 `npm run tauri build`。

```sh
npm run release
# → src-tauri/target/aarch64-apple-darwin/release/bundle/dmg/DBCubby_<版本>_aarch64.dmg
```

### 发布前检查清单

正式发布前要跑完的检查（全部 `TEST_*` 变量、读旧版数据、和上一版比大小等）见 [release-steps.md](release-steps.md) 的「打包之前」。

`scripts/release.sh`（1.18.0 起有没提交的改动就停下）：只编 Apple 芯片（aarch64，不是 universal），固定用临时签名（不用钥匙串里的 Apple 证书，那里面有姓名或邮箱），检查可执行文件只有 arm64、`codesign --verify --deep --strict` 通过、里面没有证书名字和 `/Users/` 路径，再用 `hdiutil` 把 .app、指向 /Applications 的替身和《第一次打开请看.txt》（`scripts/dmg/`，第一次打开和钥匙串提示的简要说明）做成压缩的只读 dmg（先 `hdiutil create` 到临时文件，再 `hdiutil convert` 一次，去掉 create 留下的没用到的空间）。不用 Tauri 自己的 dmg：它放不进说明文件，而且排窗口布局要用 Finder 的 AppleScript，会弹“想要控制 Finder”的自动化授权。在别的 Mac 上怎么装、Gatekeeper 怎么放行、钥匙串怎么答、怎么把连接带过去、怎么升级和卸载，见 [install.md](install.md)。

「关于 DBCubby」显示版本和构建号，例如 `Version 2.0.0 (构建 <提交号> · <日期>)`：构建号是最后一次改动应用代码的提交的短哈希和日期（只改文档、示例、测试、脚本的提交不算），开发版后面加“开发版”，自己编译的版本加“自己编译”。不写编译时间，是为了同一份代码重新打包得到一模一样的产物（见下一节，否则钥匙串会再问一次）；所以没提交的改动不反映在构建号里，发布前先提交。

## 签名与钥匙串

**新机器上什么都不用准备**，`npm run tauri build` 直接能打包。`npm run tauri` 指向 `scripts/tauri.sh`，它在 `build` / `bundle` 时选签名身份：

1. 设置了环境变量 `APPLE_SIGNING_IDENTITY` 就用它；这台机器的钥匙串里没有这个身份时，改用临时签名并打印一行提示。
2. 否则用钥匙串里第一张有效的 “Apple Development” 证书（按 SHA-1 指定，避免续期后两张同名证书让 codesign 报“ambiguous”），打印用的是哪张。
3. 都没有就临时（ad-hoc）签名，打印一行提示。默认值在 `tauri.conf.json` 的 `bundle.macOS.signingIdentity: "-"`，任何机器都有，所以配置里没有只在某台机器上才有的东西。临时签名也会封装整个 .app（`codesign --verify --deep --strict` 通过）。

### 为什么重新打包后钥匙串还会问一次

登录钥匙串除了看 ACL，还按“分区”（partition ID）认程序：用 Apple 签发的证书签名的程序是 `teamid:<团队 ID>`，跨版本不变；临时签名和自签名证书签名的程序都是 `cdhash:<这一次编译的哈希>`，每次重新编译都会变。所以没有 Apple 签发的证书时，每次重新打包后，新版本第一次读密码时 macOS 都会问一次：「DBCubby 想要使用你储存在钥匙串的"dev.dbclient.desktop"中的机密信息」，要输入登录密码。这是预期行为。

自签名证书解决不了这个问题，所以本项目不建自签名证书。实测（macOS 27.2）：同一张自签名证书签出的两个版本，designated requirement 完全相同（`identifier … and certificate leaf = H"…"`），第二个版本照样读不到第一个版本建的项目（`-25293`），因为项目的分区里记的是第一个版本的 cdhash。不用 Apple 签发的证书，也用不了按应用隔离的 data protection 钥匙串（缺 entitlement，`-34018`）。

应用这边能做的：

- 所有连接的密码合成钥匙串里的**一条**项目（服务 `dev.dbclient.desktop`，账户 `connections`，内容是 `{连接 id: 密码}` 的 JSON），每次启动最多读一次，之后用内存里的副本。所以每个新版本只问一次，不是每个连接问一次；点「始终允许」后，这个版本以后再启动、打开哪个连接都不再问。
- 同一份代码重新打包，产物一样，cdhash 不变，不会再问；只改 README / 文档也不会。
- 保存或修改密码会把这条项目重写一遍，重写后只有当前版本能直接读：再打开以前点过「始终允许」的别的版本，会再问一次。
- SQLite 连接、不保存密码的连接、删除没有存密码的连接，都不碰钥匙串。

**从旧版本升级**：旧版本每个连接各存一条（账户 `connection:<连接 id>`）。新版本第一次用到某个连接的密码时，读出旧条目（会问一次），合进那一条，再删掉旧条目（旧条目是别的版本建的，删除可能也要问一次）。删除没成功也不影响使用，删除这个连接时会再删一次。

### 想彻底不问

用 Apple 签发的 “Apple Development” 证书签名。免费 Apple ID 的个人团队就够，不需要付费开发者账号，但要装一次完整 Xcode：Xcode → 设置 → Accounts 登录 Apple ID → Manage Certificates → + → Apple Development。之后 `npm run tauri build` 自动用它（上面第 2 条；`npm run release` 不用，发出去的包不能带个人证书），钥匙串按团队 ID 认应用，重新打包不再问（换成这张证书后的第一次还会问一次）。证书留在钥匙串里，Xcode 之后可以删。这条路还没有实际验证过。

### 开发版

`npm run tauri dev`（以及任何 debug 构建）完全不碰钥匙串，密码存在本地文件：

```
~/Library/Application Support/dev.dbclient.desktop.dev/passwords.json
```

- 文件权限 0600、目录 0700，内容和钥匙串那一条一样，是**明文** JSON。安全性低于钥匙串：任何以你的身份运行的程序都能直接读它，Time Machine 备份里也会有。只在开发机上用，只放测试库的密码。
- 和 release 版的数据目录 `~/Library/Application Support/dev.dbclient.desktop/` 分开，不在仓库里；release 版从不读写这个文件（`lib.rs` 里按 `cfg!(debug_assertions)` 选）。启动时终端会打印这个路径。
- 连接配置（connections.json）开发版和 release 版共用。已经保存的连接第一次在开发版里打开会因为没有密码连不上，在「编辑连接」里重新填一次密码即可（界面上仍写“保存到钥匙串”，开发版实际存进这个文件）。
- 不想要了直接删掉 `dev.dbclient.desktop.dev` 这个目录。

### 换电脑时

1. 按首页的「从源码运行」装好，`npm run tauri build`。不需要准备任何证书。（只是用，不开发：到 Releases 下载正式版，按 [install.md](install.md) 装。）
2. 连接和密码：在旧机器上「文件」›「导出连接…」（打开“包含密码”，设一个口令），在新机器上「文件」›「导入连接…」。钥匙串项目本身留在旧机器上，导入时密码写进新机器的钥匙串。私钥、证书、SQLite 文件另外拷过去，侧栏里有 ⚠ 的连接点一下重新选文件。
3. 如果在用 Apple Development 证书：在新机器的 Xcode 里登录同一个 Apple ID 再生成一张，或者从旧机器的「钥匙串访问」导出 .p12 再导入。没有的话会自动回退到临时签名。
4. 开发版的密码文件不用拷，在开发版里重新填。
