// Exporting an ER diagram: the drawn SVG as a standalone file, a PNG rendered from it, and the
// Mermaid text. Files go where the user picks in the save panel.
import { writeText } from "@/lib/clipboard";

import { api } from "@/lib/api";
import type { Rect } from "@/lib/erLayout";
import { saveDialog } from "@/lib/saveDialog";

import { FONT } from "./ErScene";
import { tr } from "@/i18n";

const MARGIN = 24;
/** PNG size limits: WebKit refuses bigger canvases, and memory grows with the area. */
const MAX_SIDE = 16384;
const MAX_AREA = 64e6;

/** A standalone SVG document of the scene element (`svg`), cropped to `bounds`, on `background`. */
export function svgDocument(svg: SVGSVGElement, bounds: Rect, background: string): string {
  const clone = svg.cloneNode(true) as SVGSVGElement;
  const x = bounds.x - MARGIN;
  const y = bounds.y - MARGIN;
  const w = Math.ceil(bounds.w + MARGIN * 2);
  const h = Math.ceil(bounds.h + MARGIN * 2);
  clone.setAttribute("xmlns", "http://www.w3.org/2000/svg");
  clone.setAttribute("viewBox", `${x} ${y} ${w} ${h}`);
  clone.setAttribute("width", String(w));
  clone.setAttribute("height", String(h));
  clone.setAttribute("font-family", FONT);
  clone.removeAttribute("style");
  clone.removeAttribute("class");
  // Interaction leftovers: hit areas and data attributes.
  for (const el of clone.querySelectorAll('[stroke="transparent"], [fill="transparent"]')) el.remove();
  for (const el of clone.querySelectorAll("*")) {
    for (const a of [...el.attributes]) if (a.name.startsWith("data-")) el.removeAttribute(a.name);
    if (el.getAttribute("style")?.includes("cursor")) el.removeAttribute("style");
  }
  const bg = document.createElementNS("http://www.w3.org/2000/svg", "rect");
  bg.setAttribute("x", String(x));
  bg.setAttribute("y", String(y));
  bg.setAttribute("width", String(w));
  bg.setAttribute("height", String(h));
  bg.setAttribute("fill", background);
  clone.insertBefore(bg, clone.firstChild);
  return `<?xml version="1.0" encoding="UTF-8"?>\n${new XMLSerializer().serializeToString(clone)}\n`;
}

/** Scale of the PNG: twice the screen size when it fits the limits. */
export function pngScale(w: number, h: number): number {
  return Math.max(0.25, Math.min(2, MAX_SIDE / w, MAX_SIDE / h, Math.sqrt(MAX_AREA / (w * h))));
}

/** The SVG document rendered to PNG bytes (base64). */
export async function pngBase64(svgText: string): Promise<{ base64: string; width: number; height: number }> {
  const url = URL.createObjectURL(new Blob([svgText], { type: "image/svg+xml;charset=utf-8" }));
  try {
    const img = new Image();
    img.decoding = "async";
    await new Promise<void>((resolve, reject) => {
      img.onload = () => resolve();
      img.onerror = () => reject(new Error(tr("er.couldntRenderImage")));
      img.src = url;
    });
    const scale = pngScale(img.width, img.height);
    const canvas = document.createElement("canvas");
    canvas.width = Math.round(img.width * scale);
    canvas.height = Math.round(img.height * scale);
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error(tr("er.couldntCreateCanvas"));
    ctx.scale(scale, scale);
    ctx.drawImage(img, 0, 0);
    const blob = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/png"));
    if (!blob) throw new Error(tr("er.imageTooBigExportPNG"));
    const dataUrl = await new Promise<string>((resolve, reject) => {
      const r = new FileReader();
      r.onload = () => resolve(String(r.result));
      r.onerror = () => reject(new Error(tr("er.couldntReadImage")));
      r.readAsDataURL(blob);
    });
    return { base64: dataUrl.slice(dataUrl.indexOf(",") + 1), width: canvas.width, height: canvas.height };
  } finally {
    URL.revokeObjectURL(url);
  }
}

export type ExportKind = "png" | "svg" | "mermaid";

const FILTERS: Record<ExportKind, { name: string; extensions: string[] }> = {
  png: { get name() { return tr("er.pngImage"); }, extensions: ["png"] },
  svg: { get name() { return tr("er.svgImageFormat"); }, extensions: ["svg"] },
  mermaid: { name: "Mermaid", extensions: ["mmd", "md"] },
};

/** Asks where to save; `null` when the user cancelled. */
export async function pickExportPath(kind: ExportKind, baseName: string): Promise<string | null> {
  const ext = kind === "mermaid" ? "mmd" : kind;
  const path = await saveDialog({ title: tr("er.exportERDiagram"), defaultPath: `${baseName}.${ext}`, filters: [FILTERS[kind]] });
  return path ?? null;
}

export async function saveExport(path: string, data: { text: string } | { base64: string }) {
  await api.erExportSave(path, data);
}

export async function copyText(text: string) {
  await writeText(text).catch(() => navigator.clipboard?.writeText(text));
}

/** File name for exports: `db[.schema][-table]-er`, without characters file systems dislike. */
export function exportBaseName(database: string, schema: string | null, focus: string | null): string {
  const parts = [database, schema].filter(Boolean).join(".");
  const name = `${parts}${focus ? `-${focus}` : ""}-er`;
  return name.replace(/[/\\:*?"<>|]+/g, "_");
}
