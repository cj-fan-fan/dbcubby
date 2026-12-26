// The encodings a text file can be read in (import wizard, "Run SQL File").
import { tr } from "@/i18n";

export const ENCODINGS = [
  { value: "utf-8", label: "UTF-8" },
  { value: "gb18030", get label() { return tr("transfer.gb18030GBKSimplifiedChinese"); } },
  { value: "big5", get label() { return tr("transfer.big5TraditionalChinese"); } },
  { value: "shift_jis", get label() { return tr("transfer.shiftJISJapanese"); } },
  { value: "euc-kr", get label() { return tr("transfer.eucKRKorean"); } },
  { value: "utf-16le", label: "UTF-16 LE" },
  { value: "utf-16be", label: "UTF-16 BE" },
  { value: "windows-1252", get label() { return tr("transfer.windows1252Western"); } },
];
