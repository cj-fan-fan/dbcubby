// Chinese text that may stay in src/ outside the dictionaries (checked by i18n.test.ts).
// Only what really has to be Chinese: words matched against data or other programs' output,
// and language names written in their own language; never other text shown to people. Every entry says why. `text` is the whole string literal (or a
// regular expression's source); `file` is relative to the repository.

export interface Allowed {
  file: string;
  text: string;
  reason: string;
}

export const ALLOWLIST: Allowed[] = [
  {
    file: "src/lib/secretName.ts",
    text: "/pass|pw|secret|token|api.?key|credential|\\u5bc6\\u7801|\\u53e3\\u4ee4|\\u79d8\\u5bc6|\\u5bc6\\u94a5/i",
    reason: "placeholder and argument names the owner wrote (:密码, :口令…) are matched to keep passwords out of storage and out of the report; never shown",
  },
  {
    file: "src/components/settings/SettingsDialog.tsx",
    text: "中文",
    reason: "the language picker names each language in itself, as macOS does, so it can be found whatever the current language",
  },
  {
    file: "src/components/notes/NotesTabView.tsx",
    text: "/[=\\uFF1D]/",
    reason: "value meanings typed as 1＝待支付: a Chinese input method types the full-width equals sign; parsing what the owner typed",
  },
  {
    file: "src/components/notes/NotesTabView.tsx",
    text: "/[,\\uFF0C\\u3001\\s]+/",
    reason: "lists the owner types (related tables) may be separated by full-width commas or 、 from a Chinese input method",
  },
  {
    file: "src/components/notes/NotesTabView.tsx",
    text: "/[,\\uFF0C\\u3001]/",
    reason: "lists the owner types (a term’s tables) may be separated by full-width commas or 、 from a Chinese input method",
  },
  {
    file: "src/components/tabs/TableTabView.tsx",
    text: "/^(.*?)((?:ALTER|CREATE)\\s.+?)([\\u3002.]?)$/s",
    reason: "splits the statement off a hint that ends with a full stop, which is 。 in the Chinese UI and . in English (display only)",
  },
  {
    file: "src/i18n/index.ts",
    text: "/[\\u3002\\uFF01\\uFF1F\\uFF1B\\uFF1A\\uFF0C\\u3001\\uFF09\\u300D\\u300F\\u2026]$/",
    reason: "joinSentences: no space after a full-width stop or bracket, which only Chinese text ends with",
  },
  {
    file: "src/lib/schemaDiff.ts",
    text: "/[,\\uFF0C\\s]+/",
    reason: "include / exclude patterns the owner types may be separated by full-width commas from a Chinese input method",
  },
  {
    file: "src/lib/backup.ts",
    text: "/[\\uFF09\\u300D\\u300F\\u3011\\u300B]$/",
    reason: "full-width closing brackets that end a translated phrase carry their own spacing, so the separator after them drops its space (matched against text, never shown)",
  },
  {
    file: "src/lib/notKept.ts",
    text: "\u8fd9\u6761\u8bed\u53e5\u91cc\u6709\u5bc6\u7801\uff0c\u6ca1\u6709\u8bb0\u4e0b / Holds a password: not kept",
    reason: "1.17.0: the fixed text the backend stores in place of a statement holding a password (store::redact::NOT_KEPT); matched by exact equality to show the UI's own words instead, never shown itself",
  },
];
