// Only shown on Windows.
export default {
  menu: "菜单 (Alt)",
  troubleTitle: "已保存的密码打不开",
  /** 关于 DBCubby (1.17.0). */
  aboutVersion: "版本 {version}",
  aboutBuild: "构建 {build}",
  retry: "重试",
  startOver: "重新开始…",
  startOverTitle: "放弃已保存的密码，重新开始？",
  startOverMessage: "所有连接的密码和 AI 的 key 都要重新填一遍。备份的密钥也在这个文件里，重新开始后，以前的加密备份打不开（备份文件本身不会删）。",
  startOverDetail: "打不开的密码文件会改名留在原来的文件夹里，以后主密钥找回来了还能用。如果只是凭据管理器暂时用不了，先重启电脑再试。",
  startOverConfirm: "重新开始",
  folderTitle: "别的账户以前能改应用的数据",
  /** After a banner title, before its text (1.17.0). */
  folderTitleEnd: "。",
  folderClosed: "{folder} 这个文件夹以前别的账户也能改，已经改成只有你能用。请核对连接的地址和定时任务。核对之前，定时任务、自动快照和 AI agent 访问都停着。",
  folderLinks: "里面还有指向别处的链接，它们指向的内容没有检查：{links}",
  folderUnlinked: "去掉了放网页组件文件的文件夹里的链接：{links}。箭头后面那个文件夹没有动，里面的文件都还在。保存在应用窗口里的小设置会回到默认。",
  folderLinksTitle: "数据文件夹里有指向别处的链接",
  folderUnused: "这些文件夹指向别处：{links}。DBCubby 不会经过它们读写设置和备份（agent 的设置和记录也一样）。要备份，请先退出 DBCubby，再把它们改回普通文件夹。",
  folderLinkedFiles: "这些文件指向别处（箭头后面是它指向的文件）：{files}。DBCubby 照常读写它们指向的文件，请确认那里只有你能改。确认的方法：在文件资源管理器里找到箭头后面的那个文件，右键选「属性」，打开「安全」页，在上面的名单里逐个点一下，看下面「修改」那一行：打勾的只应该是你自己、SYSTEM 和 Administrators。如果还有 Users、Everyone 这类名字，或者你拿不准，就先退出 DBCubby，把箭头后面的文件复制过来，替换掉箭头前面的链接。",
  folderHeld: "核对之前，定时任务、自动快照和 AI agent 访问都停着。",
  folderConfirm: "已核对",
  folderOpenTitle: "别的账户能改应用的数据",
  folderOpen: "文件夹是 {folder}。这次运行里，定时任务、自动快照和 AI agent 访问都停着。",
  startedOver: "已重新开始。原来的密码文件留在：{path}",
} as const;
