//! Texts of `platform` and of the password file (`store/vault.rs`). Both are shown on Windows
//! only.

msgs! {
    PLATFORM_FILE_WAS_UNREADABLE: "这个文件刚才读不出来（可能被别的程序占用着），为了不盖掉里面的内容，没有写。关掉占用它的程序、重启 DBCubby 再试", "This file couldn’t be read earlier (another program may have it open), so it wasn’t written, to keep what’s in it. Close that program, restart DBCubby, and try again";
    PLATFORM_FILE_IN_USE: "没能保存：{file} 正被别的程序占用（杀毒、网盘或备份软件，或者在别处打开着）。原来的内容没有动，过一会儿再试", "Couldn’t save: another program is using {file} (antivirus, cloud sync or backup software, or it’s open somewhere). What was there is unchanged; try again in a moment";
    PLATFORM_NO_UNIX_SOCKETS: "Windows 上不能用 Unix socket 连接，请填主机名或 IP 地址", "Unix sockets can’t be used on Windows; enter a host name or IP address";
    PLATFORM_SHUTDOWN_BLOCKED: "还有没提交的事务或没保存的改动", "A transaction is open, or changes aren’t saved";
    PLATFORM_START_FAILED: "{name} 没能启动。\n\n{e}\n\n连接、设置和备份都没有改动。", "{name} couldn’t start.\n\n{e}\n\nYour connections, settings and backups weren’t changed.";
    PLATFORM_NO_WEBVIEW: "这台电脑上没有 Microsoft Edge WebView2 运行时，{name} 的窗口要靠它显示，所以没有打开。\n\n它是微软的免费组件。点“确定”打开微软的下载页，下载“Evergreen”版装好以后，再打开 {name}。\n\n这台电脑不能上网时，在能上网的电脑上打开下面的网址，下载“Evergreen Standalone Installer”（x64），拷过来安装：\n{url}", "This PC doesn’t have the Microsoft Edge WebView2 Runtime, which {name} needs to show its window, so it wasn’t opened.\n\nIt’s a free component from Microsoft. Choose OK to open Microsoft’s download page, install the Evergreen version, then open {name} again.\n\nIf this PC has no internet access, open the address below on one that does, download the Evergreen Standalone Installer (x64), and copy it over:\n{url}";
    PLATFORM_TRAY_OPEN: "打开 {name}", "Open {name}";
    PLATFORM_FOLDER_OPEN_TO_OTHERS: "这台电脑上的别的账户能改 {app} 的数据，而且没能改成只有你能用：\n\n{list}\n\n别的账户可能改掉连接的地址，这样密码会发到他们那里。\n\n建议把数据文件夹移回原来的位置，或者移到 NTFS 磁盘上你自己的文件夹里。\n\n仍然打开的话，定时任务、自动快照、清理没做完的恢复和 AI agent 访问这一次都停着。\n\n要仍然打开吗？选“否”就退出。", "Other accounts on this computer can change {app}’s data, and access couldn’t be limited to you:\n\n{list}\n\nThey could change the address of a connection, and your password would then be sent to them.\n\nMove the data folder back to where it was, or into a folder of your own on an NTFS drive.\n\nIf you open {app} anyway, scheduled tasks, automatic snapshots, cleaning up unfinished restores and AI agent access stay off this time.\n\nOpen it anyway? Choose No to exit.";
    PLATFORM_UNINSTALL_APP_OPEN: "{app} 还开着，所以数据没有删，应用会继续卸载。\n\n要删数据，退出 {app} 以后删掉这个文件夹：\n{dir}", "{app} is still open, so your data wasn’t deleted. The app itself will still be uninstalled.\n\nTo delete the data, exit {app}, then delete this folder:\n{dir}";
    PLATFORM_UNINSTALL_LINKS: "下面这些是指向别处的链接。只去掉了链接，它们指向的内容没有动。不再需要的话请自己删：\n\n{list}", "These were links to other places. Only the links were removed; what they lead to wasn’t touched. Delete it yourself if you no longer need it:\n\n{list}";
    PLATFORM_UNINSTALL_LEFT: "下面这些没能删掉，可能正被别的程序占用。请关掉那些程序，再自己删：\n\n{list}", "These couldn’t be deleted; another program may be using them. Close it, then delete them yourself:\n\n{list}";
    PLATFORM_UNINSTALL_MORE: "……还有 {n} 处", "… and {n} more";
    PLATFORM_UNINSTALL_KEY_GONE: "保存的密码已经删掉了。留下的内容里如果有加密的备份，以后打不开了。", "Your saved passwords were deleted. Any encrypted backups among what’s left can’t be opened anymore.";
    PLATFORM_UNINSTALL_KEY_KEPT: "保存密码的文件还在，所以它的密钥也留着。要彻底删掉，再到 Windows 的“凭据管理器”里删除“{key}”。", "The file with your saved passwords is still there, so its key was kept too. To remove that as well, delete “{key}” in Windows Credential Manager.";
    VAULT_NO_KEY: "凭据管理器里找不到 DBCubby 的主密钥（可能被清理软件或别的程序删了），已保存的密码解不开。密码文件还在，没有动它", "DBCubby’s master key is missing from Credential Manager (a cleanup tool or another program may have deleted it), so the saved passwords can’t be decrypted. The password file is still there and wasn’t changed";
    VAULT_OTHER_KEY: "凭据管理器里的主密钥和密码文件用的不是同一把（密码文件可能是从别的电脑或别的用户那里拷来的），已保存的密码解不开。密码文件没有动", "The master key in Credential Manager isn’t the one the password file was encrypted with (the file may have been copied from another PC or user), so the saved passwords can’t be decrypted. The password file wasn’t changed";
    VAULT_KEY_BAD: "凭据管理器里 DBCubby 的主密钥格式不对，已保存的密码解不开。密码文件没有动", "DBCubby’s master key in Credential Manager isn’t valid, so the saved passwords can’t be decrypted. The password file wasn’t changed";
    VAULT_DAMAGED: "密码文件损坏了，已保存的密码读不出来。文件没有动：{path}", "The password file is damaged, so the saved passwords can’t be read. The file wasn’t changed: {path}";
    VAULT_NEWER: "密码文件是更新版本的 DBCubby 写的，这个版本读不了。请更新 DBCubby。文件没有动", "The password file was written by a newer DBCubby and this version can’t read it. Update DBCubby. The file wasn’t changed";
    VAULT_KEY_STORE_FAILED: "现在用不了 Windows 凭据管理器：{e}", "Windows Credential Manager can’t be used right now: {e}";
    VAULT_KEY_READ_BACK_DIFFERS: "主密钥存进凭据管理器后读回来不一致，密码没有保存", "The master key read back from Credential Manager didn’t match, so the password wasn’t saved";
    VAULT_FILE_FAILED: "密码文件读写失败：{e}", "The password file couldn’t be read or written: {e}";
    VAULT_CHECK_FAILED: "新写的密码文件解不开，没有替换原来的", "The newly written password file couldn’t be decrypted, so the old one wasn’t replaced";
    VAULT_NOT_LOST: "密码文件现在能正常打开，不需要重新开始", "The password file opens normally; there’s no need to start over";
}
