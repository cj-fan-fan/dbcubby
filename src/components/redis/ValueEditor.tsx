import { cn, formatBytes } from "@/lib/utils";
import { compact, parseJson, prettyJson } from "@/lib/ejson";
import { isHex, parseHexInput } from "@/lib/redis";
import type { KvBytes } from "@/lib/types";
import { tr } from "@/i18n";
import { keepLineEndings, shown } from "@/lib/lineEndings";

/** Text in the editor and how to read it back. */
export interface EditorValue {
  mode: "text" | "json" | "hex";
  text: string;
}

const utf8 = new TextDecoder("utf-8", { fatal: true });

function spacedHex(hex: string): string {
  const pairs = hex.match(/.{1,2}/g) ?? [];
  const lines: string[] = [];
  for (let i = 0; i < pairs.length; i += 16) lines.push(pairs.slice(i, i + 16).join(" "));
  return lines.join("\n");
}

function hexToBytes(hex: string): Uint8Array {
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  return out;
}

function textToHex(text: string): string {
  return Array.from(new TextEncoder().encode(text), (b) => b.toString(16).padStart(2, "0")).join("");
}

function looksJson(text: string): boolean {
  const t = text.trim();
  if (!(t.startsWith("{") && t.endsWith("}")) && !(t.startsWith("[") && t.endsWith("]"))) return false;
  try {
    parseJson(t);
    return true;
  } catch {
    return false;
  }
}

/** Editor state for a value: hex for binary, formatted JSON when it parses, text otherwise. */
export function toEditor(b: KvBytes, preferJson = true): EditorValue {
  if (isHex(b)) return { mode: "hex", text: spacedHex(b.hex) };
  if (preferJson && b.length < 1_000_000 && looksJson(b)) return { mode: "json", text: prettyJson(b.trim()) };
  return { mode: "text", text: b };
}

export const sameEditor = (a: EditorValue, b: EditorValue) => a.mode === b.mode && a.text === b.text;

/** Bytes to store; throws with a readable message when the text does not fit its mode. */
export function fromEditor(v: EditorValue): KvBytes {
  if (v.mode === "hex") {
    const b = parseHexInput(v.text);
    if (!b) throw new Error(tr("redis.notValidHexTwoDigits"));
    return b;
  }
  if (v.mode === "json") {
    try {
      // Numbers keep their exact text; only whitespace goes.
      return compact(parseJson(v.text));
    } catch {
      throw new Error(tr("redis.notValidJSONSwitchRaw"));
    }
  }
  return v.text;
}

/** The editor after its text area changed to `area`: the text's own line endings stay. */
export function typed(v: EditorValue, area: string): EditorValue {
  return { ...v, text: keepLineEndings(v.text, area) };
}

/** Switches the editor to another mode, converting the text when possible. */
function switchMode(v: EditorValue, mode: EditorValue["mode"]): EditorValue | null {
  if (v.mode === mode) return v;
  try {
    const bytes = fromEditor(v);
    if (mode === "hex") return { mode, text: spacedHex(isHex(bytes) ? bytes.hex : textToHex(bytes)) };
    const text = isHex(bytes) ? utf8.decode(hexToBytes(bytes.hex)) : bytes;
    if (mode === "json") return looksJson(text) ? { mode, text: prettyJson(text.trim()) } : null;
    return { mode, text };
  } catch {
    return null;
  }
}

export function ValueEditor({
  value,
  onChange,
  readOnly,
  className,
  autoFocus,
  compactMode,
  label,
}: {
  value: EditorValue;
  onChange?: (v: EditorValue) => void;
  readOnly?: boolean;
  className?: string;
  autoFocus?: boolean;
  /** Smaller text area (entry editor). */
  compactMode?: boolean;
  /** Accessible name of the text area. */
  label?: string;
}) {
  const modes: { mode: EditorValue["mode"]; label: string }[] = [
    { mode: "text", label: tr("redis.raw") },
    { mode: "json", label: "JSON" },
    { mode: "hex", label: "HEX" },
  ];
  let size: string | null = null;
  try {
    const b = fromEditor(value);
    size = formatBytes(isHex(b) ? b.hex.length / 2 : new TextEncoder().encode(b).length);
  } catch {
    size = null;
  }
  return (
    <div className={cn("flex min-h-0 flex-col", className)}>
      <div className="flex h-6 shrink-0 items-center gap-2 text-[11px] text-muted-foreground">
        <div className="inline-flex h-5 rounded-[5px] border border-input-border bg-muted p-px">
          {modes.map((m) => {
            const next = switchMode(value, m.mode);
            return (
              <button
                key={m.mode}
                type="button"
                aria-pressed={value.mode === m.mode}
                disabled={!next || !onChange}
                onClick={() => next && onChange?.(next)}
                title={!next ? (m.mode === "json" ? tr("redis.notJSON") : tr("redis.notUTF8Text")) : undefined}
                className={cn(
                  "rounded-[4px] px-1.5 text-[10.5px] leading-[16px] disabled:opacity-40",
                  value.mode === m.mode && "bg-input text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]",
                )}
              >
                {m.label}
              </button>
            );
          })}
        </div>
        {value.mode === "json" && <span>{tr("redis.formattingWhitespaceRemovedWhenSavin")}</span>}
        {value.mode === "hex" && <span>{tr("redis.twoHexDigitsPerByte")}</span>}
        {size && <span className="ml-auto tabular-nums">{size}</span>}
      </div>
      <textarea
        value={shown(value.text)}
        readOnly={readOnly}
        autoFocus={autoFocus}
        aria-label={label ?? tr("design.value")}
        spellCheck={false}
        autoCorrect="off"
        autoCapitalize="off"
        onChange={(e) => onChange?.(typed(value, e.target.value))}
        className={cn(
          "selectable mt-1 min-h-0 w-full flex-1 resize-none rounded-md border border-input-border bg-input px-2.5 py-2 font-mono text-[12px] leading-[1.55] text-foreground focus:border-primary focus:ring-[3px] focus:ring-primary/20",
          compactMode && "text-[11.5px]",
          readOnly && "bg-muted",
        )}
      />
    </div>
  );
}
