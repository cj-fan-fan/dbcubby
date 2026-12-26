# Additional permission: WebView2Loader (Windows)

DBCubby is licensed under the GNU General Public License version 3 only ([LICENSE](LICENSE)). This file adds one permission to it, for one component. The English text below is the one that applies; the Chinese after it is a translation.

## Additional permission under GNU GPL version 3 section 7

If you modify this Program, or any covered work, by linking or combining it with WebView2Loader from the Microsoft WebView2 SDK (or a modified version of that library), containing parts covered by the terms of the Microsoft WebView2 SDK license, the licensors of this Program grant you additional permission to convey the resulting work.

## Why

On Windows, DBCubby shows its window through Microsoft Edge WebView2. The installer carries `WebView2Loader.dll`, which finds the WebView2 Runtime on the computer and starts it. Microsoft publishes that file only in compiled form, under its own license (a BSD-style license, included in the third-party notices). Without this permission, someone passing on the Windows installer, or a modified version of it, would be asked by the GPL for source code of that file that they can't get.

As section 7 of the GPL allows, whoever passes on a copy may remove this permission from it.

---

# 额外许可：WebView2Loader（Windows）

DBCubby 采用 GNU 通用公共许可证第 3 版，且仅限第 3 版（[LICENSE](LICENSE)）。这个文件在它上面为一个组件加一条许可。以上面的英文为准，下面的中文是翻译。

## 按 GNU GPL 第 3 版第 7 条给出的额外许可

如果你修改本程序或任何受本许可保护的作品，把它与微软 WebView2 SDK 中的 WebView2Loader（或该库的修改版本）链接或组合，而其中含有受微软 WebView2 SDK 许可条款约束的部分，本程序的许可人额外许可你传递由此得到的作品。

## 为什么

在 Windows 上，DBCubby 的窗口靠微软 Edge WebView2 显示。安装包里带着 `WebView2Loader.dll`，它负责找到电脑上的 WebView2 运行时并启动它。微软只提供这个文件编译好的版本，用的是微软自己的许可（BSD 式条款，原文在第三方许可说明里）。没有这条许可，别人转发 Windows 安装包或者改过的版本时，GPL 会要求他们给出这个文件的源码，而他们拿不到。

按 GPL 第 7 条，转发的人可以从自己转发的那一份里去掉这条许可。
