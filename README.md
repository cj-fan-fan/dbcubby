# DBCubby

[中文](#中文) · [English](#english)

## 中文

又轻又快的数据库客户端，支持 MySQL、PostgreSQL、SQLite、MongoDB 和 Redis。不熟悉数据库可以用简单模式，熟悉的用完整界面。界面有中文和英文。

MariaDB 上，AI 工具暂时不能读结构和数据，问答也暂时不能提问；批准后的写入照常。

### 下载

到 [Releases](https://github.com/cj-fan-fan/dbcubby/releases/latest) 下载最新版：

| 系统 | 文件 |
| --- | --- |
| Mac（Apple 芯片，macOS 12 或更新） | `DBCubby_<版本>_aarch64.dmg` |
| Windows 11、Windows 10（64 位） | `DBCubby_<版本>_x64-setup.exe` |

没有 Intel Mac 版。Windows 版只在 Windows 11 上试过，还没有在 Windows 10 上试过。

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

### 怎么更新

**1.18.0 起，在应用里更新。**

- DBCubby 打开以后会看一下有没有新版本，之后每天最多看一次。有新版时，标签栏下面会出现一行提示。
- 想马上看：Mac 在菜单 **DBCubby › 检查更新…**，Windows 在 **☰ › 检查更新…**。
- 先看改了什么，再点 **下载**，下载好以后点 **安装并重新打开**。有没保存的改动、没提交的事务或正在跑的任务，会先问你。
- 也可以选“这次先不装”或“跳过这个版本”。不想让它自动看，在 **设置 › 通用 › 更新** 里关掉。
- 下载的文件带作者的签名，DBCubby 核对过才会安装。
- Mac 上要先把 DBCubby 放在“应用程序”文件夹里，不能直接在 dmg 里更新。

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

### 数据在哪里

连接、密码、查询历史和备份都存在你自己的电脑上。用 AI 功能时，内容会发给你自己设置的 AI 服务。检查更新只从 GitHub 读一个公开的文件，请求里没有关于你和这台电脑的内容；和打开网页一样，GitHub 看得到你的 IP 地址。

### 遇到问题

在应用里打开“报告问题…”（Mac 在“帮助”菜单，Windows 在 ☰ 菜单）生成一份诊断文件，看过以后附到 [Issues](https://github.com/cj-fan-fan/dbcubby/issues)。Issues 是公开的，请不要贴密码、连接地址或真实数据。

这个仓库只放安装包和说明，不放源码。

---

## English

A light, fast database client for MySQL, PostgreSQL, SQLite, MongoDB and Redis. Use simple mode if you are new to databases, or the full interface if you are not. Available in Chinese and English.

On MariaDB, AI tools can't read structure or data for now, and Ask can't take questions there yet; approved writes work as usual.

### Download

Get the latest version from [Releases](https://github.com/cj-fan-fan/dbcubby/releases/latest):

| System | File |
| --- | --- |
| Mac (Apple silicon, macOS 12 or later) | `DBCubby_<version>_aarch64.dmg` |
| Windows 11 or Windows 10 (64-bit) | `DBCubby_<version>_x64-setup.exe` |

There is no version for Intel Macs. The Windows version has been tried on Windows 11 only, not on Windows 10 yet.

The other files there (`.app.tar.gz`, `.minisig`, `latest.json`) are what the app updates itself from. You don't need them.

### Security prompts the first time you open it

DBCubby isn't signed with a paid Apple or Windows certificate, so your system will say it can't verify the app. Download it only from Releases on this page. Each version comes with its SHA-256 so you can check the file.

**Mac**

1. Open the dmg, drag DBCubby to Applications, then open it from Applications.
2. If you see “Apple could not verify…”, click Done. Don't click Move to Trash. (macOS 12–14 says the developer cannot be verified; click OK.)
3. Open System Settings › Privacy & Security, scroll down to Security (on macOS 12: System Preferences › Security & Privacy › General), click Open Anyway, enter your login password, then click Open Anyway again. It won't ask after that.
4. Once you have saved a password, macOS asks whether DBCubby may read the Keychain the first time it's needed: enter your Mac login password and click Always Allow. It asks once more after each update.

Or run this in Terminal instead of steps 2 and 3:

```sh
xattr -dr com.apple.quarantine "/Applications/DBCubby.app"
```

**Windows**

1. If Edge says the file “isn't commonly downloaded”, move the pointer over the download, click …, choose Keep, then click the arrow next to Delete and choose Keep anyway.
2. Run the installer. If you see “Windows protected your PC”, click More info, then Run anyway.
3. If Smart App Control is on in Windows 11, it may block the installer with no Run anyway button. DBCubby can't be installed then.

### Updating

**From 1.18.0 on, update inside the app.**

- DBCubby looks for a new version after it opens, then at most once a day. When there is one, a line appears under the tabs.
- To look right away: **DBCubby › Check for Updates…** on a Mac, **☰ › Check for Updates…** on Windows.
- Read what's new, click **Download**, and when that's done click **Install and Reopen**. If there are unsaved changes, open transactions or running tasks, you're asked first.
- You can also choose Not This Time or Skip This Version. To stop it looking by itself, turn that off in **Settings › General › Updates**.
- The downloaded file carries the author's signature, and DBCubby only installs it after checking that.
- On a Mac, DBCubby has to be in the Applications folder first. It can't be updated inside the dmg.

**1.17.0 and earlier don't have this, so install the new version by hand once.** Quit DBCubby (on Windows: exit it), then download the new version:

- Mac: open the dmg, drag DBCubby to Applications and choose Replace.
- Windows: run the new installer. You don't have to uninstall the old version first.
- AI tools (Claude Code, Cursor and others) can stay open, but open them again once afterwards. Later updates don't need that.

Your connections, passwords, settings and backups stay.

### Check your download

Compare the result with `SHA256SUMS.txt` in Releases:

```sh
# Mac
shasum -a 256 ~/Downloads/DBCubby_<version>_aarch64.dmg
# Windows (PowerShell)
Get-FileHash "$HOME\Downloads\DBCubby_<version>_x64-setup.exe"
```

### Where your data is

Connections, passwords, query history and backups stay on your computer. When you use an AI feature, its content goes to the AI service you set up. Checking for updates only reads one public file from GitHub, and the request says nothing about you or this computer; as with any web page, GitHub can see your IP address.

### Reporting a problem

In the app, open Report a Problem… (in the Help menu on a Mac, in the ☰ menu on Windows) to make a diagnostic file, read it, then attach it to an [issue](https://github.com/cj-fan-fan/dbcubby/issues). Issues are public, so don't post passwords, connection addresses or real data.

This repository has installers and instructions only, not source code.
