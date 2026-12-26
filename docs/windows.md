# Windows 版

和 Mac 版是同一份代码、同一个版本号、全部功能，中文和英文都有。支持 Windows 10 / 11 的 64 位（x64）。

**现在的状态（2026-12-20）：1.16.0 是第一个 Windows 版。** 在 Windows 11 ARM64 的虚拟机里模拟运行过 x64 版：界面、SQLite、备份、AI 工具的通道、安装和卸载都走过；PostgreSQL、MySQL、MongoDB、Redis 和 SSH 的测试在虚拟机里经过隧道连测试库跑过。2026-12-20 在一台真的 x64 电脑上试装过 1.16.0，正常（没有记下是 Windows 10 还是 11）。2026-12-23 确认过在 Windows 10 上也能正常安装。

## 怎么分的

- `src-tauri/src/platform/` 是唯一有平台代码的地方。`mod.rs` 是两边共用的接口；`unix.rs`、`macos.rs` 是 Mac 原来的代码，搬过来没有改；`windows/` 按功能分文件。别处只调 `platform::…`，需要知道在哪个系统上时用常量 `platform::WINDOWS`。
- `platform/names.rs`（文件名）、`platform/paths.rs`（路径）只处理字符串，不调系统，所以 Windows 的规则在 Mac 上也测。`store/vault.rs`（密码文件）同样在 Mac 上用内存里的假钥匙测。
- 前端：`src/lib/platform.ts` 说现在是哪个系统，`src/lib/keys.ts` 管快捷键，`src/i18n/win/` 是 Windows 的说法，`src/lib/windowsKeys.ts` 是 Alt / F10 和浏览器键。
- **备份、恢复、SQL 安全判断、只读试跑没有平台分支**，和 Mac 是同一份代码。它们只在写文件、开私有文件这一层经过 `platform::`。

某个系统没有的功能也在 `platform/` 里回答（比如 Windows 上填 PostgreSQL 的 socket 路径会报“Windows 不支持，请填主机和端口”），不在业务代码中间悄悄跳过。

## 数据在哪

| 内容 | 位置 |
| --- | --- |
| 连接、设置、收藏、历史、备份 | `%LOCALAPPDATA%\dev.dbclient.desktop`（不用 Roaming：公司电脑会把它同步到服务器，而钥匙只在本机） |
| 保存的密码、备份密钥、AI 的 key | 上面目录里的 `secrets.dbcs`，加密 |
| 打开它的主密钥 | Windows 凭据管理器的一条 |

数据文件的格式和 Mac 一样。`.dbconn` 和导出的备份两边可以互相导入（`connfile.rs` 的测试打开一份 Mac 上导出的文件）；私钥、证书、SQLite 文件的路径要在新电脑上重新选。

## 密码怎么存

凭据管理器一条最多 2,560 字节，放不下所有密码。所以凭据管理器里只放一把随机的 32 字节主密钥（只属于这台电脑上的这个 Windows 用户，不漫游），密码们用 AES-256-GCM 加密后存在 `secrets.dbcs`：

```
"DBCSEC" | 版本 (1) | 0 | 密钥指纹 (8) | nonce (12) | 密文 + 认证码 (16)
```

- 每次保存：先确认旧文件解得开 → 写临时文件 → 落盘 → 读回来解开比对 → 替换。哪一步失败，旧文件都不动。
- **只有文件不存在才算“还没有密码”。** 主密钥没了、不是同一把、文件坏了、凭据管理器没有回答，读和写都报错，并说清是哪一种，绝不另建一把新钥匙把旧的盖掉。
- 打不开时窗口上方出现一条说明和「重新开始…」。点了先说清后果：所有连接的密码和 AI 的 key 要重新填；备份的密钥也在这个文件里，以前的加密备份会打不开；备份文件本身不删。确认后旧文件改名留在原处。平时看不到这个入口。

和 Mac 的差别：钥匙串按应用授权，别的程序来读会弹框；**凭据管理器不分应用，以同一个 Windows 用户运行的任何程序都能读到主密钥**。这是 Windows 的限制，不能说成和钥匙串一样。

## 文件

- 所有“写临时文件再替换”都走 `platform::replace_file`。Windows 上别的程序（杀毒、网盘、备份软件）正开着目标文件时会拒绝替换：重试大约 1.5 秒，还不行就报错，原文件不动。用的是 `std::fs::rename`（MoveFileEx，替换已有文件），所以替换以后的文件带的是临时文件自己的权限，不继承原来那个。
- 读不出来的数据文件会记住，之后不允许覆盖它：有几个存档读不到就当成空的，接着保存会把原来的内容写没。
- 数据目录的权限只给当前用户、SYSTEM 和 Administrators，主人写明是当前用户。导出到别处的 `.dbconn` 和备份文件创建时就是这样的权限，替换掉一个别人能读的旧文件以后也是。网络盘上不设（本机的用户标识在服务器上没有意义），FAT / exFAT 盘没有权限可设。
- 文件名：`" * : < > ? | \ /`、控制字符、结尾的点和空格换成 `_`，`CON`、`NUL`、`COM1` 这样的名字前面加 `_`。两张表的文件名只差大小写，或者换掉特殊字符以后一样时，后一个加 ` (2)`（两个系统都这样）。
- 路径：显示和保存时去掉 `\\?\`；超过 260 个字符时自己调 API 的地方再加上。SQLite 的短路径照常打开；超过 247 个字符的（要给 `-journal` 留位置）才用它自带的 `win32-longpath` 打开，实测到 450 个字符。
- 删备份时文件被占用：重试以后还删不掉就说出来，这份留在列表里（两个系统都这样，见 [backup.md](backup.md)）。比较是不是同一个 SQLite 文件时不分大小写，`/` 和 `\` 一样，短文件名也认。
- SQLite 放在网络盘上时锁和 WAL 不可靠，和 Mac 一样不拦，由 SQLite 报错。

## AI 工具的通道

Mac 上是 Unix socket，Windows 上是命名管道：

- 只有当前用户能打开，拒绝从网络连进来。
- 名字每次启动随机，写在数据目录里只有自己能读的 `mcp.pipe`，所以别的用户没法提前占住这个名字；创建时还要求名字是新的。
- 始终留着一个等待连接的实例，每个实例的权限一样。
- `db-client.exe --mcp` 连上以后先查对面是不是当前用户的程序，不是就断开，也不让对面冒用身份。

认证、每个连接开放到哪一级、审批、活动记录一行没改。`--mcp` 走标准输入输出；程序是窗口程序，没有控制台，客户端给的管道照样能用。

登记位置：Claude Code `%USERPROFILE%\.claude.json`，Codex `%USERPROFILE%\.codex\config.toml`，Cursor `%USERPROFILE%\.cursor\mcp.json`，Claude 桌面版 `%APPDATA%\Claude\claude_desktop_config.json`（微软商店版读的是 `%LOCALAPPDATA%\Packages\Claude_pzs8sxrjxfjjc\LocalCache\Roaming\Claude` 里自己那份；有它就看它）。路径里的反斜杠在 JSON 和 TOML 里都转义。

## SSH

`%USERPROFILE%\.ssh` 里的密钥、`config`、`known_hosts`。ssh-agent 依次找 `IdentityAgent`、`SSH_AUTH_SOCK`（值是管道时）、`\\.\pipe\openssh-ssh-agent`；连上后查管道的主人是系统、管理员或自己（1Password 用同一个名字）。

## 窗口

- 系统自己的标题栏和按钮。菜单在左上角的 ☰ 里，内容和 Mac 的菜单栏是同一份；单独按一下 Alt 或按 F10 也打开。
- 有启用的定时任务时关掉窗口，应用留在任务栏右边的通知区域；点图标或者再打开一次应用，窗口回来。
- 已经开着一个时再打开，显示已经开着的那个；它没有反应时才弹框，绝不两个一起开。
- 注销、关机时有没提交的事务或没保存的改动，会先拦住并说明原因。进程登记成最先被问到的（`SetProcessShutdownParameters`），否则 WebView2 的进程先结束，点了取消后窗口是黑的。强制注销（`shutdown /l`）拦不住。
- 睡眠唤醒、改时间、改时区以后重新算定时任务。

## 快捷键

代码和词条里只写 Mac 的写法，显示和判断按键时由一个函数换算（`src/lib/keys.ts`，菜单用 `menu.rs` 的 `windows_accelerator`，测试保证两边一样）：

| Mac | Windows |
| --- | --- |
| ⌘X | Ctrl+X |
| ⇧⌘X | Ctrl+Shift+X |
| ⌥⌘X | Alt+X |
| ⌃⌘X、⌥⇧⌘X | Shift+Alt+X |
| ⌘Y（历史） | Ctrl+H（Ctrl+Y 是重做） |
| ⌘⌫（删除行） | Ctrl+Delete，Ctrl+Backspace 也行 |
| ⌥⌘↑ / ⌥⌘↓ | Shift+Alt+↑ / ↓（Alt+↑↓ 在编辑器里是移动整行） |
| ⌃G | Shift+Alt+G |

不用 Ctrl+Alt：它就是 AltGr，很多键盘用它打字符。补全除了 Ctrl+空格（中文 Windows 上会切换输入法）还有 Alt+/。F5、Ctrl+R 这些浏览器的键不会刷新页面。

## 剪贴板

界面上能复制的密码只有一处：「用户和权限」里生成的数据库密码。复制它用 `writeSecret`（`platform::copy_secret`），Windows 的剪贴板历史（Win+V）不记，也不同步到别的设备。以后再有能复制密码的地方也用它。别的复制（单元格、SQL、名字）照常进历史，单元格里是什么就复制什么。

## 加一条文字

照常加到 `src/i18n/zh`、`src/i18n/en`（后端是 `i18n/msg/*.rs`）。提到访达、钥匙串、Mac、Dock、系统设置、`~/` 的，还要在 `src/i18n/win/zh.ts`、`en.ts`（后端 `i18n/msg/win.rs`）里写 Windows 的说法；忘了的话 `src/i18n/win/win.test.ts` 和 `cargo test i18n` 会失败。快捷键不用写，自动换。用词见 [i18n-glossary.md](i18n-glossary.md)。

## 安装包

NSIS，只装给当前用户，不要管理员权限，装在 `%LOCALAPPDATA%\DBCubby`：主程序、`WebView2Loader.dll`、卸载程序。文字在 `src-tauri/windows/`。

- 没有 WebView2 时由安装程序下载（`downloadBootstrapper`）；没有网装不上时，说清原因和下载地址。应用自己启动时也会查，缺了就弹框说明，不会白屏或闪退。
- 覆盖安装不动数据，见下面「更新」。
- 卸载时“删除应用数据”默认不勾，写明连备份一起删；勾了再问一次，默认“否”。
- 没有签名：下载下来第一次打开时 SmartScreen 会拦，要点“更多信息”再点“仍要运行”。

在 Mac 上打包：`scripts/windows-package.sh [<提交>]`（1.17.0 起；要 `brew install nsis mingw-w64`、`rustup target add x86_64-pc-windows-gnu`）。它把提交 `git archive` 到一份临时拷贝（没提交的改动不进去），按 `build.rs` 的规则算出构建号写进 `src-tauri/.build-info`（拷贝里没有 .git，关于窗口的构建号从这里读），把 `Cargo.toml` 的 `crate-type` 改成只有 `rlib`（GNU 的链接器导出不了 cdylib），再 `npm ci`、`npx tauri build --target x86_64-pc-windows-gnu`，最后打印安装包在哪，旁边写一个 `.build`（SHA-256、编出来的是哪一种、提交号），签名时核对用，不上传。

- 安装信息：不设 `bundle.publisher`（它会改 NSIS 的 `MANUFACTURER`，连带改记安装位置和语言的 `Software\dbclient\DBCubby`），只在 `NSIS_HOOK_POSTINSTALL` 里把卸载信息的 `Publisher` 写成 `DBCubby`；安装目录、`Uninstall\DBCubby` 键都不变。

能不能用它当正式版发，原来还差两件事，现在都做了：四种数据库在 Windows 上测过——1.16.0 时 PostgreSQL、MySQL、MongoDB、Redis 和 SSH 的测试在虚拟机里经过隧道连测试库跑过；真的 x64 电脑上跑过——2026-12-20 在一台真的 x64 电脑上试装过 1.16.0，正常，2026-12-23 确认过在 Windows 10 上也能正常安装。Tauri 官方只支持 MSVC；Rust 的 windows-gnu 目标没有维护者。

### 更新（1.18.0）

写在 `src-tauri/windows/hooks.nsh`，应用这一侧是 `src/update/win.rs`。Tauri 的安装程序遇到旧版会先打开旧版的卸载程序，遇到应用开着会强行关掉，然后直接覆盖。这里都换掉了：

- **旧版不卸载。** 欢迎页写明现在是哪个版本、会更新到哪个，点一次「安装」就装。选“卸载 / 不卸载”的那一页和选文件夹的那一页跳过。
- **只有应用自己要退出**，看的是它的锁文件 `app.lock`。手动运行安装程序时请用户退出，点“重试”再看一次，从不替用户关。静默安装（`/S`）时直接停下。Tauri 在写文件之前的那项检查（Restart Manager）安装时不用：它会关掉 AI 工具；杀毒软件或 ARM 上的 XtaCache 只是打开着文件，它也会说“没有权限关掉”而中止。卸载时照旧用。
- **文件怎么换。** 新的先写成 `db-client.exe.new`，再改名过去。旧的还有人用（AI 工具启动的 `--mcp`）时，先改名成 `db-client.exe.dbcubby-old-<8 位十六进制>` 让开，那个进程接着跑。换不成就改回来，等一会儿再试，最多 10 秒，然后问“重试 / 取消”。让开的那些由应用下次启动时删，安装和卸载时也删；三处都核对整个名字，主人自己留的 `db-client.exe.old-20261221` 不动。安装程序正好在改名的那约 1 毫秒里被结束，`db-client.exe` 会不在，再装一次就好。写到一半磁盘满了，安装程序删掉没写完的 `.new`；它自己被结束了，留下的由应用下次启动时删（放了 1 小时以上的），卸载时也删。
- **从应用里更新**：应用把核对过的安装程序写到 `%LOCALAPPDATA%\dev.dbclient.desktop\update\new-<8 位>\`，启动前再逐字节比一遍（中间可能停在“事务还没提交”那个框上很久），用 `/P /UPDATE /R /WAITFOR=<自己的进程号>` 启动它。安装程序写一个 `started`，应用看到了才退出；一分半钟没看到就停掉它，应用不退出，写明原因。安装程序等应用退出（最多 1 分钟）再换文件，然后打开新版本。没装上时写一个 `failed`（`open`、`held`、`write`、`stopped`），把旧版重新打开，由旧版说明原因。
- **“正在更新”的标记** `update\installing.json` 记着安装程序的进程号和启动时间，那个进程不在了、或者过了 10 分钟就不算数。这期间 AI 工具和第二次打开的应用都会说正在更新，不会把旧版又打开。
- **要多久**：Windows 第一次见到一个程序，要先检查它约 7 秒才让它跑。更新里有两个（安装程序和新版），所以从点“安装并重新打开”到新版打开约 30 秒（虚拟机里量的，应用不在的约 14 秒）；同一个包再装一次约 13 秒。AI 工具看到这个标记在最近 2 分钟里写过，就最多等 30 秒，不是平常的 10 秒。
- **退回旧版**：旧版的安装程序会打开这一版的卸载程序。它发现自己是被安装程序打开的（在安装文件夹里运行），就不显示“同时删除我的数据”。用户从系统里卸载时照旧有。
- `hooks.nsh` 里的函数在 Tauri 定义 `MAINBINARYNAME` 这些名字之前就编译，只有宏里能用它们。写错的名字 makensis 只警告、照样编出安装程序，所以文件开头把这种警告（6000）改成了报错。
- 做这些靠的是 Tauri 生成的 `installer.nsi` 里的一些名字和顺序。`scripts/windows-package.sh` 每次打包都核对一遍，对不上就报错：升级 Tauri 以后要重新看 `hooks.nsh`，再在虚拟机里升级一次。

测试版：`scripts/update-test.sh windows <目录> <版本>`。编的是工作区里的文件，名字、标识和正式版一样，好用来试覆盖安装，所以只能装在虚拟机里。

## 在 Mac 上检查能不能编译

```sh
brew install mingw-w64
rustup target add x86_64-pc-windows-gnu
cd src-tauri && cargo clippy --all-targets --target x86_64-pc-windows-gnu -- -D warnings
```

`cargo build` 会在链接 `cdylib` 时报 `export ordinal too large`：GNU 的链接器最多导出 65,535 个符号，所以要在上面说的那份临时拷贝里编。

## 在 Windows 上跑测试

在那份临时拷贝里 `cargo test --no-run --target x86_64-pc-windows-gnu`，把测试程序拷进 Windows 跑（1.17.0 的做法）：

- 测试程序里写死了编译时的路径：`CARGO_MANIFEST_DIR`（读 `src-tauri` 下的文件）和 `CARGO_BIN_EXE_db-client`（`agent`、`notes`、`project_leak` 要启动的主程序，连同 `WebView2Loader.dll`）。在 Windows 上把这两个路径照样摆出来（同一个盘的同名目录，或者用目录联接指过去）。
- `platform::windows::cred` 的测试要在登录到桌面的会话里跑（比如用 `schtasks /it`）；SSH 登录的会话没有凭据管理器，报 1312“指定的登录会话不存在”。
- debug 构建的测试线程只有 2 MiB 栈，`plain_strings` 的几个用例单独跑就要用掉差不多 2 MiB（1.16.0 就偶尔“has overflowed its stack”），所以 1.17.0 起它们在一个 8 MiB 栈的线程上跑。应用里同样这些路径在 release 构建上要多少栈，用 `stack_margin` 量：`DBC_STACK_KIB=208 cargo test --release --test plain_strings stack_margin -- --ignored --nocapture`，每个大小单独跑一次，太小就整个进程退出。1.17.0 量的结果：Windows 和 Mac 都是 208 KiB 能过、192 KiB 不行；应用在 tokio 的工作线程上跑这些（2 MiB），余量大约 10 倍。
- 在虚拟机里模拟运行 x64 时，debug 编的 `mysql.rs` 里 `mysql_end_to_end` 会超过它自己的 5 秒上限：丢下一个很大的结果以后，要把服务器已经发出来的行读完才轮到下一条，debug 程序每秒只读十几万行。这个测试文件用 `--release` 编再跑，2–3 秒。1.17.0 和 2.0.0 一样，不是程序变慢了。
