import type zh from "../zh/report";
import type { Strings } from "../types";

export default {
  paletteCommand: "Report a Problem",
  paletteCommandKeywords: "report problem bug feedback diagnostics error log help",
  title: "Report a Problem",
  intro: "Below is a problem report you can save and attach when you ask for help. DBCubby doesn’t send it anywhere. It has no passwords, addresses, ports or accounts.",
  names: "Include database and table names",
  raw: "Include the databases’ own error messages",
  rawHint: "They can contain data, such as a duplicate email address.",
  generating: "Generating…",
  feedback: "Open Feedback Page",
  feedbackHint: "Opens in your browser; DBCubby sends nothing along. Everyone can read what’s there: don’t post passwords, connection addresses or real data, and look through the report before you attach it.",
  feedbackFailed: "Couldn’t open the browser: {message}",
  fileType: "Text File",
  save: "Save…",
  saved: "Saved: {path}",
  saveFailed: "Couldn’t save: {message}",
} satisfies Strings<typeof zh>;
