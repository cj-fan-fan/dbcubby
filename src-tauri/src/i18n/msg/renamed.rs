//! Texts of `renamed` (1.15.1: the app's new name; the old one open next to it).

msgs! {
    RENAMED_OLD_IS_OPEN: "{old} 还开着", "{old} is still open";
    RENAMED_QUIT_OLD_FIRST: "{old} 已经改名为 {app}，它们用的是同一份连接、密码和设置。两个同时开着，后保存的会盖掉先保存的。\n\n请先退出 {old}，再点「继续」。", "{old} is now called {app}. Both use the same connections, passwords and settings, so with both open the last one to save overwrites the other.\n\nQuit {old} first, then choose Continue.";
    RENAMED_APP_IS_OPEN: "{app} 已经开着", "{app} is already open";
    RENAMED_QUIT_OTHER_FIRST: "两个 {app} 同时开着，后保存的会盖掉先保存的连接和设置。\n\n请用已经打开的那个；或者先退出它，再点「继续」。", "With two copies of {app} open, the last one to save overwrites the other’s connections and settings.\n\nUse the one that’s open, or quit it first and choose Continue.";
    RENAMED_OTHER_NOT_ANSWERING: "已经有一个 {app} 开着，但没有响应。两个同时开着，后保存的会盖掉先保存的连接和设置，所以这个没有打开。\n\n请先退出那一个（它没有反应时，用「强制退出」结束它），再点「继续」。", "{app} is already open but isn’t responding. With two copies open, the last one to save overwrites the other’s connections and settings, so this one wasn’t opened.\n\nQuit the other one first (if it’s stuck, use Force Quit), then choose Continue.";
    RENAMED_CONTINUE: "继续", "Continue";
}
