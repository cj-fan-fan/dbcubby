// 报告问题（1.17.0）：诊断信息对话框。
export default {
  paletteCommand: "报告问题",
  paletteCommandKeywords: "report problem bug 报告 问题 反馈 诊断 出错 日志 求助",
  title: "报告问题",
  intro: "下面是一份诊断信息，可以存成文件，附在你的求助里。DBCubby 不会把它发到任何地方。里面没有密码、地址、端口和账号。",
  names: "放进库名和表名",
  raw: "放进数据库原样的报错文字",
  rawHint: "可能带着数据，比如重复的邮箱。",
  generating: "正在生成…",
  // 1.18.0：公开的反馈页面
  feedback: "打开反馈页面",
  feedbackHint: "在浏览器里打开，DBCubby 不带任何内容过去。那里所有人都看得见：不要贴密码、连接地址和真实数据，诊断信息先看一遍再附。",
  feedbackFailed: "没能打开浏览器：{message}",
  fileType: "文本文件",
  save: "保存…",
  saved: "已存好：{path}",
  saveFailed: "没存成：{message}",
} as const;
