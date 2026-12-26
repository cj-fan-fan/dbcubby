# 发一个版本（1.18.0 起）

这里只写步骤。每一步写明了“主人”的，要主人自己在终端里做；其余的谁做都一样。

发出去的东西都在公开仓库 [cj-fan-fan/dbcubby](https://github.com/cj-fan-fan/dbcubby)：每个版本的安装包在 Releases 里；2.0.0 起源码也在那里，和安装包是同一个提交（1.18.0 那时只有安装包和说明）。应用检查更新时读的是：

```
https://github.com/cj-fan-fan/dbcubby/releases/latest/download/latest.json
```

`latest.json` 里写着版本号、更新说明、每个文件的大小和 SHA-256，整段有签名。应用先核对签名，再从 `releases/download/v<版本>/` 下载对应的文件，核对文件自己的签名，才安装。所以版本的标签必须是 `v<版本>`，文件名不能改。

下面每一段命令都可以整段复制，粘贴到一个新打开的“终端”窗口里运行；第一行是 `V=` 的，先把第一行的版本号换成这一版的。源码（私有仓库的根目录）在 `~/db-client`，安装包放在 `~/dbcubby-release`。放在别处的话，各建一个同名的链接（比如 `ln -s <源码所在的文件夹> ~/db-client`），或者改每一段里的这两个路径。

## 第一次：更新签名密钥（主人，只做一次）

更新靠一把密钥签名：私钥在主人的“登录”钥匙串里，公钥写在代码里。**没有公钥时正式打包会直接报错。**

两个密钥脚本每次都先核对自己：签名工具的代码要是提交过的、没有改动，不是就停下。它会打印一个提交号，请和你核对过的那一次提交对一下，不一样就先不要继续。然后它当场编译签名工具，不联网。新电脑上还没有要用的依赖时，它会写明先联网运行哪一条命令。

出现提示以前，不要提前输入或粘贴：提早输入的都会丢掉。要停就按 Ctrl+C；Ctrl+Z 在脚本运行时不起作用。

1. 等两个密钥脚本和 `tools/update-signer` 经过另一个人从头检查，合并进来。
2. 在“终端”里生成：

   ```sh
   cd ~/db-client
   scripts/update-key.sh create
   ```

   它会先问一句，照提示输入“生成密钥”再继续。私钥和它的口令存进“登录”钥匙串里名为 **DBCubby 更新签名密钥** 的一条，屏幕上只显示公钥。钥匙串里已经有一把时不会覆盖。
3. **马上备份**。只有这一份丢了，就再也发不了更新。备份要放在这台 Mac 以外也找得到的地方，不然电脑坏了就一起没有了。
   1. 先关掉系统的剪贴板历史，不然复制过的密钥会留在里面好几个小时：打开“系统设置 › 聚焦”，关掉 **来自剪贴板的结果**。没有这一项就跳过（macOS 26 以前没有这个功能）。用了别的剪贴板历史工具的话，先退出它。
   2. 让签名工具把密钥直接复制到剪贴板，屏幕上不会出现：

      ```sh
      cd ~/db-client
      scripts/update-key.sh copy-backup
      ```

      它会先问一句，照提示输入“复制密钥”。接着 macOS 会问 `update-signer` 能不能读这一条：输入 Mac 的登录密码，点 **允许**，不要点“始终允许”。它说“已经复制到剪贴板”就是复制好了，然后它等着：做完第 3 步回到终端按回车，它就清掉剪贴板；60 秒以后也会自动清掉，来不及就再运行一次。密钥只放在这台 Mac 的剪贴板上，不会传到 iPhone 上，还标明了“不要记下”，常见的剪贴板历史工具不会记它（第 1 步还是要做）。写了“错误：”就是没复制上，照它说的改，或者用下面的备用办法。
   3. 在密码管理器里新建一条，把它单独粘贴在“密码”那一格里，不要和标题、说明放在一起。没有密码管理器，用 Mac 自带的“密码”就可以；这时要在 iCloud 里开着 **密码与钥匙串**，不然这一份也只在这台 Mac 上。
   4. 核对备份能用。运行下面这条，等出现“把备份里……粘贴进来”，再从密码管理器里 **只复制 `dbcubby-update-key-1:` 开头的那一行**，粘贴，按回车。粘贴的内容不会显示：

      ```sh
      cd ~/db-client
      scripts/update-key.sh check-backup
      ```

      多复制了一行也不要紧：它会说“粘贴了不止一行，没有使用”，不会显示出来，也不会留在终端的历史里。少复制了几个字，它会说这不是一份完整的备份。重新运行，再粘贴一次。
   5. 清掉剪贴板：

      ```sh
      pbcopy < /dev/null
      ```

      再到“系统设置 › 聚焦”点 **清除剪贴板历史**。第 1 步关掉的，现在可以再打开。
   6. 第 2 步的工具复制以前、清掉剪贴板以后各查一次：这一条的 **访问控制** 里，“始终允许通过这些应用程序访问”下面要是空的。有程序就是点成了“始终允许”，同一账户的程序都能不经询问读到密钥：它会写明是哪个程序、怎么改回去。用了下面的备用办法的，自己看一眼：打开“钥匙串访问”，双击“DBCubby 更新签名密钥”，在 **访问控制** 里看那一栏是空的；有程序就都减掉，点 **保存更改**。

   **备用办法**，第 2 步没复制上时用“钥匙串访问”：

   1. 用聚焦搜索（⌘空格）打开“钥匙串访问”。如果先问要不要用“密码”，选 **打开钥匙串访问**。左边选“登录”，右上角搜“DBCubby 更新签名密钥”。
   2. 双击它，勾选 **显示密码**，输入 Mac 的登录密码，点 **允许**，不要点“始终允许”。
   3. 显示出来的是一整行，以 `dbcubby-update-key-1:` 开头，一共 266 个字，格子里显示不全。点一下那一格，⌘A 全选，再 ⌘C 复制。然后接着做上面的第 3 步。

   （第 2 步的工具只在测试用的钥匙串文件和单独的测试剪贴板上试过，备用办法只在测试用的钥匙串文件上核对过那一条的内容和权限，都没有对着真的密钥走过一遍。“聚焦”、iCloud 里的名字和“钥匙串访问”先问的那一句，是从 macOS 27.2.1 自带的文字里查到的，没有真的去点过。哪一步和这里写的不一样，先停下来问，不要点“始终允许”。）
4. 把屏幕上 `RW` 开头的那一行公钥发给我们，可以给任何人看。**不用自己建文件，也不用提交**：由我们写进 `src-tauri/update-key.pub` 并提交。窗口关掉了就再运行下面这条，照提示输入“看公钥”：

   ```sh
   cd ~/db-client
   scripts/update-key.sh public
   ```

以后每次签名 macOS 都会问能不能读这一条，这是故意的：没有别的程序能悄悄用它。点了“始终允许”的话，签完会马上提醒，下次签名也会停下来，都会写明怎么改回去。

## 第一次：公开仓库（只做一次）

第 1 步一定要主人自己在网页上做，而且要最先做。后面的主人点头以后谁做都一样：下面写的是 [github.com](https://github.com) 网页上的步骤；我们也可以用命令行工具 `gh` 来建和上传，做出来要和这里写的一样，做完照第 5 步核对。

1. **先藏好邮箱（主人）**：头像 › Settings › Emails，勾选 **Keep my email addresses private** 和 **Block command line pushes that expose my email**。不然以后每次提交，邮箱都会公开。
2. 右上角 **+ › New repository**：
   - Owner 选 `cj-fan-fan`，Repository name 填 `dbcubby`（应用里写死了这个地址，不能换名字）。
   - Description 填这一行：

     ```
     又轻又快的数据库客户端，支持 Mac 和 Windows（下载和说明）· A small, fast database client for Mac and Windows (downloads and notes)
     ```
   - 选 **Public**。Add README、.gitignore、license 都不要勾。点 **Create repository**。
3. 仓库的 **Settings › General › Features**：**Issues** 要开着（应用里的“问题反馈”打开的就是它），Wikis 和 Projects 关掉。源码公开以前还要打开私下报告漏洞，见下面“4. 上传”第 1 条。
4. 放首页：回到仓库的 Code 页，点 **uploading an existing file**，把源码里 `release/public/` 下面的这三样一起拖进去，点 **Commit changes**：
   - `README.md`：中文首页；
   - `README.en.md`：英文首页，两份首页的顶上互相链接；
   - 整个 `assets/` 文件夹：首页里的图标和截图。要拖文件夹本身，网页会保留 `assets/` 这一层；首页按 `assets/…` 找图，只拖里面的图片，图就显示不出来。

   用网页传，或者用 `gh api`，不要在电脑上 `git push`：源码不能进这个仓库。（这是 1.18.0 第一次建仓库时的做法，那时源码还不公开；2.0.0 起源码用导出脚本推送，见下面“4. 上传”第 1 条。）

   ```sh
   open ~/db-client/release/public
   ```

   这条会在“访达”里打开那个文件夹，好把上面三样拖过去。
5. 核对两样：
   - 打开 <https://github.com/cj-fan-fan/dbcubby>，用没登录的窗口也能看到首页。
   - 没有公开邮箱：点 **Commits**，点开那次提交，在地址栏的网址后面加上 `.patch` 再按回车。`From:` 那一行应该是 `…@users.noreply.github.com`。（提交的页面上本来就不显示邮箱，只看页面查不出来。）写着平时用的邮箱的话，先停下：回到第 1 步勾好，再到仓库的 **Settings › General** 最下面删掉这个仓库，重新建。
6. 第一个 Release 照下面“每个版本”做。

## 每个版本

### 0. 打包之前

按顺序跑完，结果记下来：

1. 查依赖的安全公告：`src-tauri` 和 `tools/update-signer` 里各运行一次 `cargo deny check advisories`（没有 `cargo deny` 就先运行 `cargo install cargo-deny --locked` 装上），根目录运行 `npm audit`。查到的每一条都要有结论，记下来。进安装包的（`THIRD-PARTY-NOTICES.txt` 里列着的就是），更新到修好的版本，或者写明 DBCubby 为什么碰不到这个问题（看了哪段代码、怎么用的）；签名工具 `tools/update-signer` 不进安装包，但它拿着签名的私钥，也这样处理。只在编译和测试时用的，记一句就行。更新了依赖，下面几步都用更新以后的跑，`THIRD-PARTY-NOTICES.txt` 照“1. 打包”第 1 条重新生成。
2. `cd src-tauri && cargo test --no-fail-fast`，**必须设上 [development.md](development.md) 里列的全部 `TEST_*` 变量**（包括 `TEST_MYSQL_ROOT_URL`、`TEST_PGBOUNCER_URL`、Redis 集群 / 哨兵、`TEST_SSH`、`TEST_TLS`）：没设的话，连数据库的测试会直接返回，看起来像通过了。输出里不能有 `SKIPPED` 行。再跑 `cargo clippy --all-targets -- -D warnings`。
3. `npx vitest run`、`npm run build`。
4. `python3 scripts/agent-lang-diff.py`（同样要有 `TEST_*` 变量）：中文和英文界面下发给 AI 工具的话要逐字相同。脚本报出来的不同要逐条看，只能是每次跑都会变的数据：跑的时候的时间（比如 `NOW()` 的结果）、随机起的名字和跟着它变的东西（比如 Redis 集群里 key 所在的 slot）、服务器每次给的编号（UUID、OID、连接号、线程数、驱动给预处理语句起的名字），以及服务器不保证先后的结果（没有 `ORDER BY` 的查询、`$sample`）。所以退出码常常不是 0：记下有几处、各是哪一种；话本身有一处不一样就要改。不要为了凑成 0 往脚本里加规则。没打算改这些文字的版本，再跑 `python3 scripts/agent-lang-diff.py --against <上一版打包的提交>`：和上一版比，除了应用名、版本号和上面这类每次都变的数据，没有别的不同。
5. 读旧版的数据：用上一版自己的代码读写这一版写出的数据目录，确认上一版还能打开、备份还能读。改了任何数据文件的格式都要先跑这一步。这一步的脚本要从私有仓库取上一版的代码，所以不在公开仓库里。
6. 量 release 可执行文件的大小，和上一版比；多了 1 MiB 以上要先说明原因。

### 1. 打包

1. 版本号改在 `src-tauri/tauri.conf.json`、`package.json`、`src-tauri/Cargo.toml`（以及两个锁文件），写好 [CHANGELOG.md](CHANGELOG.md)，测试全过，提交。这一版改过依赖的话，先运行 `node scripts/third-party-notices.mjs` 重新生成 `THIRD-PARTY-NOTICES.txt`（第三方许可说明，程序里「开源组件」显示的就是它）一起提交：没有重新生成，`cargo test` 会失败，两个打包脚本也会停下。
2. Mac 和 Windows 要从 **同一个提交** 打，签名时会核对。有没提交的改动时，Mac 的打包脚本会停下，打包时改了代码也一样（打完会再核对一次），所以打包时不要动这个文件夹；Windows 的那个本来就只打提交过的内容。

   ```sh
   cd ~/db-client
   npm run release
   ```

   在 `src-tauri/target/aarch64-apple-darwin/release/bundle/dmg/` 里得到 `.dmg`、`.app.tar.gz` 和 `.app.tar.gz.build`。前两个来自同一个 `.app`，脚本逐个文件比过。

   ```sh
   cd ~/db-client
   scripts/windows-package.sh
   ```

   在 `src-tauri/target/win-gnu/x86_64-pc-windows-gnu/release/bundle/nsis/` 里得到 `-setup.exe` 和 `-setup.exe.build`。

`.build` 里记着 SHA-256 和提交号，签名时核对用，不上传。两边都会核对编出来的程序：用的是正式公钥和公开仓库的地址，不是测试版，里面没有这台电脑的路径（路径里有账户名）。Mac 的应用固定用临时签名，不会用钥匙串里的 Apple 证书：证书里有姓名或邮箱。

### 2. 放进一个新的空文件夹

```sh
V=1.18.0
cd ~/db-client
D=~/dbcubby-release/"$V"
mkdir -p "$D"
cp src-tauri/target/aarch64-apple-darwin/release/bundle/dmg/DBCubby_"$V"_aarch64.* "$D/"
cp src-tauri/target/win-gnu/x86_64-pc-windows-gnu/release/bundle/nsis/DBCubby_"$V"_x64-setup.exe* "$D/"
ls "$D"
```

应该是这 5 个：

| 文件 | 从哪里来 |
| --- | --- |
| `DBCubby_<版本>_aarch64.dmg` | Mac 打包 |
| `DBCubby_<版本>_aarch64.app.tar.gz` | Mac 打包 |
| `DBCubby_<版本>_aarch64.app.tar.gz.build` | Mac 打包 |
| `DBCubby_<版本>_x64-setup.exe` | Windows 打包 |
| `DBCubby_<版本>_x64-setup.exe.build` | Windows 打包 |

文件夹里不能有别的东西：签名脚本见到不认识的文件会停下，写明是哪个（`.DS_Store` 这类系统自己放的不算）。

再放进自己写的 `notes.zh.txt` 和 `notes.en.txt`：这个版本改了什么，中英各一份。更新说明是用户点“下载”之前看到的东西，写最要紧的几条就够。应用里按纯文本显示，每份最多 4000 个字；`**粗体**` 和链接不会变样，网址点不了。

### 3. 签名（主人）

```sh
V=1.18.0
cd ~/db-client
scripts/update-sign.sh ~/dbcubby-release/"$V"
```

它不联网。先核对：版本号一致、`.app` 过 `codesign` 检查、是临时签名、dmg 里的应用和 `.app.tar.gz` 里的逐个文件一样、都是正式版、两边是同一个提交。然后把中英两份更新说明完整打印出来，请从头到尾看一遍：发出去就改不了了。再请你输入这一版的版本号；比上一版大太多时会再问一次，因为版本号发大了收不回来。macOS 问能不能读钥匙串时输入登录密码，点 **允许**。

文件只在最开始读一次，核对的和签名的都是那时读到的内容。签完再和文件夹里的比一遍，有哪个变了就停下，不留下签名。最后用代码里的公钥核对一遍，写出 `latest.json`、两个 `.minisig` 和 `SHA256SUMS.txt`，并列出要上传的文件。

中途按 Ctrl+C 可以停，挂着的 dmg 会自己推出。万一脚本是被强行杀掉的（`kill -9`），那个终端窗口里 Ctrl+Z 不再管用，临时文件夹（`$TMPDIR` 里的 `dbcubby-signer.…`）也会留着：关掉那个窗口就好，文件夹里只有编出来的工具，没有密钥。万一“访达”边上还留着一个 DBCubby 的磁盘，点它旁边的推出就行。

### 4. 上传

1. 公开仓库的首页用私有仓库里的 `release/public/README.md`（中文）和 `release/public/README.en.md`（英文），图在 `release/public/assets/`。有改动时先更新它们，照上面第 4 步传。
   - 公开源码（2.0.0 起）：源码和首页一起，用私有仓库里的导出脚本做出公开的那一份，照它的报告提交、推送，不再在网页上传。导出脚本和它的说明不公开。
   - **导出用的提交就是打包的提交**：两个安装包的 `.build` 里 `commit=` 后面的提交号（`grep -h '^commit=' ~/dbcubby-release/<版本>/*.build`）要一样，这个版本第一次导出时把它写在导出命令的最后，报告开头的“私有仓库的提交”要和它对得上。许可证要求公开的源码和发出去的安装包对得上，所以打包以后又提交了别的改动，第一次也从打包的那个提交导出。只有下面“推送以后 CI 没过”那一种情况，才从打包以后的提交再导出一次。
   - **先推送源码，再发布 Release**：报告最后几步把 `v<版本>` 标签打在刚提交的公开提交上，和源码一起推送；`record` 把这个公开提交按版本记进 `scripts/public/versions.tsv`。下面第 2 步就选这个标签。发布以后核对一次：在 `~/db-client` 里运行 `git ls-remote https://github.com/cj-fan-fan/dbcubby refs/tags/v<版本>`，打印的提交号（GitHub 上这个标签指着的）要和 `awk -F'\t' '$1 == "<版本>" {print $3}' scripts/public/versions.tsv`（这个版本第一次导出的公开提交）一样。同一个版本又导出过的话，`last-export` 是后来的提交，和标签不一样是对的，不要拿它比。不一样就先把这个 Release 照“出了问题”第 1 步改成预发布，再来找我们。
   - **第一次推送源码以后，等 CI 跑完再发布**：仓库的 **Actions** 页上，这次推送的 CI 要是绿的。没过就点进去看是哪一步、为什么。
   - **推送以后 CI 没过**：
     - 编译、clippy 或测试没过，是代码的问题：不发布，来找我们。
     - 下载工具或依赖时连不上、GitHub 自己出了故障，点 **Re-run jobs** 再跑一次。
     - 磁盘不够、超时、缺依赖这类，多半是 `ci.yml` 自己的问题，再跑一次结果还是一样，不要只点 Re-run。在私有仓库里改好 `ci.yml`、提交，再导出一次、推送一个新的提交：这时可以从打包以后的这个提交导出，报告会认出标签已经有了，只给推送提交的命令，标签和安装包都不动。新的提交 CI 过了再发布。
   - **推送源码以前，先确认已经打开了私下报告漏洞**：仓库的 **Settings** › 左边栏的 **Advanced Security** › **Private vulnerability reporting**，点 **Enable**（已经开着时那里写的是 **Disable**）。`SECURITY.md` 请大家这样私下报告漏洞；关着的话，仓库的 **Security** 页上没有 **Report a vulnerability** 按钮。也可以用命令查：`gh api repos/cj-fan-fan/dbcubby/private-vulnerability-reporting` 应当是 `{"enabled":true}`。
2. 在仓库首页右边点 **Releases**，再点 **Draft a new release**。点 **Choose a tag**，选推送源码时一起推上去的 `v<版本>`（例如 `v2.0.0`），不要在这里新建：网页上新建的标签打在选的分支最新的提交上，不一定是导出的那一个。标题写 `DBCubby <版本>`。（GitHub 偶尔会改这些按钮上的字，意思对得上就行。）
3. 上传签名时列出来的那 7 个文件，名字不要改：

   ```
   DBCubby_<版本>_aarch64.dmg
   DBCubby_<版本>_aarch64.app.tar.gz
   DBCubby_<版本>_aarch64.app.tar.gz.minisig
   DBCubby_<版本>_x64-setup.exe
   DBCubby_<版本>_x64-setup.exe.minisig
   latest.json
   SHA256SUMS.txt
   ```

   不上传 `.build` 和 `notes.*.txt`。再上传源码根目录的 `THIRD-PARTY-NOTICES.txt`（第三方许可说明），名字不改。
4. 正文照抄下面这段，换掉 `<版本>`，再把 `notes.zh.txt` 和 `notes.en.txt` 的内容贴到写着的地方。应用里的“打开下载页”打开的就是这一页，来的人要一眼看出该下载哪个：

   ```
   - **Mac**（Apple 芯片）：下载 `DBCubby_<版本>_aarch64.dmg`
   - **Windows**（64 位）：下载 `DBCubby_<版本>_x64-setup.exe`

   其他文件不用下载：有的是应用自己更新时用的，`THIRD-PARTY-NOTICES.txt` 是第三方组件的许可说明。两个 Source code 是这一版的源码，不是安装包。

   第一次打开时系统会有安全提示，怎么做写在[首页](https://github.com/cj-fan-fan/dbcubby)。已经装了 1.18.0 或更新的版本，在应用里点“检查更新…”就行。

   **这一版改了什么**

   （这里贴 notes.zh.txt）

   ---

   - **Mac** (Apple silicon): download `DBCubby_<版本>_aarch64.dmg`
   - **Windows** (64-bit): download `DBCubby_<版本>_x64-setup.exe`

   You don’t need the other files: some are for the app’s own updates, and `THIRD-PARTY-NOTICES.txt` has the licenses of the third-party components. The two Source code files are this version’s source code, not the app.

   The system shows a security prompt the first time you open DBCubby; the [front page](https://github.com/cj-fan-fan/dbcubby) says what to do. If you have 1.18.0 or later, just choose Check for Updates… in the app.

   **What’s new**

   （这里贴 notes.en.txt）
   ```
5. 点 **Save draft** 先存成草稿。8 个文件（上面 7 个，加 `THIRD-PARTY-NOTICES.txt`）都传完了、正文看过了再发布：选 **Set as the latest release**，不要勾 **Set as a pre-release**，点 **Publish release**。先发布再传的话，中间有一段时间应用查不到文件。

### 5. 上传以后核对

1. 重新下载一遍，放进一个新的空文件夹。用应用会用的地址，不用登录：

   ```sh
   V=1.18.0
   B=https://github.com/cj-fan-fan/dbcubby/releases
   mkdir -p ~/dbcubby-release/"$V"-check
   cd ~/dbcubby-release/"$V"-check
   curl -fL -O "$B/latest/download/latest.json"
   for f in DBCubby_"$V"_aarch64.dmg DBCubby_"$V"_aarch64.app.tar.gz DBCubby_"$V"_aarch64.app.tar.gz.minisig \
     DBCubby_"$V"_x64-setup.exe DBCubby_"$V"_x64-setup.exe.minisig SHA256SUMS.txt; do
     curl -fL -O "$B/download/v$V/$f"
   done
   ```
2. 核对（不用密钥，也不碰钥匙串）：

   ```sh
   V=1.18.0
   cd ~/db-client
   scripts/update-sign.sh verify ~/dbcubby-release/"$V"-check
   ```

   每一行都是 ✓ 才算好。dmg 的大小和 SHA-256 也写在签过名的那一段里：有人把 dmg 和 `SHA256SUMS.txt` 一起换掉，这里看得出来。
3. 用上一个版本的 DBCubby 点“检查更新…”，看得到新版本和更新说明，装一次，看“关于”里的版本号。

**1.18.0 是第一个能自己更新的版本**，没有更早的版本可以用来试。所以另外打一份版本号低一点的包，其他都和正式的一样（正式公钥、GitHub 的地址），真的从 GitHub 更新一次：

1. 打包。只能从提交打，放在 `src-tauri/target/update-check/`，不在要发布的文件夹里：

   ```sh
   cd ~/db-client
   scripts/update-check-build.sh mac 1.17.99
   scripts/update-check-build.sh windows 1.17.99
   ```

   文件名里有 `UPDATE-CHECK`，程序里也写着。它不能给别人：签名脚本见到它会停下，不签名，改了名也一样。

   放得比较深，用这条在“访达”里打开：

   ```sh
   open ~/db-client/src-tauri/target/update-check
   ```
2. Mac：先退出 DBCubby。双击 `DBCubby-UPDATE-CHECK_1.17.99_aarch64.zip`，把解出来的 DBCubby 拖进“应用程序”，选“替换”。打开它，“关于”里是 1.17.99。它用的是平时的连接和设置，macOS 会问一次能不能读钥匙串。
3. 点 **DBCubby › 检查更新…**，应该看到 1.18.0。点 **下载**，再点 **安装并重新打开**，“关于”里变成 1.18.0，就算走通了。
4. Windows 在虚拟机里同样做一遍，用 `DBCubby-UPDATE-CHECK_1.17.99_x64-setup.exe`。这时先不要开 AI 工具（Claude Code、Cursor 等）：这个包里给它们用的那部分以为自己是 1.18.0，装到一半有 AI 工具来调用，会把旧版重新打开。正式的包没有这个问题。
5. 试完把 `src-tauri/target/update-check` 删掉。

## 出了问题

**发出去的版本有问题。** 应用不会装比自己旧的版本，所以退不回去：修好以后发一个更高的版本号。来不及修时，先让它不再是最新的：

1. 打开那个 Release，点右上角的铅笔（**Edit**），勾上 **Set as a pre-release**，点 **Update release**。（已经发布的 Release，在网页上改不回草稿。）
2. 它还在 Releases 的列表里，点得进去，也能下载。所以正文最上面加一句“这个版本有问题，请先不要下载，等下一个版本”，中英都写。

`latest` 会指向它前面的那个版本：还没更新的人不会再看到它；已经装了的人不受影响，等下一个版本。

**前面没有别的版本时（1.18.0 就是）**，`latest.json` 会变成 404，`latest` 的网页会转到 Releases 的列表（2026-12-21 看过一个只有预发布的公开仓库，就是这样）。应用这时：

- 自动检查什么都不显示，每隔一小时再看一次。
- 自己点“检查更新…”，写的是“没能检查更新”“github.com 上现在找不到这个文件（404）。”，按钮只有“再试一次”和“关闭”，不会请人去下载页。

这样说得过去：没有说错，也不会装上别的东西。发出下一个版本以后就正常了，不用另外做什么。

**签名时说密钥和公钥不是一对。** 钥匙串里的不是现在用的那把。不要改 `src-tauri/update-key.pub`，用备份恢复。

**换了电脑，或者钥匙串里那条没了。** 先照上面“马上备份”的第 1 步关掉剪贴板历史，再运行：

```sh
cd ~/db-client
scripts/update-key.sh restore
```

它先问一句，这时还不要粘贴，照提示输入“恢复密钥”。等它要备份时，再从密码管理器里只复制 `dbcubby-update-key-1:` 开头的那一行，粘贴（不显示）。它先核对和代码里的公钥是不是一对，再存进钥匙串。用完照第 5 步清掉剪贴板和历史。

**密钥粘贴错了地方，屏幕上看得到。** 按 ⌘K 清屏。粘贴在了普通的命令行里的话，它还会写进终端的历史：

- 1.18.0 发布以前，直接换一把新的最省事，不影响任何人：先 `scripts/update-key.sh retire`，再 `scripts/update-key.sh create`，备份也重新做。公钥已经提交了的话，先请我们删掉 `src-tauri/update-key.pub`。
- 发布以后，关掉那个终端窗口，请我们把 `~/.zsh_history` 和 `~/.zsh_sessions` 里有 `dbcubby-update-key-1:` 的行删掉，不用打开看。拿不准就当成“密钥可能被别人拿到了”。

**密钥和备份都丢了。** 装着旧版的人再也收不到应用里的更新，只能请大家自己下载安装一次。他们的应用还会查到新的 `latest.json`，但那是用新密钥签的，旧应用认不出来，会说：“更新信息的签名不对，没有使用……先不要从下载页安装，过一天再试。”所以要在公开仓库的首页和 Release 里写明白：密钥换过，这一次要自己下载，附上 SHA-256。然后换一把新的：

1. 我们删掉 `src-tauri/update-key.pub` 并提交。
2. 从“第一次：更新签名密钥”重新做。

**密钥可能被别人拿到了。** 要快：拿到密钥的人只要还能改公开仓库里的文件，或者能改用户的网络，就能骗到用户。

1. 先改 GitHub 的密码，检查登录记录和仓库里的文件。
2. 我们删掉 `src-tauri/update-key.pub` 并提交。
3. 把钥匙串里旧的那把改名留着，不然下一步会说“已经有一把了”，打印出来的是 **旧的** 公钥：

   ```sh
   cd ~/db-client
   scripts/update-key.sh retire
   ```

   旧的那把改名时带着日期和时间，同一天可以停用不止一把。
4. 从“第一次：更新签名密钥”的第 2 步重新做。新的公钥和旧的不一样，才算换过了。

**换密钥，又不想让老用户手动重装。** 旧密钥还在手里时才行。**现在不做，真的要换密钥时才做**，签名工具和应用都要先改，先找我们：

1. 出一个过渡版：用旧密钥签，里面写的是新公钥。应用本身支持这样更新（1.18.0 起，见 [architecture.md](architecture.md)「更新」）。
2. 过渡版起，应用改读另一个文件 `latest-2.json`，不再读 `latest.json`。
3. 从过渡版起，每个 Release 都放两个文件：

   | 文件 | 谁签的 | 写的是哪一版 | 谁读 |
   | --- | --- | --- | --- |
   | `latest-2.json` | 新密钥 | 最新的版本 | 过渡版和以后的版本 |
   | `latest.json` | 旧密钥 | 一直是过渡版，每次原样再放一份 | 1.18.0 到过渡版之前的版本 |

4. 过渡版的 Release 和里面的文件不能删：老用户都要先更新到它，再更新到最新的。

不这样做会怎样：过渡版要是还读 `latest.json`，刚更新完的人点“检查更新…”会看到“签名不对……先不要从下载页安装”，其实什么问题都没有；等新密钥签的 `latest.json` 发出去，错过过渡版的人就再也更新不了，每次都是这一句。

密钥已经被别人拿到时，这样做也不能代替改 GitHub 的密码：那个人手里的旧密钥，老用户的应用在更新以前还是认的。

## 测试更新

不用公开仓库，也不用正式密钥：`scripts/update-test.sh`，在 `/tmp` 下面用它自己的密钥、证书和本机服务器。它编出来的包写着“更新测试版”，打包和签名脚本都不收。
