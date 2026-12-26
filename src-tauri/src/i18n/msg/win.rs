//! Windows' wording: the entries whose text names something that has another name there
//! (Finder, the keychain, the Applications folder, keys). Same key as the entry it replaces,
//! same placeholders. `i18n::tests` checks that no text shown on Windows still names a thing of
//! macOS, so a new text that does needs an entry here (docs/i18n-glossary.md has the words).

msgs! {
    AGENT_ADD_RELEASE_BUILD_DB_CLIENT: "请在正式版（安装好的 DBCubby）里添加", "Add it from the release build (the installed DBCubby)";
    AGENT_DEVELOPMENT_BUILD_CLIENT_USE_PATH: "这是开发版：客户端里请使用正式版（安装好的 DBCubby）的路径。", "This is a development build: in the client, use the path of the release build (the installed DBCubby).";
    AGENT_DRAG_DB_CLIENT_INTO_APPLICATIONS: "请先用安装程序安装 DBCubby", "Install DBCubby with its installer first";
    AGENT_DRAG_DB_CLIENT_INTO_APPLICATIONS_FOLDER: "请先用安装程序安装 DBCubby，再打开安装好的那个来添加：客户端会记住程序的位置。", "Install DBCubby with its installer first, then open the installed one and add it: the client remembers where the program is.";
    AGENT_REGISTRATION_UNCLEAR: "没有改成，请打开用户文件夹里的 .claude.json 看一下", "The registration wasn’t changed; open .claude.json in your user folder and take a look";
    AI_FILL_API_KEY_SETTINGS_AI: "在 设置 › AI 里填上 API key（加密保存在这台电脑上）。", "Fill in the API key in Settings › AI (it’s stored encrypted on this PC).";
    AI_K_KEY_KEYCHAIN_NOT_SHOWN: "{k}: （已保存的 key，不显示）\n", "{k}: (saved key, not shown)\n";
    COMMANDS_CANT_OPEN_SYSTEM_SETTINGS_E: "打不开 Windows 设置：{e}", "Can’t open Windows Settings: {e}";
    COMMANDS_CANT_SHOW_FINDER_E: "无法在文件资源管理器中显示：{e}", "Can’t show in File Explorer: {e}";
    BACKUP_KEY_NOT_STORED: "备份密钥没能存进密码文件，这次没有备份：{message}", "The backup key couldn’t be saved to the password file, so nothing was backed up: {message}";
    BACKUP_KEY_READ_BACK_DIFFERS: "备份密钥存进密码文件后读回来不一致，这次没有备份", "The backup key read back from the password file didn’t match, so nothing was backed up";
    BACKUP_KEY_MISSING: "找不到这台电脑上的备份密钥（密码文件可能被删了或重新开始过），备份打不开", "The backup key of this PC is missing (the password file may have been deleted or started over), so the backup can’t be opened";
    BACKUP_KEY_BAD: "密码文件里的备份密钥格式不对", "The backup key in the password file isn’t valid";
    BACKUP_OTHER_KEY: "这份备份是用另一把密钥（另一台电脑或重装前）加密的，打不开", "This backup was encrypted with a different key (another computer, or before a reinstall), so it can’t be opened";
    BACKUP_KEY_CHANGED: "密码文件里的备份密钥和现在这些备份用的不是同一把（密码文件可能重新开始过，或从旧的副本恢复过），这些备份打不开，也不能做新备份。可以把它们放在一边重新开始；放在一边的备份以后换回当时的密钥还能打开", "The backup key in the password file isn’t the one these backups were made with (the file may have been started over or restored from an older copy), so they can’t be opened and no new backup can be made. Set them aside and start over; backups set aside open again with the key they were made with";
    BACKUP_KEY_LOST: "备份密钥找不到了（密码文件可能被删了或重新开始过）：这台电脑上已有的备份打不开，改之前的备份也做不了。可以在“备份和恢复”里放弃旧备份、重新开始", "The backup key is missing (the password file may have been deleted or started over): the backups on this PC can’t be opened, and backups before changes can’t be made. You can set the old backups aside and start over in Backup & Restore";
    DRIVERS_CLICK_REFRESH_DROP_CHANGES_DOCUMENT: "点“刷新”放下这份文档的改动、读出现在的值（Ctrl+Z 能找回改动）；或者“强制覆盖”，只写入你改过的字段。", "Click Refresh to drop your changes to this document and read its current value (Ctrl+Z brings your changes back); or Force Overwrite to write only the fields you changed.";
    MENU_QUIT: "退出 {name}", "Exit {name}";
    MENU_RECT_SELECT_HINT: "按住 Alt 拖动：按列（矩形）选择", "Alt+Drag to Select a Column (Rectangle)";
    MENU_AI_ASK: "AI 写查询…（编辑器里 Ctrl+I）", "Ask AI to Write a Query… (Ctrl+I in the Editor)";
    MACOS_DEV_BUILD_ISNT_PACKAGED_APP: "这个 DBCubby 不是用安装程序装的，Windows 不让它发通知", "This DBCubby wasn’t installed with its installer, and Windows doesn’t let it send notifications";
    RENAMED_QUIT_OTHER_FIRST: "已经有一个 {app} 开着。两个同时开着，后保存的会盖掉先保存的连接和设置，所以这个没有打开。\n\n请用已经开着的那个（在任务栏上）；或者先退出它，再点「重试」；点「取消」则不打开。", "{app} is already open. With two copies open, the last one to save overwrites the other’s connections and settings, so this one wasn’t opened.\n\nUse the one that’s open (it’s in the taskbar), or exit it first and choose Retry, or Cancel to leave it.";
    RENAMED_OTHER_NOT_ANSWERING: "已经有一个 {app} 开着，但没有响应。两个同时开着，后保存的会盖掉先保存的连接和设置，所以这个没有打开。\n\n请先退出那一个（它没有反应时，在任务管理器里结束它），再点「重试」；点「取消」则不打开。", "{app} is already open but isn’t responding. With two copies open, the last one to save overwrites the other’s connections and settings, so this one wasn’t opened.\n\nExit the other one first (if it’s stuck, end it in Task Manager), then choose Retry, or Cancel to leave it.";
    SSH_APPS_STARTED_FINDER_CANT_SEE: "Windows 自带的 ssh-agent 服务默认是停用的。可以：在“服务”里把 OpenSSH Authentication Agent 设为自动并启动，再用 ssh-add 加上密钥；或者打开 1Password 之类应用的 SSH 代理；或者改用私钥文件。", "Windows’ own ssh-agent service is off by default. You can: set OpenSSH Authentication Agent to Automatic in Services and start it, then add your key with ssh-add; or turn on the SSH agent of an app such as 1Password; or use a private key file instead.";
    STORE_FILE_MAY_HAVE_BEEN_EXPORTED: "这个文件可能是更新版本的 DBCubby 导出的：先更新这台电脑上的 DBCubby，再导入。", "This file may have been exported by a newer DBCubby: update DBCubby on this PC, then import.";
    STORE_FILE_WAS_EXPORTED_NEWER_DB: "这个文件是更新版本的 DBCubby 导出的：先把这台电脑上的 DBCubby 更新到同一版本，再导入。", "This file was exported by a newer DBCubby: update DBCubby on this PC to the same version, then import.";
    STORE_KEYCHAIN_ACTION_FAILED_E: "密码{action}失败：{e}", "Password store {action} failed: {e}";
    STORE_NO_CONNECTIONS_WERE_IMPORTED_EXPORT: "没有导入任何连接。请在原来的电脑上重新导出一份，再拷过来。", "No connections were imported. Export a new copy on the original computer and copy it over again.";
}
