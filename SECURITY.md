<a id="中文"></a>

**中文** | [English](#english)

# 安全问题怎么报告

DBCubby 管着数据库的连接和密码，还能让 AI 工具读写数据库，所以安全问题我们会优先处理。

## 怎么报告

请用 GitHub 的私密报告：打开这个仓库的 **Security** 页，点 **Report a vulnerability**，填好提交。只有你和维护者看得到。

- **不要开公开的 Issue**，也不要在 Pull Request、讨论里写细节。
- 看不到 **Report a vulnerability** 按钮时，开一个 Issue，只写“有一个安全问题想私下报告”，不写任何细节，我们会回复你怎么联系。
- 写清楚：DBCubby 的版本和构建编号（在「关于」里）、系统、数据库种类和版本、怎么重现、你看到了什么、可能造成什么后果。
- 不要附真实的密码、连接地址、key 或数据。需要例子时，用编造的值或者本机的测试库。
- **帮助 › 报告问题…**（Windows 在 **☰** 菜单）生成的诊断文件，看过再附。

我们会尽快回复，确认以后修好，在新版本里发出去，并在更新记录里写明修好了什么、谁会受影响。你愿意的话，我们会在更新记录里感谢你。修好的版本发出去以前，请先不要公开细节。

## 哪些算安全问题

比如：

- 密码、key、连接信息离开了它该在的地方：写进日志、诊断文件、发给 AI 的内容，或者被别的程序不经询问读到。
- AI 工具（MCP）绕过了设置：越过了连接的开放程度、写入不经批准、读到了敏感列或不该读的库。
- 只读的功能（问答、体检、在库里查找）改了数据库。
- 应用内更新装上了没有正确签名的文件，或者被换成了别的程序。
- 打开一个文件、一个项目文件夹，或者连上一个不可信的数据库服务器，就能让 DBCubby 执行别的命令、读写不相干的文件。
- 备份、快照、恢复弄坏或者弄丢了数据。

## 哪些不算

- 各功能文档里已经写明的限制，比如“备份只能在事后发现、事后恢复，拦不住绕开 DBCubby 直接改库的程序”。AI 工具这边的已知限制在 [docs/agent.md](docs/agent.md) 的「安全模型」里，每一条写了保护到哪里、要完全挡住该怎么设置。
- 需要先拿到你电脑的登录权限、或者你自己主动关掉保护的情况。
- 别人改过的版本（请找改它的人）。没有改过、自己编译的版本照样算。

## 支持哪些版本

只修最新的版本。修好的问题通过应用内更新发出去（1.18.0 起有这个功能；更早的版本要手动装一次新版）。

## 下载的文件和更新

- 只从这个仓库的 [Releases](https://github.com/cj-fan-fan/dbcubby/releases) 下载。每个版本都附了 `SHA256SUMS.txt`，怎么核对见首页的[「快速开始」](README.md#quick-start)。
- 应用内更新下载的文件都带作者的签名（minisign），DBCubby 核对过才会安装。签名用的密钥只在维护者自己的电脑上，不放在 GitHub 或任何自动化服务里。
- 自己编译的版本不检查更新，也不会被正式版的更新换掉。

---

<a id="english"></a>

[中文](#中文) | **English**

# Reporting a security problem

DBCubby holds database connections and passwords, and can let AI tools read and change databases, so security problems come first.

## How to report

Please use GitHub's private reporting: open this repository's **Security** tab, click **Report a vulnerability**, fill it in and submit. Only you and the maintainers can see it.

- **Don't open a public issue**, and don't put details in a pull request or a discussion.
- If there is no **Report a vulnerability** button, open an issue that only says you have a security problem to report privately, without any details, and we'll reply with a way to reach us.
- Please include: the DBCubby version and build number (in About), the operating system, the kind and version of the database, how to reproduce it, what you saw, and what could come of it.
- Don't attach real passwords, connection strings, keys or data. Where an example is needed, use made-up values or a local test database.
- Look through the diagnostics file made by **Help › Report a Problem…** (on Windows in the **☰** menu) before attaching it.

We'll reply as soon as we can, fix what we can confirm, ship the fix in a new version, and say in the changelog what was fixed and who is affected. If you like, the changelog will thank you. Please keep the details to yourself until the fixed version is out.

## What counts

For example:

- Passwords, keys or connection details ending up where they shouldn't: in a log, a diagnostics file, what is sent to an AI service, or readable by another program without asking.
- AI tools (MCP) getting around the settings: past a connection's access level, writing without approval, reading sensitive columns or databases they shouldn't.
- A read-only feature (Ask, Health Check, Find in Database) changing a database.
- An in-app update installing a file that isn't properly signed, or being swapped for another program.
- Opening a file or a project folder, or connecting to an untrusted database server, making DBCubby run other commands or read or write unrelated files.
- Backups, snapshots or restores damaging or losing data.

## What doesn't

- Limits already written down in the documentation of a feature, such as "backups find and undo changes afterwards; they can't stop a program that changes the database without going through DBCubby". The known limits on the AI tools' side are in the security model of [docs/agent.md](docs/agent.md) (in Chinese); each says how far the protection goes and what to set up to block it completely.
- Cases that need someone already logged in to your computer, or you turning a protection off yourself.
- Versions changed by someone else (please contact whoever changed them). A self-built version without changes counts.

## Supported versions

Only the latest version is fixed. Fixes are shipped through the in-app update (from 1.18.0 on; older versions need the new version installed once by hand).

## Downloads and updates

- Download only from this repository's [Releases](https://github.com/cj-fan-fan/dbcubby/releases). Each version comes with `SHA256SUMS.txt`; how to check a file is on the front page under [Quick start](README.en.md#quick-start).
- What the in-app update downloads is signed by the author (minisign), and DBCubby checks the signature before installing. The signing key is only on the maintainer's own computer, never on GitHub or any automated service.
- A self-built version doesn't look for updates and isn't replaced by an official update.
