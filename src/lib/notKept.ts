// 1.17.0: what the backend stores instead of a statement (or a message) holding a password it
// can't hide exactly (`store::redact::NOT_KEPT`): fixed, in both languages, so it doesn't follow
// the language of the day it was written. Shown in the UI's own words; only exactly this text
// is it (a statement that merely contains it is a statement).
import { tr } from "@/i18n";

// "这条语句里有密码，没有记下 / Holds a password: not kept", written as escapes (no Chinese
// outside the dictionaries).
export const NOT_KEPT = "\u8fd9\u6761\u8bed\u53e5\u91cc\u6709\u5bc6\u7801\uff0c\u6ca1\u6709\u8bb0\u4e0b / Holds a password: not kept";

export function isNotKept(text: string | null | undefined): boolean {
  return text === NOT_KEPT;
}

/** The text as shown: the UI's words for [`NOT_KEPT`], anything else as it is. */
export function shownKept<T extends string | null | undefined>(text: T): T | string {
  return text === NOT_KEPT ? tr("common.notKept") : text;
}
