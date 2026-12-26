// A file that isn't surely in one encoding and has only a few words that could tell, or is GBK but
// for a few places that could be UTF-8 (1.15.2):
// the backend stops before writing anything (`FILE_ENCODING_CONFIRM`) and the user looks at them.
import { confirmAction } from "@/components/ui/confirm";
import { joinSentences, tr } from "@/i18n";
import type { Done } from "@/lib/transfer";
import { useTransfers } from "@/stores/transfers";

// A short word is kept on one line (word joiners): split in two it reads as two other words.
const whole = (w: string) => ([...w].length <= 16 ? [...w].join("\u2060") : w);
const words = (v: unknown) =>
  (Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : []).map(whole).join(tr("common.listSep"));

/**
 * When a job stopped for that question: asks it and goes on with `again` (read as GBK, which
 * now counts as the user's choice) or `other` (back to where the encoding is chosen).
 * False: the job ended in some other way.
 */
export function askEncoding(d: Done, file: string, again: () => void, other: () => void): boolean {
  if (d.error?.code !== "FILE_ENCODING_CONFIRM") return false;
  useTransfers.getState().dismiss(d.jobId);
  const gbk = words(d.error.data?.samples);
  const utf8 = words(d.error.data?.utf8);
  const ask = tr("transfer.encodingReadAsGbk", { words: gbk });
  void confirmAction({
    title: tr("transfer.encodingQuestion", { file }),
    message: d.error.data?.nearly
      ? tr("transfer.encodingNearlyGbk", { words: gbk, times: Number(d.error.data?.times) || 1 })
      : utf8
      ? joinSentences([tr("transfer.encodingFewWords"), ask, tr("transfer.encodingOrUtf8", { words: utf8 })])
      : joinSentences([tr("transfer.encodingNotUtf8"), ask]),
    confirmLabel: tr("transfer.encodingRight"),
    cancelLabel: tr("transfer.encodingOther"),
    focusCancel: true,
    summary: null,
  }).then((ok) => (ok ? again() : other()));
  return true;
}
