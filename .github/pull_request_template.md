<!-- 中英文都可以 / Chinese or English is fine. 参与方式见 CONTRIBUTING.md / See CONTRIBUTING.md. -->

## 改了什么、为什么 / What changed and why

<!-- 有对应的 Issue 就写上编号 / Link the issue if there is one: #123 -->

## 检查 / Checks

- [ ] `npm run build`、`npm test`、`cargo test`、`cargo clippy --all-targets -- -D warnings` 都过了 / all pass
- [ ] 修复带了一个测试，没修以前它会失败 / A fix comes with a test that fails without it
- [ ] 新的界面文字有中文和英文两份，Mac 上的说法也写了 Windows 的（`src/i18n/win/`）/ New interface text is in Chinese and English, with the Windows wording for Mac-only words
- [ ] 改了数据文件的格式：上一个版本还能读，加了兼容测试；没改就不用勾 / If a data format changed: the previous version still reads it, with a compatibility test (leave unticked if not)
- [ ] 示例和测试里只有编造的数据，像密钥的值是拼出来的 / Only made-up data in examples and tests; values that look like secrets are built from pieces

## 许可 / License

- [ ] 我同意这个贡献按 GPL-3.0-only 授权，附带 LICENSE-WEBVIEW2.md 里的额外许可，并且我有权这样授权 / I agree that this contribution is licensed under GPL-3.0-only with the additional permission in LICENSE-WEBVIEW2.md, and I have the right to license it so
