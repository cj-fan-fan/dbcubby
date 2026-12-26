import { type ClassValue, clsx } from "clsx";
import { twMerge } from "tailwind-merge";
import { tr } from "@/i18n";

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs));
}

export function formatCount(n: number): string {
  return n.toLocaleString("en-US");
}

export function formatMs(ms: number): string {
  if (ms < 1) return "<1 ms";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(2)} s`;
  const m = Math.floor(ms / 60_000);
  return `${m} min ${Math.round((ms % 60_000) / 1000)} s`;
}

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

/** `16 字节`, `1.5 KB（1,536 字节）`: the exact count once the size is rounded. */
export function byteSize(n: number): string {
  return n < 1024 ? tr("common.bytes", { n: formatCount(n) }) : tr("common.nN2", { n: formatBytes(n), n2: formatCount(n) });
}

export function basename(path: string): string {
  return path.split(/[\\/]/).pop() ?? path;
}

export function uid(): string {
  return Math.random().toString(36).slice(2, 10);
}

/** Elapsed time for humans: "12 秒", "3 分 05 秒", "1 小时 02 分". */
export function formatDuration(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return tr("common.s", { s });
  const m = Math.floor(s / 60);
  if (m < 60) return tr("common.minS", { m, s: String(s % 60).padStart(2, "0") });
  const h = Math.floor(m / 60);
  return tr("common.hMin", { h, m: String(m % 60).padStart(2, "0") });
}

/**
 * How long a finished job took (1.17.0): "不到 1 秒", "3.4 秒" under 10 seconds, else as
 * [`formatDuration`]. A 40 000-row import no longer says "0 秒".
 */
export function formatTook(ms: number): string {
  if (ms < 1000) return tr("common.underOneS");
  if (ms < 10_000) return tr("common.s", { s: (Math.floor(ms / 100) / 10).toFixed(1) });
  return formatDuration(ms);
}

/** The same at the end of a line: "，用时 3.4 秒", "，用时不到 1 秒" (no space before the words). */
export function tookInline(ms: number): string {
  return ms < 1000 ? tr("transfer.tookUnderOneS") : tr("transfer.elapsedmsInline", { elapsedMs: formatTook(ms) });
}

/** "14:03" today, "12-08 14:03" this year, "2025-12-08 14:03" before; with `seconds`, "14:03:27"
 *  (two backups of the same name can be made the same minute: what names one tells them apart). */
export function formatTime(ms: number, seconds = false): string {
  const d = new Date(ms);
  const now = new Date();
  const pad = (n: number) => String(n).padStart(2, "0");
  const hm = `${pad(d.getHours())}:${pad(d.getMinutes())}${seconds ? `:${pad(d.getSeconds())}` : ""}`;
  if (d.toDateString() === now.toDateString()) return hm;
  const md = `${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  return d.getFullYear() === now.getFullYear() ? `${md} ${hm}` : `${d.getFullYear()}-${md} ${hm}`;
}
