// A name like a password's (a placeholder, a field, an argument), shared by what is kept locally
// (`keptLocally.ts`) and the report's errors (`report.ts`); no imports, so either can use it.

/** `:password`, `:db_pw`, `$api_key`, `:token`, `sshPassword`; in Chinese mima, kouling, mimi,
 * miyao (written as escapes: no Chinese outside the dictionaries). */
const SECRET_NAME = /pass|pw|secret|token|api.?key|credential|\u5bc6\u7801|\u53e3\u4ee4|\u79d8\u5bc6|\u5bc6\u94a5/i;

export function secretName(name: string): boolean {
  return SECRET_NAME.test(name.replace(/^[:$?@]/, ""));
}
