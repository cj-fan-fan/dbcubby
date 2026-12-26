# 中英术语对照（i18n glossary）

界面文字的英文照这张表用词。加新文字前先查这里；表里没有、又会反复出现的词，先加到这里再用。怎么加一条界面文字见 [development.md](development.md#怎么加一条界面文字)。

## 写法

- 照 macOS 原生应用的习惯：菜单项、按钮、标签页、对话框标题、列标题用 **Title Case**（`Save Changes`、`Run SQL File…`、`Users & Privileges`）；说明、提示、错误、toast、占位文字用 **sentence case**（`The connection was closed.`）。
- 菜单项和按钮如果点了还要再问（打开对话框、要选文件），结尾用省略号 `…`（一个字符），和中文一致。
- 简洁、口语化：`Couldn’t connect`，不是 `Failed to establish connection`；`Delete 3 rows?`，不是 `Are you sure you want to delete the 3 selected rows?`。不照搬中文句式（“已经…了”“请…”），不加 `Please`。
- 撇号用 `’`（`don’t`、`isn’t`），引号用 `“ ”`；数字和单位之间留空格（`12 ms`、`3.4 MB`）。
- 数量用复数规则：`{count, plural, one {# row} other {# rows}}`（中文直接写 `{count} 行`）。
- 产品名、数据库名、命令、关键字、文件扩展名不翻：PostgreSQL、MySQL、SQLite、MongoDB、Redis、SQL、EXPLAIN、`.dbconn`、MCP、agent 名（Claude Code、Cursor）。
- 快捷键照原样写符号：⌘ ⌥ ⇧ ⌃ ↵。Windows 上自动换成 Ctrl / Alt / Shift 的写法，不用另写。
- 提到只有 Mac 才这么叫的东西时，Windows 的说法写在 `src/i18n/win/`（后端 `i18n/msg/win.rs`），见下面「Windows 的说法」。

## AI 工具文字里的“主人”

发给 AI 工具（MCP）的工具说明、错误和答复里，“主人”指用 DBCubby 的人：决定每个连接开放到哪一级、在批准窗口里批准或拒绝写入的那个人。它不是数据库账号，数据库账号在这些文字里叫“账号”（比如“专用账号”）。「Agent 活动」用英文界面显示这些文字时，“主人”译作 the owner。

发给 AI 工具的文字总是中文，没有特意要改时，每一版逐字不变（发布前用 `scripts/agent-lang-diff.py` 核对；改了会让用户写好的提示失效），所以这个词照旧用。给人看的界面文字不用它，对用 DBCubby 的人直接说“你”。

## 术语

| 中文 | English | 说明 |
| --- | --- | --- |
| 连接 | connection | 侧栏里的一项；“新建连接” New Connection |
| 库 / 数据库 | database | |
| schema | schema | PostgreSQL 的那一层，不翻 |
| 表 | table | |
| 视图 | view | |
| 列 | column | |
| 行 | row | |
| 主键 / 外键 / 索引 / 约束 | primary key / foreign key / index / constraint | |
| 集合 / 文档 | collection / document | MongoDB |
| key | key | Redis |
| 查询 | query | “新建查询” New Query |
| 语句 | statement | “执行当前语句” Run Statement |
| 执行 | run | 不用 execute |
| 结果 | results | |
| 执行计划 | query plan / Explain | 菜单：Explain (Estimate)、Explain Analyze |
| 估算 / 实际执行 | estimate / analyze | |
| 库的说明 | Database Notes | 功能名；单条是 note，“表的说明” table notes |
| 说明（表、列的） | notes / description | 一句话的“表的说明”用 description |
| 含义（列的、值的） | meaning | “值的含义” value meanings |
| 术语 / 术语表 | term / glossary | |
| 示例查询 | example query | “给 AI 当示例” Use as AI Example |
| 事实 / 收集事实 | facts / Collect Facts | 抽样得到的空值比例、常见值等 |
| 待确认的建议 | pending suggestions | agent 或 AI 提的说明；Accept / Edit & Accept / Reject |
| 覆盖率 | coverage | |
| 生产库 / 生产连接 | production database / production connection | 环境标签：Production、Test、Development |
| 只读 | read-only | 形容词；“只读查询” read-only queries |
| 核对 / 核对 SQL | check / Check SQL | 本地规则（sqlLint），不用 AI；“核对面板” Check panel |
| 敏感列 | sensitive column | |
| 已隐藏 | hidden | 给 agent 的 `[已隐藏]` 不翻（agent 看到的内容保持原样） |
| 审批 / 批准 / 拒绝 | approval / approve / deny | agent 的写入请求；“改了再批准” Edit & Approve |
| 试跑 / 试运行 | dry run | 在事务里执行再回滚，得到影响行数 |
| 影响行数 | rows affected | |
| 危险语句 | dangerous statement | 整表 UPDATE / DELETE、DROP、TRUNCATE |
| 确认 | confirm | 按钮写具体动作（Delete、Run Anyway），不写 OK |
| 事务 / 提交 / 回滚 | transaction / commit / roll back | 动词 roll back，名词 rollback |
| 自动提交 / 手动提交 | auto-commit / manual commit | |
| 收藏 | favorites | “收藏当前语句” Save to Favorites |
| 历史 / 查询历史 | history / Query History | |
| 结构对比 / 数据对比 | schema comparison / data comparison | 菜单：Compare Schemas…、Compare Data… |
| 同步 / 同步脚本 | sync / sync script | |
| 结构快照 | schema snapshot | |
| 转储 | dump | “转储数据库” Dump Database |
| 导入 / 导出 | import / export | |
| 生成测试数据 | Generate Test Data | |
| 表结构设计 / 设计表 | table designer / Design Table | |
| ER 图 | ER diagram | |
| 虚拟关系 | virtual relation | ER 图里画的、不写进数据库的关系 |
| 推断的关系 | inferred relation | |
| 服务器状态 | Server Status | |
| 会话 | session | |
| 用户和权限 / 角色 / 授权 / 撤销 | Users & Privileges / role / grant / revoke | |
| 定时任务 | scheduled task | |
| 错过的运行 | missed run | |
| SSH 隧道 / 跳板机 / 主机指纹 | SSH tunnel / jump host / host key | |
| 证书 / 私钥 / 口令 | certificate / private key / passphrase | 数据库密码是 password，私钥的是 passphrase |
| 钥匙串 | Keychain | macOS 的 |
| 集群 / 哨兵 / 主节点 / 从节点 | cluster / Sentinel / master / replica | 和 Redis 文档一致 |
| 控制台 | console | Redis |
| 设置 | Settings | macOS 13 起的叫法，不用 Preferences |
| 语言 / 跟随系统 | Language / Follow System | |
| agent / Agent 活动 | agent / Agent Activity | 不翻成“代理” |
| 专用账号 | agent account | AI agent 读用的数据库账号；不用 dedicated account、own account |
| 总开关 | Allow AI agents | 设置里的开关 |
| 权限级别：不开放 / 只看结构 / 只读查询 / 读写 | Off / Schema Only / Read-Only Queries / Read & Write | |
| 暂停 | pause | “暂停所有 agent” Pause All Agents |
| AI 写查询 | Ask AI | ⌘I |
| 解释这条 / 为什么慢 / 出错了帮我改 | Explain This / Why Is It Slow? / Fix This Error | |
| 假设 | assumptions | AI 写查询时说明的前提 |
| 发送内容预览 | preview of what’s sent | |
| 请求记录 | request log | |
| 来源（AI） | provider | Claude Code / Claude API / OpenAI-compatible |
| 状态栏 / 侧栏 / 标签页 | status bar / sidebar / tab | |
| 命令面板 | Command Palette | ⌘K |
| 快捷键 | keyboard shortcuts | |
| 项目文件夹 | project folder | 菜单 Open Project Folder…（1.11.0） |
| 连接串 | connection string | 不用 URI / DSN；“粘贴连接串” paste a connection string |
| 模板（.env.example） | template | 只显示，不建连接 |
| 没能自动识别 | couldn’t read automatically | 静态读取认不出来的写法 |
| 已添加 | Added | 列表里已经有这个连接 |
| 开发 / 测试 / 生产 | Development / Test / Production | 连接的环境；自动名字里也用这个词 |
| 连接池 / 事务模式 / 会话模式 | connection pool / transaction mode / session mode | PgBouncer、Supavisor；“事务模式连接池” transaction-mode pool |
| 直连 | direct connection | 不经连接池 |
| IP 白名单 | IP allowlist | 不用 whitelist；各家控制台的叫法照原样（Network Access、Access Control） |
| 内网地址 | private network address | Railway `*.railway.internal`、Render 内部主机名 |
| 技术细节 | Technical details | 连不上时折叠的原始错误 |
| 可能的原因 / 怎么办 | Likely cause / What to do | 连不上时的两段标题（sentence case）；侧栏错误行的按钮是 What to Do |
| 服务商 | provider | 托管数据库的服务商（Supabase、Neon…），产品名不翻 |
| 备份 | backup | 1.12.0；“改之前的备份” backup before the change |
| 快照 / 定期快照 | snapshot / scheduled snapshots | 整个库的备份；“立即快照” Take Snapshot Now。和“结构快照”（structure snapshot，schemaDiff）不是一回事 |
| 恢复 | restore | “从快照恢复” Restore from Snapshot；不用 recover |
| 撤销这次恢复 | Undo Restore | 恢复完成后的按钮 |
| 改之前自动备份 | Back up before changes | 每个连接的开关 |
| 外面的改动 | changes made outside DBCubby | 连上时发现的；横幅标题 “This database was changed outside DBCubby since last time” |
| 备份和恢复 | Backup & Restore | 标签页和右键菜单 |
| 不备份，继续 | Run Without Backup | 备份失败或需要决定时的按钮 |
| 仍然执行（其余的表照旧备份） | Run Anyway (Other Tables Backed Up) | 2.0.0；要删的东西里有备份不了的（MariaDB 的系统版本表、序列）时：查询标签页、执行 SQL 文件、AI 工具的批准窗口都是这个名字 |
| 备份密钥 | backup key | 钥匙串里加密备份用的那把；“备份密钥找不到了” The backup key is missing |
| 放弃旧备份，重新开始 / 放在一边的旧备份 | Set Old Backups Aside and Start Over / old backups set aside | 密钥找不到时；旧文件移开不删 |
| 被回滚了 / 不确定有没有执行 | rolled back / not certain the change ran | 备份列表里改动的结果 |
| 规则（RULE） | rule (RULE) | PostgreSQL 的 CREATE RULE |
| 体检 / 数据库体检 | health check / Database Health Check | 1.13.0；标签页「体检 · <连接名>」Health Check · <name>；按钮 Start Health Check / Check Again |
| 危险 / 建议 / 正常 / 没查成 | Danger / Suggestion / OK / Not Checked | 体检结果的四级；“没查成”不算正常，不用 Skipped / Error |
| 问答 | Ask | 1.14.0；标签页「问答 · <连接名>」Ask · <name>；菜单项「问答…」Ask…；不用 Q&A / Chat |
| 我是这样理解的 | Here’s how I understood it | 问答卡片里 AI 的假设；单条可改：Change This；Ask Again with My Changes |
| 怎么查的 | How it was looked up | 问答卡片里折叠的查询；Edit & Run、Open in Query Tab |
| 追问 / 新问题 | Follow Up / New Question | “追问自：…” Follow-up to: …；新问题清掉上下文 |
| 让 AI 看结果 | Let AI Read the Result | 发前 30 行，敏感列 `[hidden]`；生产库不能用 |
| 仍然运行 | Run Anyway | 可能很慢的查询；生产库上再确认一次 |
| 这个库是做什么的 | What’s This Database For | 问答页按钮和对话框标题 |
| 简单模式 / 完整界面 | simple interface / full interface | 1.15.0；设置 › 通用 › 界面的两个选项 Simple / Full；显示菜单「简单模式」Simple Interface |
| 你熟悉数据库吗？ | Are you familiar with databases? | 全新安装第一次打开的问题；按钮 Yes / Not really |
| 更多 / 更多功能 | More / More Features | 简单模式收起的功能；侧栏按钮 More Features，右键最后一项「更多 ▸」More ▸，⌘K 里的标记「专业」Pro |
| 用示例库试一试 | Try a Sample Database | 简单模式首页；连接名「示例库」Sample Database |
| 编辑 / 完成编辑 | Edit / Done Editing | 简单模式看数据默认只看 |
| 术语表 | Glossary | 术语卡片小标题：打个比方 In everyday terms、在你的项目里 In your project、相关 See also；「相关的词：」Words used here: |
| 大白话 | In plain words | 完整模式原始报错下面那一行的开头；简单模式的两段：报错的意思 + 「可以怎么做：」What you can do: |
| 详细信息 / 复制详细信息 | Details / Copy Details | 简单模式里收起的原始报错（和 1.11.0 连不上时的「技术细节」不同） |
| 显示关联名称 | Show Related Names | 外键旁边灰色的名字；列头菜单「<表> 的名字用…」Name Column for <table>… |
| 显示值的含义 / 原始值 | Show Values in Plain Words / stored value | 显示规则只改显示，每个连接一个开关；悬停「原始值：1」Stored value: 1 |
| 显示成… | Show As… | 列头 / 单元格菜单：金额：分 → 元（人民币）Money: fen → yuan (CNY)、金额：美分 → 美元 Money: cents → dollars (USD)、数字：÷1000、时间戳（秒 / 毫秒 / 微秒）、原样 |
| 按这个值筛选 | Filter by This Value | 用原始值，不用显示的文字 |
| 后果 / 怎么修 / 依据 | What can happen / How to fix / Evidence | 每条发现的三段标题 |
| 复制给你的 AI | Copy for Your AI | 生成给 Cursor / Claude Code 的修复说明，不含密码、key 和抽样到的值 |
| 用 SQL 修… | Fix with SQL… | 打开预览框；执行走查询编辑器同一条路径（确认、生产保护、改之前备份） |
| 我知道，忽略 / 恢复显示 | I Know, Ignore / Show Again | 按连接记住，不改库 |
| 行级权限（RLS） | row-level security (RLS) | Supabase / PostgREST；“策略” policy，产品角色名 anon、authenticated、service_role 不翻 |
| 抽样 | sample | 每列最多 200 个非空值，只在内存里判断 |
| 外部表 | foreign table | PostgreSQL 的 FOREIGN TABLE（FDW）；行级权限对它不起作用 |
| 限制型策略 / 放行型策略 | restrictive policy / permissive policy | RLS 的 AS RESTRICTIVE / AS PERMISSIVE |
| 表的所有者 | table’s owner | 所有者默认不受行级权限限制（除非 FORCE ROW LEVEL SECURITY） |
| 整行引用 | whole row(s) | 视图里把整行当一个值用：`to_jsonb(t)`、`row_to_json(t)`、`f(t)`，交出表的全部列 |
| 个人信息 | personal data | 手机号 phone number、身份证号 ID number、银行卡号 bank card number |
| 标为敏感 | Mark as Sensitive | 打开连接的 AI agent 页；1.7.0 的“敏感列” |
| 在库里查找 | Find in Database | 1.17.0；侧栏右键、⌘K、工具菜单的「在库里查找…」Find in Database…；右边的面板，不是标签页 |
| 完全相同 / 包含 | Exact / Contains | 查找的两种方式；包含只查文字和 JSON 列 |
| 区分大小写 | Match case | 查找的选项（sentence case 的复选框） |
| 只查这些表 / 不查这些表 | Only these tables / Not these tables | 逗号分隔，`*` `?` 通配 |
| 没查成（查找） | couldn’t search | 超时、被锁住、没权限、出错的表；和体检的「没查成」Not Checked 一样不算“没找到”；列表标题「没查成的表（N）」Couldn’t search (N) |
| 这些列没查 | columns not searched | 类型查不了的列（二进制、几何、数组…）；「这些列没查：类型不支持（N）」Columns not searched: unsupported type (N) |
| 抽样里见过的字段 | fields seen in the sample | MongoDB 查找只查这些；Redis 的值也只看抽样 |
| 报告问题 | Report a Problem | 1.17.0；帮助菜单（Windows 在 ☰ 菜单）；诊断信息 diagnostics，只存成文件、不联网 |
| 重开时恢复标签页 | Reopen Tabs on Launch | 1.17.0；设置里的开关；恢复的标签页点到才连接 |
| 这条语句里有密码，没有记下 | Holds a password: not kept | 1.17.0；看着有密码时整条换成的固定说法（查询历史、备份「来源」、agent 活动、AI 请求记录、问答历史、定时任务报错），不再存遮过的文字；存的是中英两句连在一起，显示时只在完全相等时换成界面语言 |
| 服务器复述的你输入的那一段 | the part the server repeats of your input | 1.17.0；报错里的 `near '…'`、`at or near "…"`、`LINE n:`、`with args beginning with:`、`ACL SETUSER modifier '…'`，存下的报错里换成「…」 |
| 已知限制（密码认不出的写法） | Known limits | 1.17.0；更新记录里列出认不出的写法：没有口令词、按位置传参、自己写的函数、拼错两个字母以上、`ACL SETUSER` 忘写 `>`、`RAISE EXCEPTION` 把密码当数据、只有表名像的 `INSERT INTO keys`、MongoDB 的方括号调用；后来又加上：`$` 后面带下划线的真密码这类被当成占位符的、值本身是普通词或名字加括号的、几种少见的中文写法、超过 256 字节的值（JWT 除外） |
| 已知误判（当成有密码的正常文字） | Known false positives | 1.17.0；更新记录里列出会当成有密码的正常写法：`token = 'abc123'` 这样的值、bcrypt 哈希、值是另一个像口令词的列名、像 `用户:密码@主机` 的 Redis 键、MyBatis 的 `#{password}` |
| 用户变量 | user variable | 1.17.0；MySQL / MariaDB 的 `@name`；先赋给变量再用的密码（`SET @p = '…'` 再 `IDENTIFIED BY @p`），给它赋值的历史条目也换成「这条语句里有密码，没有记下」；只在更新记录里，界面上没有 |
| 占位符（密码规则里不算值） | placeholder | 1.17.0；`?`、`$1`、`:name`、`@name`、`%s`、`%(name)s`、`{name}`、`{{ x }}`、`${X}`、`$NAME` 都不算密码的值 |
| 完整写出的占位符 | a placeholder written out in full | 1.17.0；`password=` 后面只有整段就是一个占位符（`?`、`$1`、`$NAME`、`${X}`、`:name`、`@name`、`%s`、`{name}`、`{{ x }}`）时才不算值，以别的符号开头的（`$ecr3t…`、`@dm1n…`、`-x`）都算 |
| JWT（JSON Web Token） | JSON Web Token | 1.17.0；`eyJ` 开头、点号隔开的三段 base64url，出现在哪里都算有密码（Supabase 的 service_role key 就是这样）；不翻译，中文里也写 JWT |
| 说长度（位数） | a length | 1.17.0；“密码”后面的数字跟着单位或范围（`8 位以上`、`6~20 位`）时是在说长度，不是密码 |
| {table} 这个名字已经有表在用，可能就是恢复结果 | the name {table} is in use by a table that may be the restored one | 1.17.0；两步换表停在中间、恢复出来的那份又不见了时，说名字有表在用（所以哪张都没动），但不说被别的表占了、不建议改名或删掉，只请先看清楚 |
| 原文里可能有密码，没有附上 | The original text may hold a password: not attached | 1.17.0；报告里代替原样的报错文字；中英两句连写 |
| 这段里有密码，没有发给 AI，删掉密码后再试 | This holds a password, so it wasn’t sent to the AI. Remove the password and try again | 1.17.0；发给 AI 之前遮不准时；问答也用 |
| 值只看了一部分 | Values were only partly looked at | 1.17.0；查找的抽样读到字节上限（Redis 一个键 1 MB、一次 64 MB；MongoDB 每个集合 8 MB、一次 64 MB） |
| 查找不发这个命令 | Find doesn’t send this command | 1.17.0；查找的 MongoDB / Redis 命令不在单子上；和体检的「体检不发这个命令」一样 |
| 检查更新 | Check for Updates | 1.18.0；菜单里带省略号（Mac 应用菜单、Windows ☰ 菜单）；设置里的按钮是「现在检查」Check Now |
| 自动检查更新 | Check for updates automatically | 1.18.0；设置 › 通用 › 更新 Updates 里的开关 |
| 这次先不装 / 以后再说 | Not This Time / Later | 1.18.0；前一个在下载之前，后一个在下载好以后 |
| 跳过这个版本 | Skip This Version | 1.18.0；不再主动提这个版本，手动检查仍然看得到 |
| 安装并重新打开 | Install and Reopen | 1.18.0；按钮。句子里 DBCubby “会退出，装好后自动重新打开” quits … and opens again，不写“重启” |
| 打开下载页 | Open Download Page | 1.18.0；没查成、没装上时的按钮 |
| 签名核对过了 | The signature was checked | 1.18.0；说的是作者对更新文件的签名，不是 Apple 或 Windows 的代码签名证书 |
| 没有装上 | wasn’t installed | 1.18.0；后面一定写原因，并说明现在还是哪个版本 |
| 更新说明 | release notes | 1.18.0；按钮上写「看看改了什么」What’s New |
| 更新测试版 | update test build | 1.18.0；只在测试包里出现，正式包没有 |
| 自己编译 | self-built | 2.0.0；不是正式打包脚本做出来的版本（从源码自己编的），在「关于」里标出来，不会自动更新；开发版照旧写「开发版」 |
| 开源组件 | Open-Source Components | 2.0.0；Mac 在帮助菜单，Windows 在「关于」里；DBCubby 自己的许可和用到的开源组件的许可；许可 license，许可原文 license text |
| 打开反馈页面 | Open Feedback Page | 1.18.0；「报告问题」窗口里；反馈页面 the public feedback page，谁都看得到 |
| “应用程序”文件夹 | Applications folder | 1.18.0；Mac 上更新要求放在这里；和 Finder 里的名字一样 |

## Windows 的说法

Windows 用户只看到右边两列。左边的说法出现在 Windows 上、或者右边的出现在 Mac 上，测试都会失败。

| Mac（中 / 英） | Windows 中文 | Windows English | 说明 |
| --- | --- | --- | --- |
| 访达、Finder | 文件资源管理器 | File Explorer | “在文件资源管理器中显示” Show in File Explorer |
| 钥匙串 / Keychain | 加密保存在这台电脑上 | stored encrypted on this PC | 密码存在应用自己的加密文件里，不说成“存在凭据管理器里” |
| （没有） | 密码文件 | password file | 只在它打不开时提到 |
| （没有） | 凭据管理器 / 主密钥 | Credential Manager / master key | 同上 |
| 这台 Mac / this Mac | 这台电脑 | this PC | |
| 另一台 Mac / another Mac | 另一台电脑 | another computer | 那一台也可能是 Mac |
| 系统设置 / System Settings | Windows 设置 | Windows Settings | |
| 通知中心 / Notification Center | 通知中心 | notification center | 英文小写 |
| 专注模式 / Focus | 请勿打扰（专注助手） | Do Not Disturb (Focus Assist) | Windows 11 / 10 的名字 |
| Dock | 任务栏右边的通知区域 | the notification area next to the clock | 关掉窗口后应用留在那里 |
| 退出 / Quit | 退出 | Exit | |
| `~/…` | `%USERPROFILE%\…` | 同左 | `.ssh` 里的文件只写 `.ssh\config` |
| 菜单栏 | ☰ 菜单 | the ☰ menu | |
