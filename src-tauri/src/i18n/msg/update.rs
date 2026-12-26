//! Updates from inside the app (1.18.0): why one can't be looked for, downloaded or installed.
//! `UPDATE_MAC_…` are only shown on macOS, `UPDATE_WIN_…` only on Windows.

msgs! {
    UPDATE_NONE_IN_THIS_BUILD: "这是开发版，没有更新功能。", "This is a development build; it doesn’t update itself.";
    UPDATE_NONE_SELF_BUILT: "这是自己编译的版本，不会自动更新。新版本请到下载页面看。", "This is a self-built copy; it doesn’t update itself. New versions are on the download page.";
    UPDATE_NO_NAME: "查不到 {host} 的地址。可能没有联网，或者 DNS 有问题。", "Couldn’t find the address of {host}. This computer may be offline, or DNS isn’t working.";
    UPDATE_UNREACHABLE: "连不上 {host}：{why}", "Couldn’t connect to {host}: {why}";
    UPDATE_TIMEOUT: "{host} 太久没有回应。", "{host} took too long to answer.";
    UPDATE_PROXY: "系统里设置的代理 {at} 没有接通：{why}", "The proxy set in the system, {at}, didn’t connect: {why}";
    UPDATE_PROXY_LOGIN: "系统里设置的代理 {at} 要用户名和密码，DBCubby 没有。", "The proxy set in the system, {at}, wants a user name and password, which DBCubby doesn’t have.";
    UPDATE_UNUSED_PROXY: "系统里设置的是自动配置脚本（PAC）或 SOCKS 代理，检查更新用不了这两种，所以是直接连的。", "The system is set to use an automatic configuration script (PAC) or a SOCKS proxy. Checking for updates can’t use either, so it connected directly.";
    UPDATE_CERTIFICATE: "{host} 的证书不可信，所以没有继续。可能是公司网络或安全软件在中间检查流量，或者这台电脑的日期不对。", "The certificate of {host} isn’t trusted, so it stopped there. A company network or security software may be inspecting the traffic, or this computer’s date is wrong.";
    UPDATE_NOT_FOUND: "{host} 上现在找不到这个文件（404）。", "{host} doesn’t have this file right now (404).";
    UPDATE_STATUS: "{host} 回答了错误 {status}。", "{host} answered with error {status}.";
    UPDATE_REDIRECT: "服务器转到了不是 HTTPS 的地址，或者一直转不到头，所以没有继续。", "The server sent it on to an address that isn’t HTTPS, or kept sending it on, so it stopped there.";
    UPDATE_CUT: "传到一半，连接断了。", "The connection was lost partway through.";
    UPDATE_TOO_LARGE: "服务器发来的内容比应有的大，所以停下了。", "The server sent more than it should have, so it stopped there.";
    UPDATE_GARBLED: "收到的不是正常的回答。可能是网络的登录页或代理换掉了它。", "What came back isn’t a proper answer. A network sign-in page or a proxy may have replaced it.";
    UPDATE_MALFORMED: "更新信息的内容不对，没有使用。先不要从下载页安装，过一天再试。", "The update information isn’t valid, so it wasn’t used. Don’t install from the download page for now; try again in a day.";
    UPDATE_NEWER_FORMAT: "更新信息的格式这个版本不认识，请到下载页手动下载。", "This version doesn’t know the format of the update information. Download the new version from the download page.";
    UPDATE_SIGNATURE: "更新信息的签名不对，没有使用。它可能在路上被改过，或者不是 DBCubby 发布的。先不要从下载页安装，过一天再试。", "The signature of the update information is wrong, so it wasn’t used. It may have been changed on the way, or DBCubby didn’t publish it. Don’t install from the download page for now; try again in a day.";
    UPDATE_NO_PACKAGE: "这个新版本没有给这个系统的安装文件。", "The new version has no package for this system.";
    UPDATE_PACKAGE_DIFFERS: "下载的文件和发布的不一样，没有使用。可以再试一次。还是这样的话，先不要从下载页安装，过一天再试。", "The downloaded file isn’t the one that was published, so it wasn’t used. You can try again. If it stays like this: Don’t install from the download page for now; try again in a day.";
    UPDATE_PACKAGE_SIGNATURE: "下载的文件签名不对，没有使用。它可能被换过，或者不是 DBCubby 发布的。先不要从下载页安装，过一天再试。", "The downloaded file’s signature is wrong, so it wasn’t used. It may have been replaced, or DBCubby didn’t publish it. Don’t install from the download page for now; try again in a day.";
    UPDATE_PACKAGE_OTHER: "下载的文件是给别的版本或别的系统的，没有使用。先不要从下载页安装，过一天再试。", "The downloaded file is for another version or another system, so it wasn’t used. Don’t install from the download page for now; try again in a day.";
    UPDATE_SYSTEM: "DBCubby {version} 需要 {needs} 或更新的系统，这台电脑是 {has}。", "DBCubby {version} needs {needs} or later; this computer has {has}.";
    UPDATE_SPACE: "磁盘空间不够：更新要 {needs}，现在还剩 {free}。", "Not enough disk space: the update needs {needs}, and {free} is left.";
    UPDATE_MAC_NO_BUNDLE: "这个 DBCubby 不是从应用包里运行的，没法更新自己。", "This DBCubby isn’t running from an app bundle, so it can’t update itself.";
    UPDATE_MAC_TRANSLOCATED: "下载以后没有挪过地方，macOS 就从一个临时位置运行 DBCubby，这样没法更新。", "DBCubby was opened where it was downloaded, so macOS runs it from a temporary place, where it can’t be updated.";
    UPDATE_MAC_READ_ONLY: "DBCubby 在一个只读的磁盘上（比如直接从 dmg 里打开），这样没法更新。", "DBCubby is on a disk that can’t be written to (opened inside the dmg, for example), so it can’t be updated.";
    UPDATE_MAC_ELSEWHERE: "DBCubby 不在“应用程序”文件夹里，这样没法在应用里更新。它现在在：{at}", "DBCubby isn’t in the Applications folder, so it can’t be updated from inside the app. It’s at {at}";
    UPDATE_MAC_MOVE_TO_APPLICATIONS: "请退出 DBCubby，把它拖到“应用程序”文件夹，再从那里打开。连接和设置都会在。", "Quit DBCubby, drag it to the Applications folder, and open it from there. Your connections and settings stay.";
    UPDATE_NO_ACCESS: "这个账户不能改 {at}，没法在应用里更新。请用管理员账户更新，或者到下载页手动下载安装。", "This account can’t change {at}, so DBCubby can’t be updated from inside the app. Update from an administrator account, or download and install it by hand.";
    UPDATE_UNPACK: "新版本没能解开，没有安装，现在的 DBCubby 没有动：{why}", "The new version couldn’t be unpacked, so it wasn’t installed. The DBCubby you have wasn’t changed: {why}";
    UPDATE_CONTENTS: "文件里的应用和说好的不一样，没有安装，现在的 DBCubby 没有动：{why}", "The app in the file isn’t what it should be, so it wasn’t installed. The DBCubby you have wasn’t changed: {why}";
    UPDATE_MAC_CODESIGN: "新版本没有通过 macOS 的签名检查，没有安装，现在的 DBCubby 没有动：{why}", "The new version didn’t pass macOS’s code signature check, so it wasn’t installed. The DBCubby you have wasn’t changed: {why}";
    UPDATE_SWAP: "没能换成新版本，现在的 DBCubby 没有动：{why}", "The new version couldn’t be put in place. The DBCubby you have wasn’t changed: {why}";
    UPDATE_SWAPPED_BACK: "新版本换上去以后检查没有通过，已经换回现在的 DBCubby：{why}", "The new version didn’t pass the check once it was in place, so the DBCubby you had was put back: {why}";
    UPDATE_STUCK: "新版本换上去以后检查没有通过，也没能换回来：{why}\n原来的 DBCubby 留在：{old}\n请先不要退出，到下载页下载后重新安装一次。连接和设置没有动。留着的那一份 30 天后自动删掉。", "The new version didn’t pass the check once it was in place, and the old one couldn’t be put back: {why}\nThe DBCubby you had is kept at {old}\nDon’t quit yet: download DBCubby from the download page and install it again. Your connections and settings weren’t changed. The kept copy is deleted after 30 days.";
    UPDATE_NOT_FINISHED: "安装没有做完。", "The installation wasn’t finished.";
    UPDATE_WIN_NOT_INSTALLED: "这个 DBCubby 不是用安装程序装在这里的，没法在应用里更新：{at}\n请到下载页下载安装程序装一次。连接和设置都会在。", "This DBCubby wasn’t put here by Setup, so it can’t be updated from inside the app: {at}\nDownload Setup from the download page and install it once. Your connections and settings stay.";
    UPDATE_WIN_START: "安装程序没有启动，没有安装，DBCubby 也没有退出：{why}", "Setup didn’t start, so nothing was installed and DBCubby stayed open: {why}";
    UPDATE_WIN_ENDED: "它还没开始安装就结束了（代码 {code}）。", "It ended before it began to install (code {code}).";
    UPDATE_WIN_SILENT: "等了一分半钟，它还没有开始安装，已经停掉它。可能是杀毒软件在检查它，可以过一会儿再试。", "It hadn’t begun to install after a minute and a half, so it was stopped. A virus scanner may be checking it; try again in a while.";
    UPDATE_WIN_SCANNER: "杀毒软件拦住了安装程序，或者把它拿走了。", "Your virus scanner blocked Setup, or took it away.";
    UPDATE_WIN_POLICY: "这台电脑的设置不允许运行这个安装程序（智能应用控制，或者公司的规定）。", "This PC’s settings don’t allow Setup to run (Smart App Control, or your company’s rules).";
    UPDATE_WIN_STILL_OPEN: "等了一分钟，DBCubby 还没有退出，所以没有装。", "DBCubby hadn’t quit after a minute, so it wasn’t installed.";
    UPDATE_WIN_HELD: "DBCubby 的文件被别的程序占着，没能换成新的。", "Another program was using DBCubby’s files, so they couldn’t be replaced.";
    UPDATE_WIN_WRITE: "新文件没能写到安装文件夹里，可能是磁盘满了。", "The new files couldn’t be written to the installation folder. The disk may be full.";
    UPDATE_WIN_ABORTED: "安装程序中途停下了。", "Setup stopped partway through.";
    UPDATE_WIN_UNDER_WAY: "正在更新到 DBCubby {to}，装好以后它会自己打开。", "Updating to DBCubby {to}. It opens by itself when that is done.";
}
