<a id="top"></a>
<a id="中文"></a>
<a id="english"></a>
<div align="center">

[![中文](https://img.shields.io/badge/中文-6e7681?style=for-the-badge)](README.md) [![Read in English](https://img.shields.io/badge/Read_in-English-1f6feb?style=for-the-badge)](README.en.md)

  <img src="assets/icon.png" alt="DBCubby" width="96" />

# DBCubby

**又轻又快的数据库客户端，不熟悉数据库也能放心用**

连上项目里的数据库，看数据、用一句话提问、做体检；改数据之前自动备份，弄错了可以恢复。

[![最新版本](https://img.shields.io/github/v/release/cj-fan-fan/dbcubby?label=最新版本)](https://github.com/cj-fan-fan/dbcubby/releases/latest)
[![平台](https://img.shields.io/badge/平台-macOS_12%2B_Apple_芯片_%7C_Windows_10%2F11_64_位-555555)](#下载)
[![数据库](https://img.shields.io/badge/数据库-MySQL_%7C_PostgreSQL_%7C_SQLite_%7C_MongoDB_%7C_Redis-336791)](#capabilities)
[![Tauri](https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white)](https://github.com/tauri-apps/tauri)
[![Rust](https://img.shields.io/badge/Rust-1.100%2B-000000?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![React](https://img.shields.io/badge/React-18-149ECA?logo=react&logoColor=white)](https://react.dev/)
[![许可证](https://img.shields.io/badge/许可证-GPL--3.0-blue)](LICENSE)

[快速开始](#quick-start) · [核心能力](#capabilities) · [运行架构](#architecture) · [三个流程](#walkthroughs) · [数据与安全](#security) · [从源码运行](#from-source) · [常见问题](#faq)

</div>

---

DBCubby 是一个又轻又快的数据库客户端，支持 MySQL、PostgreSQL、SQLite、MongoDB 和 Redis，有 Mac 版和 Windows 版。不熟悉数据库可以用简单模式，熟悉的用完整界面。界面有中文和英文。

简单模式是给用 AI 写项目、但不太熟数据库的人准备的：打开项目文件夹就能连上库，用一句话提问，点一下就能体检；改数据之前会自动备份，弄错了可以恢复。完整界面是常规的数据库客户端：查询编辑器、表格编辑、设计表、ER 图、导入导出、结构和数据对比、用户和权限。两种界面的保护完全一样。

AI 是可选的，不设置也能用别的功能。问答和 AI 写查询用你自己选的 AI：本机的 Claude Code、Claude API，或者 Ollama 这类 OpenAI 兼容接口；默认只发结构和说明，不发数据。Claude Code、Cursor 这些 AI 工具也可以经 DBCubby 读库，但要你一个连接一个连接地打开，写入要你批准，它们拿不到密码。

**当前阶段：** Mac 版（Apple 芯片）和 Windows 版都可以下载，1.18.0 起可以在应用里更新。没有 Intel Mac 版。Windows 版在 Windows 11 和 Windows 10 上都试过。MariaDB 10.11 到 13.x 上，AI 工具可以读结构和数据；问答还不能提问，要等以后的版本；批准后的写入照常。2.0.0 起源码也在这里，采用 GPL-3.0，怎么编译见[从源码运行](#from-source)。详见 [实现边界与路线图](#status)。

<a id="why"></a>
## 为什么需要 DBCubby

用 AI 写项目时，库是 AI 帮你建的，表是迁移脚本建的，出了问题却要你自己看。常见的几个问题：

- **我的项目连的是哪个库？** 打开项目文件夹，DBCubby 读 `.env`、Prisma、Drizzle、Supabase、Knex、Django、Rails 的配置，列出找到的库，一次建好连接。它只读文件，不运行项目代码。
- **库里到底存了什么？** 简单模式下，看数据默认只看不改。外键旁边灰色写出关联的是谁，状态码、以分存的金额、时间戳可以按说明显示成人话。
- **不会写 SQL，怎么查？** 在「问答」里用一句话问。AI 写查询，DBCubby 只读执行，给出一句结论和表格或图表，并写出它是怎么理解你的问题的。
- **库有没有安全问题？** 「体检」只读检查谁能访问、行级安全（RLS）、账号和备份，按危险 / 建议 / 正常 / 没查成列出来，每一条都能复制给你的 AI 去修。
- **改错了怎么办？** 危险的改动之前自动备份；应用开着时，新连接默认每天拍一份快照。恢复前先预览，恢复完还能撤销。
- **让 AI 工具碰库，放心吗？** Claude Code、Cursor 这些 AI 工具经 DBCubby 读库时，每个连接开放到哪一级由你定；写入要你在弹窗里批准，每次调用都有记录。

它适合两类人：不太熟数据库、用 AI 写项目的人，用简单模式；熟悉数据库的人，用完整界面。两种界面随时可以切换。

<a id="capabilities"></a>
## 核心能力

| 模块 | 能做什么 | 在哪里打开 |
| --- | --- | --- |
| **连上你的项目** | 打开项目文件夹，读出里面的数据库配置，一次建好连接；也可以粘贴连接串。拿不准的按生产库处理 | 首页「打开项目文件夹…」「或者粘贴一个连接串」；文件 › 打开项目文件夹… |
| **示例库** | 在应用自己的文件夹里建一个小商店库，随便试 | 首页「用示例库试一试」 |
| **看数据、改数据** | 简单模式下表格默认只看，点「编辑」才能改；保存前先预览，改之前先备份 | 侧栏点一张表；表格工具栏「编辑」 |
| **问答** | 一句话提问，得到一句结论和表格或图表；只读 | 首页「问问题」；侧栏右键「问答…」；工具 › 问答 |
| **AI 写查询** | 说想查什么，AI 写出语句；你接受了才放进编辑器，执行还是你自己来 | 查询 › AI 写查询…（编辑器里 ⌘I） |
| **核对 SQL** | 不用 AI，按表结构找常见的坑：JOIN 把行数放大、`= NULL`、没有 WHERE 的 UPDATE / DELETE 等 | 查询 › 核对 SQL |
| **数据库体检** | 只读检查访问、RLS、账号和备份；每一条能「复制给你的 AI」 | 首页「体检」；侧栏右键「体检…」；工具 › 数据库体检 |
| **备份和恢复** | 危险改动之前自动备份，定期快照；先预览再恢复，可以「撤销这次恢复」 | 首页「备份和恢复」；侧栏右键「备份和恢复…」 |
| **库的说明** | 给表和列写说明、值的含义和术语，自己看，也给 AI 看；只存在本机 | 首页「库的说明」；工具 › 库的说明（⌥⌘I） |
| **在库里查找** | 在一个库的每张表里找一个值；只读 | 侧栏右键「在库里查找…」；工具 › 在库里查找… |
| **AI agent** | 让 Claude Code、Cursor、Codex、Claude Desktop 经 DBCubby 读库；每个连接单独开放，写入要你批准 | 设置 › AI agent；调用记录在 工具 › Agent 活动…（⌥⌘K） |
| **查询编辑器** | 写 SQL 和 MongoDB 查询，有补全；危险语句和生产库要确认 | 文件 › 新建查询（⌘T） |
| **表结构** | 新建表、设计表、ER 图 | 文件 › 新建表… / 设计表 / ER 图 |
| **导入导出** | 导出、导入数据、执行 SQL 文件、转储数据库、生成测试数据 | 文件 › 导出… / 导入数据… / 执行 SQL 文件… / 转储数据库… / 生成测试数据… |
| **对比和快照** | 结构对比、数据对比、保存结构快照 | 工具 › 结构对比… / 数据对比… / 保存结构快照… |
| **服务器和账号** | 服务器状态、用户和权限、定时任务 | 工具 › 服务器状态 / 用户和权限（⌥⌘U） / 定时任务…（⌥⌘J） |
| **术语表** | 常用的数据库术语，点一下有解释 | 显示 › 术语表；首页底部「术语表」 |
| **简单模式** | 简单和完整两种界面，保护一样 | 显示 › 简单模式（⌥⌘0）；设置 › 通用 › 界面 |

Windows 上，这些菜单都在 ☰ 菜单里；快捷键的 ⌘ 换成 Ctrl，⌥⌘ 换成 Alt。简单模式下，工具菜单里没列出来的在「更多」里。

![数据库体检：示例库上的一条建议，展开以后是会怎样、怎么修和依据](assets/health-zh.png)

<a id="quick-start"></a>
## 快速开始

### 下载

到 [Releases](https://github.com/cj-fan-fan/dbcubby/releases/latest) 下载最新版：

| 系统 | 文件 |
| --- | --- |
| Mac（Apple 芯片，macOS 12 或更新） | `DBCubby_<版本>_aarch64.dmg` |
| Windows 11、Windows 10（64 位） | `DBCubby_<版本>_x64-setup.exe` |

没有 Intel Mac 版。Windows 版在 Windows 11 和 Windows 10 上都试过。

那里的其他文件（`.app.tar.gz`、`.minisig`、`latest.json`）是给应用自己更新用的，不用下载。

### 第一次打开会有安全提示

DBCubby 没有买 Apple 和 Windows 的代码签名证书，所以系统会提示“无法验证”。请只从本页的 Releases 下载，每个版本都附了 SHA-256，可以核对。

**Mac**

1. 打开 dmg，把 DBCubby 拖到 Applications，再从“应用程序”里打开。
2. 提示“Apple 无法验证……”时点“完成”，不要点“移到废纸篓”。（macOS 12–14 写的是“无法验证开发者”，点“好”。）
3. 打开“系统设置 › 隐私与安全性”，往下翻到“安全性”（macOS 12 是“系统偏好设置 › 安全性与隐私 › 通用”），点“仍要打开”，输入登录密码，再点一次“仍要打开”。以后就不问了。
4. 保存过密码后，第一次要用它时 macOS 会问能不能读钥匙串：输入 Mac 的登录密码，点“始终允许”。每次更新后会再问一次。

也可以在“终端”里执行这一行，代替第 2、3 步：

```sh
xattr -dr com.apple.quarantine "/Applications/DBCubby.app"
```

**Windows**

1. 用 Edge 下载时，如果提示“很少有人下载”，把鼠标移到这条下载上，点“…”，选“保留”，再点“删除”旁边的箭头，选“仍然保留”。
2. 运行安装包。提示“Windows 已保护你的电脑”时，点“更多信息”，再点“仍要运行”。
3. 如果 Windows 11 开着“智能应用控制”，它可能直接拦下，没有“仍要运行”可点。这时装不了。

### 连上第一个库

1. 第一次打开会问“你熟悉数据库吗？”。选“不太熟”用简单模式，选“熟悉”用完整界面。以后可以在 **设置 › 通用 › 界面** 或 **显示 › 简单模式** 里换。
2. 简单模式的首页有三种连法：
   - **打开项目文件夹…**：选你的项目，DBCubby 列出找到的库，点 **创建 N 个连接**。
   - **或者粘贴一个连接串**：粘贴 `postgres://…`、`mysql://…` 这样的地址，点 **连接**。
   - **用示例库试一试**：建一个小商店库，什么都不用填。
3. 完整界面里用 **文件 › 新建连接…**（⌘N），填地址、端口、用户名和密码，需要时再设置 SSH 或 TLS。

连上以后，首页会问“想做什么？”：问问题、体检、备份和恢复、库的说明。

![简单模式的首页：打开项目文件夹、粘贴连接串，或者用示例库试一试](assets/home-zh.png)

### 怎么更新

**1.18.0 起，在应用里更新。**

- DBCubby 打开以后会看一下有没有新版本，之后每天最多看一次。有新版时，标签栏下面会出现一行提示。
- 想马上看：Mac 在菜单 **DBCubby › 检查更新…**，Windows 在 **☰ › 检查更新…**。
- 先看改了什么，再点 **下载**，下载好以后点 **安装并重新打开**。有没保存的改动、没提交的事务或正在跑的任务，会先问你。
- 也可以选“这次先不装”或“跳过这个版本”。不想让它自动看，在 **设置 › 通用 › 更新** 里关掉。
- 下载的文件带作者的签名，DBCubby 核对过才会安装。
- Mac 上要先把 DBCubby 放在“应用程序”文件夹里，不能直接在 dmg 里更新。
- 自己从源码编译的版本不检查更新，「关于」里写着「自己编译」，见[从源码运行](#from-source)。

**1.17.0 和更早的版本没有这个功能，要手动装一次。** 先退出 DBCubby，再下载新版：

- Mac：打开 dmg，把 DBCubby 拖到 Applications，选“替换”。
- Windows：运行新的安装包，不用先卸载旧版。
- AI 工具（Claude Code、Cursor 等）不用先关，但装完要重新打开一次。以后更新就不用了。

连接、密码、设置和备份都留着。

### 核对下载的文件

把结果和 Releases 里 `SHA256SUMS.txt` 写的比一下：

```sh
# Mac
shasum -a 256 ~/Downloads/DBCubby_<版本>_aarch64.dmg
# Windows（PowerShell）
Get-FileHash "$HOME\Downloads\DBCubby_<版本>_x64-setup.exe"
```

<a id="architecture"></a>
## 运行架构

```mermaid
flowchart LR
    App["DBCubby 应用<br/>Tauri 2 · Rust · React"]
    DB[("你的数据库<br/>MySQL · PostgreSQL · SQLite<br/>MongoDB · Redis")]
    Secrets[("密码<br/>Mac：钥匙串<br/>Windows：加密文件 + 凭据管理器")]
    Local[("本机的数据文件夹<br/>连接 · 历史 · 说明 · 加密的备份")]
    Tools["AI 工具<br/>Claude Code · Cursor · Codex · Claude Desktop"]
    AI["你设置的 AI 服务<br/>本机 Claude Code · Claude API · OpenAI 兼容接口"]
    GH["GitHub Releases<br/>安装包和更新文件"]

    App -->|"直连 · SSH 隧道 · TLS"| DB
    App --- Secrets
    App --- Local
    Tools -->|"MCP：db-client --mcp<br/>只在这台电脑上 · 只用你开放的连接"| App
    App -->|"问答 · AI 写查询<br/>默认只发结构和说明"| AI
    App -->|"读 latest.json · 核对签名"| GH
```

### 各部分的职责

| 部分 | 负责什么 |
| --- | --- |
| **DBCubby 应用** | 界面、连接数据库、执行查询、备份和恢复。数据库连接只在应用里建立 |
| **你的数据库** | DBCubby 直接连，也可以经 SSH 隧道或 TLS。DBCubby 自己的说明、备份和历史都存在本机，不存进你的库 |
| **密码** | Mac 存在钥匙串里，所有密码在一项里；Windows 用 AES-256-GCM 加密存在 `secrets.dbcs`，主密钥在 Windows 凭据管理器里 |
| **本机的数据文件夹** | 连接配置（不含密码）、查询历史、收藏、说明、体检结果和备份；备份用 AES-256-GCM 加密 |
| **AI 工具** | 经 `db-client --mcp` 连到 DBCubby（Mac 是 Unix socket，Windows 是命名管道），只有这台电脑上的当前用户能连；拿不到密码，只能用你开放的连接 |
| **AI 服务** | 只在你用问答、AI 写查询这些功能时才连；发什么由每个连接的设置决定 |
| **GitHub Releases** | 放安装包和更新文件。检查更新只读一个公开的 `latest.json`，安装前核对作者的签名 |

<a id="walkthroughs"></a>
## 从三个使用流程开始

### A. 连上你的项目

1. 在简单模式的首页点「打开项目文件夹…」，选项目的文件夹。
2. DBCubby 只读配置文件（`.env`、Prisma、Drizzle、Supabase、Knex、Django、Rails 的配置和 SQLite 文件），列出找到的库。`.env` 里和数据库无关的行读到就丢，不存。
3. 看一下每个库是不是生产库。拿不准的已经按生产库处理，写了理由，可以改。
4. 点「创建 N 个连接」。密码直接存进钥匙串（Windows 是加密文件），界面上看不到。
5. 以后再打开这个项目，地址或密码变了会问你要不要更新，不会悄悄改。

Turso / libSQL、Firebase、Cloudflare D1、SQL Server 暂不支持；CockroachDB 按 PostgreSQL 连。

### B. 用一句话提问

1. 选好连接，在首页点「问问题」，或者在侧栏右键连接，选「问答…」。
2. 输入问题，比如“2023 年每类商品卖了多少钱？”。
3. AI 写查询，DBCubby 只读执行。结论里的数字是应用从结果里填的，不是 AI 写的。
4. 看「我是这样理解的」，哪条不对就改，改完重问。「怎么查的」里是查询语句，可以复制，也可以在查询页打开。
5. 接着问点「追问」，换个话题点「新问题」。

默认只发结构和说明，AI 看不到结果。要让 AI 看结果，先在连接上打开，再点「让 AI 看结果」；生产库从不发。会改数据的问题不执行；生产库上读的问题也要你点「运行」。

![问答：一句结论、结果表格和“我是这样理解的”](assets/ask-zh.png)

### C. 改数据之前自动备份

1. 在表格工具栏点「编辑」，改几个值，点「保存」。
2. 确认框里会多一行“改之前会先备份 … 里要改的行”。备份写完、读回核对过才执行；备份失败就不执行，除非你选「不备份，继续」。
3. 改错了：在侧栏右键连接，选「备份和恢复…」，找到改之前的那份备份，先看预览，再恢复。
4. 恢复之前会先备份当前的样子；恢复完可以「撤销这次恢复」。
5. 应用开着时，新连接默认每天拍一份快照，留 7 份。

![简单模式下看数据：默认只看，外键旁边写出关联的是谁，状态显示成人话](assets/table-zh.png)

<a id="security"></a>
## 数据与安全边界

### 数据在哪里

连接、密码、查询历史和备份都存在你自己的电脑上。用 AI 功能时，内容会发给你自己设置的 AI 服务。检查更新只从 GitHub 读一个公开的文件，请求里没有关于你和这台电脑的内容；和打开网页一样，GitHub 看得到你的 IP 地址。

| 内容 | Mac | Windows |
| --- | --- | --- |
| 连接配置（不含密码）、历史、收藏、说明、设置、备份 | `~/Library/Application Support/dev.dbclient.desktop/` | `%LOCALAPPDATA%\dev.dbclient.desktop\` |
| 密码 | 钥匙串里名为 `dev.dbclient.desktop` 的一项 | 上面目录里加密的 `secrets.dbcs`，主密钥在凭据管理器里 |
| 应用本身 | `/Applications/DBCubby.app` | `%LOCALAPPDATA%\DBCubby\` |

### 发给 AI 的内容

- 每个连接有三档：「不发」「只发结构和说明」（默认）「可以发样本数据」。生产连接最多「只发结构和说明」。
- 主机、端口、用户名、密码、连接串从不发出去。
- 「发送内容预览」能看到这一次要发出去的全部内容。
- 可以给连接勾上「只用本机或局域网模型」。

### AI 工具（MCP）

- 默认关着，在 **设置 › AI agent** 里打开「允许 AI agent 访问」才会开。
- 每个连接默认「不开放」，可以选「只看结构」「只读查询」「读写」；生产连接最多「只读查询」。
- 写入要你在弹窗里批准，2 分钟没答复算拒绝。
- 每次调用都记在「Agent 活动」里；状态栏可以「暂停所有 agent 访问」。
- 账号的口令哈希、别的会话正在执行的语句原文、PostgreSQL 设置里可能放着口令的那些，AI 工具都读不到；MongoDB 自己用的 admin、local、config 库也不读。
- 批准窗口出来以前，修改只在撤得回来时才试跑一遍（比如 MariaDB 的序列撤不回来，就不试跑），你拒绝了，库里什么都不变。Redis 模块的命令，只有 DBCubby 认得是只读的才不用批准。
- 生产库建议只开「只读查询」，再用「一键创建只读账号…」给 AI 工具配一个专用的只读账号。

### 只读和备份

- 问答、体检、在库里查找都只读。只读靠数据库自己的机制（只读事务、只读打开）保证，不只靠检查语句。
- 体检抽样到的值只在内存里判断，不显示、不保存、不发出去。
- 备份存在本机，用 AES-256-GCM 加密；默认最多占 2 GB，可以在 **设置 › 备份** 里改。
- 这个功能只能在事后发现、在事后恢复，拦不住 AI 或脚本绕开 DBCubby 直接改库。

<a id="status"></a>
## 实现边界与路线图

### 已经做了

| 范围 | 现状 |
| --- | --- |
| 数据库 | MySQL、PostgreSQL、SQLite、MongoDB、Redis；也能连 MariaDB |
| 连接方式 | 直连、SSH 隧道、TLS；PgBouncer 这类事务模式的连接池 |
| 系统 | Mac（Apple 芯片，macOS 12 或更新）、Windows 11 和 Windows 10（64 位） |
| 界面 | 简单模式和完整界面；中文和英文 |
| AI | 问答、AI 写查询、解释语句、为什么慢、出错了帮我改、AI 补说明；AI 工具经 MCP 读库（2.0.0 起也能读 MariaDB 10.11 到 13.x），写入要批准 |
| 安全网 | 改之前备份、定期快照、预览后恢复、撤销恢复、发现外面的改动 |
| 更新 | 1.18.0 起在应用里更新，核对签名以后才安装 |
| 源码 | 2.0.0 起公开，采用 GPL-3.0。自己编译的版本不检查更新，「关于」里写着「自己编译」 |
| 开源组件 | DBCubby 和每个第三方组件的许可都能在应用里看：Mac 在「帮助 › 开源组件」，Windows 在「关于」里的「开源组件」 |

### 没有做的

| 范围 | 现状 |
| --- | --- |
| Intel Mac | 没有这个版本 |
| MariaDB 上的问答 | 还不能提问，要等以后的版本。AI 工具可以读 MariaDB 10.11 到 13.x 的结构和数据；更早的版本请先升级服务器，14 及以后的大版本还没试过，等 DBCubby 更新 |
| Redis 上的问答和 AI 写查询 | 还不支持 |
| TiDB、PlanetScale 这类“像 MySQL”的服务器 | 可以照常连接和查询；AI 工具和问答不读它们的结构和数据 |
| Turso / libSQL、Firebase、Cloudflare D1、SQL Server | 暂不支持；CockroachDB 按 PostgreSQL 连 |
| 时间点恢复（PITR）、云端备份、恢复到另一种数据库 | 不做 |
| 拦住绕开 DBCubby 的改动 | 做不到，只能事后发现、用备份恢复 |
| 代码签名证书 | 没有买，第一次打开会有安全提示 |

<a id="from-source"></a>
## 从源码运行

下面的步骤在 Apple 芯片的 Mac 上核对过。Windows 版怎么编译，见 [docs/windows.md](docs/windows.md)。

### 1. 准备环境

| 依赖 | 要求 | 用来做什么 |
| --- | --- | --- |
| macOS | 12 或更新，Apple 芯片 | 编译、运行和打包 Mac 版 |
| Xcode 命令行工具 | 装好就行，不需要完整的 Xcode | 编译 Rust 和系统相关的部分 |
| Node.js / npm | Node.js 22（22.12 或更新）、24 或 26 | 前端、Tauri CLI、前端测试 |
| Rust | stable，至少 1.100 | 后端 |
| Git | 较新的版本即可 | 取得源码；编译时读最后一次提交的编号和日期，显示在“关于”里 |
| Docker | 可选 | 只有数据库集成测试要用 |

Node.js 从 [nodejs.org](https://nodejs.org/) 装，Rust 按 [rustup.rs](https://rustup.rs/) 的说明装。装好以后看一下：

```sh
xcode-select -p     # 打印出一个路径，就是装好了 Xcode 命令行工具
node --version      # v22.12 或更新的 v22，或者 v24、v26
rustc --version     # 1.100 或更新
```

Rust 比 1.100 旧的话，先运行 `rustup update stable`。

### 2. 取得源码，安装依赖

```sh
git clone https://github.com/cj-fan-fan/dbcubby.git
cd dbcubby
npm ci
```

Tauri CLI 是 npm 的开发依赖，`npm ci` 会一起装好，不用 `cargo install`。Rust 的依赖在第一次编译时下载。

### 3. 运行开发版

```sh
npm run tauri dev
```

- 它先启动前端的开发服务器（`http://localhost:1420`），再编译、打开应用。第一次编译 Rust 要几分钟。
- 开发版的数据在 `~/Library/Application Support/dev.dbclient.desktop.dev/`。密码存在那里一个只有你自己能读的 `passwords.json` 里，不进钥匙串。
- 连接列表 `connections.json` 和装好的 DBCubby 用的是同一个文件，在 `~/Library/Application Support/dev.dbclient.desktop/`。想完全分开，就在启动前把环境变量 `DBCLIENT_DEV_DATA_ROOT` 设成一个空文件夹，开发版会把连接列表和数据都放在那下面。
- 想马上有数据看：在简单模式的首页点「用示例库试一试」，或者用 **文件 › 新建连接…** 选 SQLite，打开 `examples/sample.sqlite`。
- 开发版里「添加到 Claude Code…」是灰的，免得把 `target/debug` 里的程序路径写进你的 Claude Code 配置。

### 4. 打包

```sh
APPLE_SIGNING_IDENTITY=- npm run tauri build
```

- 打出来的是 `src-tauri/target/release/bundle/macos/DBCubby.app`，用临时（ad-hoc）签名。
- 不加 `APPLE_SIGNING_IDENTITY=-` 时，脚本会去钥匙串里找第一个 “Apple Development” 证书来签名，证书上的名字会留在包里。
- 这样打的包里还留着打包那台电脑上的文件夹路径（`/Users/<账户名>/…`，出错信息里带着源码文件的位置）。自己用没关系；要给别人用，先知道这一点。
- 自己打的包和正式版的标识一样（`dev.dbclient.desktop`），用的是同一个数据文件夹和同一项钥匙串。每打一次新包，第一次读钥匙串时都会再问一次。
- 自己打的包在「关于」里写着「自己编译」，不检查更新，也不会被正式版的更新换掉。要新版本，拉下新代码再编一次，或者到 [Releases](https://github.com/cj-fan-fan/dbcubby/releases) 下载正式版。改过数据格式的版本，请用别的标识，或者开发时设 `DBCLIENT_DEV_DATA_ROOT`，免得写出正式版读不了的文件。
- 正式发布用的 dmg 和更新包怎么做、怎么签名，见 [docs/release-steps.md](docs/release-steps.md)。

<a id="development"></a>
## 开发与验证

### 提交之前

```sh
npm run build       # TypeScript 类型检查 + 前端打包
npm test            # 前端单元测试（vitest）
cd src-tauri
cargo test          # Rust 单元测试，加上用 examples/sample.sqlite 的端到端测试
cargo clippy --all-targets -- -D warnings
```

- 这四条不需要另外准备数据库：没设下面那些环境变量时，PostgreSQL、MySQL、MongoDB、Redis 的那部分会跳过，只跑 SQLite 的。
- 还有一个默认不跑的测试 `keychain_roundtrip`，会读写登录钥匙串（服务名 `dev.dbclient.desktop.test`，测试项会自己删掉）。只在改了钥匙串那部分代码时才需要。

### 数据库集成测试（可选）

设了对应的环境变量，才会跑那一种库的测试。测试会在库里建带固定前缀的表、库或 key（比如 `n114_…`），跑完删掉。请用专门的测试库，不要指向有真实数据的库。

| 要测的 | 环境变量 | 测试库（`docker-compose.yml` 里的服务） |
| --- | --- | --- |
| PostgreSQL | `TEST_PG_URL` | `postgres` |
| MySQL | `TEST_MYSQL_URL`；建触发器、锁表的那几条还要 `TEST_MYSQL_ROOT_URL` | `mysql` |
| MongoDB | `TEST_MONGO_URL` | `mongodb` |
| Redis | `TEST_REDIS_URL`；集群 `TEST_REDIS_CLUSTER`，哨兵 `TEST_REDIS_SENTINEL`，ACL 文件 `TEST_REDIS_ACLFILE_URL` | `redis`、`redis-cluster`、`redis-sentinel`、`redis-aclfile` |
| 事务模式连接池 | `TEST_PGBOUNCER_URL` | `pgbouncer` |
| 模拟 Supabase 的 PostgreSQL | `TEST_SUPA_PG_URL` | `supabase-pg` |
| SSH 隧道和 TLS | `TEST_SSH`、`TEST_SSH_JUMP`、`TEST_TLS`、`TEST_SECRETS_DIR` | 另一个文件 `docker-compose.ssh-tls.yml`；证书和密钥用 `scripts/gen-test-secrets.sh` 生成 |
| MariaDB、MySQL 5.7 / 8.0 / 9.x、MongoDB 4.4 / 7、带模块的 Redis 等 | `TEST_MARIADB_URL`、`TEST_MYSQL57_URL` 等，全部变量见 [docs/development.md 的「只有 Docker 时怎么跑」](docs/development.md#只有-docker-时怎么跑) | 自己用 `docker run` 起的容器，例子在同一节 |

列出两个 compose 文件里所有的服务：

```sh
docker compose -f docker-compose.yml -f docker-compose.ssh-tls.yml config --services
```

每个变量要什么样的地址和权限、哪些可以不设、对应哪些测试文件，见 [docs/development.md](docs/development.md) 和 `docker-compose.yml` 开头的说明。

<a id="layout"></a>
## 仓库导览

```text
dbcubby/
├── src/                     # 前端：React + TypeScript
│   ├── App.tsx              # 界面入口
│   ├── components/          # 各功能的界面：表格、编辑器、问答、体检、备份、设置……
│   ├── lib/                 # 调用后端的接口，和不带界面的规则（核对 SQL、显示规则等）
│   ├── stores/              # 界面状态（Zustand）
│   └── i18n/                # 中文、英文，以及 Windows 上的说法
├── src-tauri/               # 后端：Rust + Tauri 2
│   ├── src/lib.rs           # 应用入口：状态、菜单、命令注册
│   ├── src/drivers/         # 五种数据库的连接和查询
│   ├── src/agent/           # AI 工具（MCP）的通道、权限和审批
│   ├── src/backup/          # 改之前备份、快照和恢复
│   ├── src/qa/ health/ find/ notes/   # 问答、体检、在库里查找、库的说明
│   ├── src/platform/        # 只和系统有关的代码（Mac、Windows）
│   ├── src/update/          # 应用内更新
│   ├── tests/               # 集成测试；fixtures/ 里是测试用的样例项目
│   └── tauri.conf.json      # 名字、版本、标识和打包设置
├── docs/                    # 设计、安装、发布和各功能的说明
├── examples/                # 示例库 sample.sqlite 和各种库的建库脚本
├── docker/                  # 测试库的配置，和 docker-compose*.yml 一起用
├── scripts/                 # 打包、发布、兼容性和更新测试的脚本
├── tools/update-signer/     # 发布时给更新签名的小工具
└── assets/                  # 首页的图和图标原稿
```

`node_modules/`、`dist/` 和 `src-tauri/target/` 是装依赖和编译时生成的，不提交。

<a id="documentation"></a>
## 文档索引

| 主题 | 文档 |
| --- | --- |
| 安装、更新、数据在哪、怎么彻底删除 | [docs/install.md](docs/install.md) |
| 每种库、每个功能做到了哪一步 | [docs/features.md](docs/features.md) |
| AI 工具连库：怎么连、安全模型和已知限制；库的说明；AI 写查询 | [docs/agent.md](docs/agent.md) |
| 启动、内存、大小 | [docs/performance.md](docs/performance.md) |
| 架构和目录 | [docs/architecture.md](docs/architecture.md) |
| Windows 版 | [docs/windows.md](docs/windows.md) |
| 简单模式 | [docs/novice.md](docs/novice.md) |
| 问答 | [docs/qa.md](docs/qa.md) |
| 数据库体检 | [docs/health.md](docs/health.md) |
| 备份和恢复 | [docs/backup.md](docs/backup.md) |
| 在库里查找 | [docs/find.md](docs/find.md) |
| 连上你的项目：读哪些文件，各家托管数据库的规则 | [docs/providers.md](docs/providers.md) |
| 界面用词（中英对照） | [docs/i18n-glossary.md](docs/i18n-glossary.md) |
| 全部测试、测试库、打包和签名 | [docs/development.md](docs/development.md) |
| 参与开发 | [CONTRIBUTING.md](CONTRIBUTING.md) |
| 报告安全问题 | [SECURITY.md](SECURITY.md) |
| 怎么发一个版本 | [docs/release-steps.md](docs/release-steps.md) |
| 每个版本改了什么 | [docs/CHANGELOG.md](docs/CHANGELOG.md) |

<a id="contributing"></a>
## 协作开发

- 改动之前，先读 [docs/architecture.md](docs/architecture.md) 和对应功能的文档。
- 界面上的每一句话都要写中文和英文两份：前端在 `src/i18n/zh`、`src/i18n/en`，后端在 `src-tauri/src/i18n/msg/`。提到访达、钥匙串这类 Mac 上的说法时，还要在 `src/i18n/win/` 里写 Windows 的说法；漏了的话，`npm test` 和 `cargo test` 会失败。用词见 [docs/i18n-glossary.md](docs/i18n-glossary.md)。
- 只和系统有关的代码放在 `src-tauri/src/platform/`，别处调用它，不另写按系统区分的代码。
- 提交前跑一遍「提交之前」那四条。
- 示例和测试只用编造的数据，不放真实的连接、密码和 key。
- 问题和建议请到 [Issues](https://github.com/cj-fan-fan/dbcubby/issues)。Issues 是公开的，请不要贴密码、连接地址或真实数据。

<a id="license"></a>
## 许可

DBCubby 的源码采用 [GPL-3.0](LICENSE)（只限第 3 版）。另外两个文件：

- [TRADEMARKS.md](TRADEMARKS.md)：“DBCubby”这个名字和小熊图标作为商标，不随许可授权（GPL 第 7 条第 e 项）。改过的版本要给别人用，请换一个名字和图标。代码本身的授权不受影响。
- [LICENSE-WEBVIEW2.md](LICENSE-WEBVIEW2.md)：按 GPL 第 7 条给出的一条额外许可，允许和微软的 WebView2Loader 一起发布。Windows 安装包里带着它，微软只提供编译好的版本。

<a id="faq"></a>
## 常见问题

<details>
<summary><strong>每次更新以后，Mac 又问能不能读钥匙串</strong></summary>

这是正常的。DBCubby 没有付费的签名证书，每个新版本在 macOS 看来都是另一个程序。所有密码都在钥匙串的同一项里，所以每个版本只问一次：输入 Mac 的登录密码，点“始终允许”。

</details>

<details>
<summary><strong>不设置 AI 能用吗？</strong></summary>

能。看数据、查询、体检、备份和恢复、库的说明、核对 SQL 都不用 AI。问答和 AI 写查询要先在 **设置 › AI** 里选一个来源：本机 Claude Code、Claude API 或 OpenAI 兼容接口。

</details>

<details>
<summary><strong>能用本机的模型吗？</strong></summary>

能。在 **设置 › AI** 里选「OpenAI 兼容接口」，填 Ollama、LM Studio 这类服务的地址（默认 `http://localhost:11434/v1`）和模型名。连接上还可以勾「只用本机或局域网模型」。

</details>

<details>
<summary><strong>怎么让 Claude Code、Cursor 用 DBCubby 读库？</strong></summary>

先把 DBCubby 放在“应用程序”文件夹里再打开。到 **设置 › AI agent**，打开「允许 AI agent 访问」，给要用的连接选级别，再点「添加到 Claude Code…」。Cursor、Codex、Claude Desktop 在设置页有可以直接复制的配置。

</details>

<details>
<summary><strong>简单模式会少一些保护吗？</strong></summary>

不会。危险语句确认、生产库确认、改之前备份、只读规则和 AI 工具的限制，两种界面完全一样。简单模式只是把入口变少、话说得更白。

</details>

<details>
<summary><strong>生产库会不会被误改？</strong></summary>

标成生产的连接，改数据前要多确认一次，有的还要输入库名。AI 工具在生产库上最多只读，问答的结果从不发给 AI，读的问题也要你点「运行」。

</details>

<details>
<summary><strong>以前装过 DB Client</strong></summary>

DB Client 从 1.15.1 起改名为 DBCubby，数据都不变。先退出旧的，装上新的，到 **设置 › AI agent** 把登记着旧路径的 AI 工具更新一下，旧应用自己删。

</details>

<a id="report"></a>
## 遇到问题

在应用里打开“报告问题…”（Mac 在“帮助”菜单，Windows 在 ☰ 菜单）生成一份诊断文件，看过以后附到 [Issues](https://github.com/cj-fan-fan/dbcubby/issues)。Issues 是公开的，请不要贴密码、连接地址或真实数据。

### 使用的开源组件

感谢 [Tauri](https://github.com/tauri-apps/tauri)、[React](https://github.com/facebook/react)、[CodeMirror](https://github.com/codemirror/dev)、[Glide Data Grid](https://github.com/glideapps/glide-data-grid)、[Radix UI](https://github.com/radix-ui/primitives)、[Tailwind CSS](https://github.com/tailwindlabs/tailwindcss)、[Zustand](https://github.com/pmndrs/zustand)、[Lucide](https://github.com/lucide-icons/lucide)、[Tokio](https://github.com/tokio-rs/tokio)、[rusqlite](https://github.com/rusqlite/rusqlite)、[rust-postgres](https://github.com/sfackler/rust-postgres)、[mysql_async](https://github.com/blackbeam/mysql_async)、[MongoDB Rust Driver](https://github.com/mongodb/mongo-rust-driver)、[redis-rs](https://github.com/redis-rs/redis-rs)、[russh](https://github.com/Eugeny/russh)、[rustls](https://github.com/rustls/rustls) 和 [MCP Rust SDK](https://github.com/modelcontextprotocol/rust-sdk) 等项目。依赖的版本以 `package-lock.json` 和 `src-tauri/Cargo.lock` 为准，第三方组件遵循各自的许可，原文都在 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) 里，每个版本的下载页也附了一份。应用里也能看：Mac 在「帮助 › 开源组件」，Windows 在「关于」里的「开源组件」。

[返回顶部](#top)
