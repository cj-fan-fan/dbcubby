<a id="中文"></a>

**中文** | [English](#english)

# 参与 DBCubby

谢谢你愿意帮忙。问题、建议和代码都欢迎。

## 先说一声

- **问题和建议**：到 [Issues](https://github.com/cj-fan-fan/dbcubby/issues) 开一个。Issues 是公开的，不要贴密码、连接地址、key 或真实数据。
- **安全问题**：不要开 Issue，照 [SECURITY.md](SECURITY.md) 私下报告。
- **代码**：错字、明显的 bug 可以直接发 Pull Request。大一点的改动（新功能、改界面、改数据格式）请先开 Issue 说想怎么改，商量好再写，免得白做。

## 编译和测试

怎么准备环境、运行开发版、打包，见首页的[「从源码运行」](README.md#from-source)和[「开发与验证」](README.md#development)。提交前这四条都要过：

```sh
npm run build
npm test
cd src-tauri
cargo test
cargo clippy --all-targets -- -D warnings
```

改了 `tools/update-signer/`，在那个文件夹里也跑一遍 `cargo test` 和 `cargo clippy --all-targets -- -D warnings`。数据库集成测试默认跳过；改了某一种库的代码，最好用 `docker-compose.yml` 里的测试库跑一下那一种（首页「开发与验证」里有环境变量的说明）。

## 写代码时请注意

- **界面文字中英两份**：前端在 `src/i18n/zh`、`src/i18n/en`，后端在 `src-tauri/src/i18n/msg/`。提到访达、钥匙串这类 Mac 上的说法时，还要在 `src/i18n/win/` 里写 Windows 的说法。说大白话，用词照 [docs/i18n-glossary.md](docs/i18n-glossary.md)。漏了的话 `npm test` 和 `cargo test` 会失败。
- **只和系统有关的代码**放在 `src-tauri/src/platform/`，别处调用它。
- **数据文件**：新版本写出的文件，上一个版本必须还能读；不要改已有字段的类型。新文件、新字段要加兼容测试（参考 `src-tauri/tests/compat_*.rs`）。
- **开发版的数据**：开发版的连接列表 `connections.json` 和装好的 DBCubby 是同一个文件；自己打的包和正式版用同一个数据文件夹和同一项钥匙串。改数据格式时，请设环境变量 `DBCLIENT_DEV_DATA_ROOT` 指向一个空文件夹，或者换一个标识，免得写坏正式版的数据。
- **示例和测试只用编造的数据**，不放真实的连接、密码和 key。测试里看起来像密钥的值要拼出来写（比如 `concat!("sk_", "live_", …)`），不然密钥扫描会把它当成真的。可以用 [gitleaks](https://github.com/gitleaks/gitleaks) 自己查：`gitleaks dir . --config .gitleaks.toml`。
- **每个修复都带一个测试**：先确认它在没修的代码上会失败。
- 改动之前读一下 [docs/architecture.md](docs/architecture.md) 和对应功能的文档。

## Pull Request 怎么并进来

这个仓库每发一个版本更新一次。你的 Pull Request 看过、讨论好以后，改动会并进下一个版本，跟着那个版本一起出现在这里；然后 Pull Request 会被关闭，GitHub 上显示的是“Closed”而不是“Merged”。这一版的提交说明和[更新记录](docs/CHANGELOG.md)里会写明包含了你的改动。

## 许可

- DBCubby 采用 [GPL-3.0](LICENSE)（只限第 3 版）。你提交的代码、文档和其他内容，按同样的条款授权：GPL-3.0-only。发 Pull Request 就表示你同意这样授权，并且有权这样授权（是你自己写的，或者来源的许可允许）。
- 另外，你的贡献也附带 [LICENSE-WEBVIEW2.md](LICENSE-WEBVIEW2.md) 里的额外许可，这样 Windows 版才能和微软的 WebView2Loader 一起发布。
- 别人的代码请写明来源和许可，并且要能和 GPL-3.0 一起用。
- “DBCubby”这个名字和小熊图标不随许可授权，见 [TRADEMARKS.md](TRADEMARKS.md)。

## 行为准则

参与这个项目，请遵守[行为准则](CODE_OF_CONDUCT.md)。

---

<a id="english"></a>

[中文](#中文) | **English**

# Contributing to DBCubby

Thanks for helping. Bug reports, ideas and code are all welcome.

## Before you start

- **Bugs and ideas**: open an [issue](https://github.com/cj-fan-fan/dbcubby/issues). Issues are public: don't paste passwords, connection strings, keys or real data.
- **Security problems**: don't open an issue; report them privately as described in [SECURITY.md](SECURITY.md).
- **Code**: typos and obvious bugs can go straight to a pull request. For anything bigger (a new feature, a change to the interface or to a data format), please open an issue first and say what you have in mind, so that nobody does work that can't be used.

## Building and testing

Setting up, running the development build and packaging are described on the front page under [Running from source](README.en.md#from-source) and [Development and checks](README.en.md#development). All four of these must pass before you commit:

```sh
npm run build
npm test
cd src-tauri
cargo test
cargo clippy --all-targets -- -D warnings
```

If you changed `tools/update-signer/`, run `cargo test` and `cargo clippy --all-targets -- -D warnings` in that folder as well. Database integration tests are skipped unless set up; if you changed the code for one kind of database, please run its tests against the test databases in `docker-compose.yml` (the environment variables are on the front page under Development and checks).

## While you write

- **Every piece of interface text in Chinese and English**: the frontend in `src/i18n/zh` and `src/i18n/en`, the backend in `src-tauri/src/i18n/msg/`. Mac-only words such as Finder or Keychain also need the Windows wording in `src/i18n/win/`. Use plain words and the terms in [docs/i18n-glossary.md](docs/i18n-glossary.md). `npm test` and `cargo test` fail when something is missing.
- **Code that depends on the operating system** goes in `src-tauri/src/platform/`; everything else calls it.
- **Data files**: what a new version writes, the previous version must still read; don't change the type of an existing field. A new file or field needs a compatibility test (see `src-tauri/tests/compat_*.rs`).
- **Data of the development build**: its connection list, `connections.json`, is the same file the installed DBCubby uses, and a package you build yourself shares the data folder and the Keychain item with the official one. When you change a data format, set the environment variable `DBCLIENT_DEV_DATA_ROOT` to an empty folder, or use another identifier, so the official version's data isn't damaged.
- **Only made-up data in examples and tests**: no real connections, passwords or keys. Test values that look like secrets are built from pieces (for example `concat!("sk_", "live_", …)`), or secret scanners take them for real ones. You can check with [gitleaks](https://github.com/gitleaks/gitleaks): `gitleaks dir . --config .gitleaks.toml`.
- **Every fix comes with a test** that fails without the fix.
- Before changing something, read [docs/architecture.md](docs/architecture.md) and the document of that feature.

## How pull requests get in

This repository is updated once for each release. When a pull request has been looked at and agreed on, the change goes into the next version and appears here with it; the pull request is then closed, so GitHub shows "Closed", not "Merged". The commit of that version and the [changelog](docs/CHANGELOG.md) say that your change is in it.

## License

- DBCubby is licensed under the [GPL-3.0](LICENSE) (version 3 only). Code, documentation and anything else you contribute is licensed under the same terms: GPL-3.0-only. By opening a pull request you agree to this and confirm that you may (you wrote it, or its source's license allows it).
- Your contribution also comes with the additional permission in [LICENSE-WEBVIEW2.md](LICENSE-WEBVIEW2.md), so that the Windows version can be passed on together with Microsoft's WebView2Loader.
- Code from elsewhere needs its source and license named, and the license must work with the GPL-3.0.
- The name "DBCubby" and the bear icon are not licensed with the code; see [TRADEMARKS.md](TRADEMARKS.md).

## Code of conduct

Please follow the [code of conduct](CODE_OF_CONDUCT.md) when taking part in this project.
