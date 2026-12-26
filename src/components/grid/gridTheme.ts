// Look and helpers shared by the result grid and the editable table grid.
import { GridColumnIcon, type Theme } from "@glideapps/glide-data-grid";

import type { Cell, ColumnMeta, ValueKind } from "@/lib/types";
import { formatBytes } from "@/lib/utils";
import { sans } from "@/lib/fonts";

export const FONT_FAMILY = sans('-apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", sans-serif');

const base: Partial<Theme> = {
  fontFamily: FONT_FAMILY,
  baseFontStyle: "12px",
  headerFontStyle: "600 11.5px",
  markerFontStyle: "10.5px",
  editorFontSize: "12px",
  cellHorizontalPadding: 8,
  cellVerticalPadding: 3,
  headerIconSize: 14,
  lineHeight: 1.4,
  roundingRadius: 4,
};

export const lightTheme: Partial<Theme> = {
  ...base,
  accentColor: "#007aff",
  accentFg: "#ffffff",
  accentLight: "rgba(0, 122, 255, 0.10)",
  textDark: "#1d1d1f",
  textMedium: "#6e6e73",
  textLight: "#a2a2a8",
  textBubble: "#1d1d1f",
  bgIconHeader: "#9a9aa1",
  fgIconHeader: "#ffffff",
  textHeader: "#3a3a3e",
  textHeaderSelected: "#ffffff",
  bgCell: "#ffffff",
  bgCellMedium: "#fafafb",
  bgHeader: "#f6f6f8",
  bgHeaderHasFocus: "#ebebef",
  bgHeaderHovered: "#eeeef1",
  bgBubble: "#f0f0f3",
  bgBubbleSelected: "#ffffff",
  bgSearchResult: "#fff3bf",
  borderColor: "rgba(0, 0, 0, 0.07)",
  horizontalBorderColor: "rgba(0, 0, 0, 0.045)",
  headerBottomBorderColor: "rgba(0, 0, 0, 0.1)",
  drilldownBorder: "rgba(0, 0, 0, 0.1)",
  linkColor: "#007aff",
  resizeIndicatorColor: "#007aff",
};

export const darkTheme: Partial<Theme> = {
  ...base,
  accentColor: "#0a84ff",
  accentFg: "#ffffff",
  accentLight: "rgba(10, 132, 255, 0.22)",
  textDark: "#e6e6e9",
  textMedium: "#a0a0a8",
  textLight: "#6b6b72",
  textBubble: "#e6e6e9",
  bgIconHeader: "#6b6b72",
  fgIconHeader: "#1d1d1f",
  textHeader: "#cfcfd4",
  textHeaderSelected: "#ffffff",
  bgCell: "#1d1d1f",
  bgCellMedium: "#222225",
  bgHeader: "#252528",
  bgHeaderHasFocus: "#2f2f33",
  bgHeaderHovered: "#2c2c30",
  bgBubble: "#2f2f33",
  bgBubbleSelected: "#3a3a3f",
  bgSearchResult: "#5c4a00",
  borderColor: "rgba(255, 255, 255, 0.08)",
  horizontalBorderColor: "rgba(255, 255, 255, 0.05)",
  headerBottomBorderColor: "rgba(255, 255, 255, 0.12)",
  drilldownBorder: "rgba(255, 255, 255, 0.1)",
  linkColor: "#4ba3ff",
  resizeIndicatorColor: "#0a84ff",
};

export const ICONS: Record<ValueKind, GridColumnIcon> = {
  number: GridColumnIcon.HeaderNumber,
  text: GridColumnIcon.HeaderString,
  bool: GridColumnIcon.HeaderBoolean,
  temporal: GridColumnIcon.HeaderDate,
  json: GridColumnIcon.HeaderCode,
  binary: GridColumnIcon.HeaderAudioUri,
  other: GridColumnIcon.HeaderString,
};

/** Display text for a value; long text is cut for the canvas (the overlay shows it all). */
export function displayText(v: Cell): string {
  if (v === null) return "NULL";
  if (typeof v === "string") {
    const s = v.length > 300 ? `${v.slice(0, 300)}…` : v;
    return s.includes("\n") ? s.replace(/\r?\n/g, " ↵ ") : s;
  }
  // Length first so it stays visible in narrow columns; 16 bytes of preview is plenty.
  const { len, hex } = v.blob;
  const shown = hex.slice(0, 32).toUpperCase();
  return `[${formatBytes(len)}] 0x${shown}${len * 2 > shown.length ? "…" : ""}`;
}

/** Pretty-printed JSON for the cell overlay (double-click / Enter); cached per value. */
const prettyCache = new Map<string, string>();
export function prettyJson(s: string): string {
  if (s.length > 200_000) return s;
  let out = prettyCache.get(s);
  if (out === undefined) {
    try {
      out = JSON.stringify(JSON.parse(s), null, 2);
    } catch {
      out = s;
    }
    if (prettyCache.size > 500) prettyCache.clear();
    prettyCache.set(s, out);
  }
  return out;
}

let measureCtx: CanvasRenderingContext2D | null = null;
export function textWidth(s: string, font: string): number {
  measureCtx ??= document.createElement("canvas").getContext("2d");
  if (!measureCtx) return s.length * 7;
  measureCtx.font = font;
  return measureCtx.measureText(s).width;
}

const fitCache = new Map<string, string>();
/** 新手界面 (1.15.0): shown text that is wider than its column loses its end, with an ellipsis
 *  (Glide clips right-aligned text on the left, which showed the other half of a sentence). */
export function fitText(text: string, width: number, measure: (s: string) => number = (s) => textWidth(s, `12px ${FONT_FAMILY}`)): string {
  const room = width - 16;
  const key = `${room}\u0000${text}`;
  const hit = fitCache.get(key);
  if (hit !== undefined) return hit;
  let out = text;
  if (measure(text) > room) {
    let lo = 0;
    let hi = text.length;
    while (lo < hi) {
      const mid = Math.ceil((lo + hi) / 2);
      if (measure(`${text.slice(0, mid)}…`) <= room) lo = mid;
      else hi = mid - 1;
    }
    out = `${text.slice(0, lo)}…`;
  }
  if (fitCache.size > 5000) fitCache.clear();
  fitCache.set(key, out);
  return out;
}

export function estimateWidths(columns: ColumnMeta[], rows: Cell[][]): number[] {
  const sample = rows.slice(0, 200);
  return columns.map((c, i) => {
    let w = textWidth(c.name, `600 11.5px ${FONT_FAMILY}`) + 40;
    for (const r of sample) {
      const v = r[i];
      if (v === undefined) continue;
      const s = v === null ? "NULL" : displayText(v);
      w = Math.max(w, textWidth(s.length > 60 ? s.slice(0, 60) : s, `12px ${FONT_FAMILY}`) + 20);
      if (w >= 360) break;
    }
    return Math.round(Math.min(360, Math.max(64, w)));
  });
}
