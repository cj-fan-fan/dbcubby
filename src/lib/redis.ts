// Redis helpers shared by the tree, the key viewer and the console.
import type { Cell, KvBytes, RedisNode, ScannedKey } from "./types";
import { tr } from "@/i18n";

export const isHex = (b: KvBytes): b is { hex: string } => typeof b !== "string";

/** Display text: the string itself, or `0x…` hex for binary. */
export function bytesText(b: KvBytes): string {
  return isHex(b) ? `0x${b.hex.toUpperCase()}` : b;
}

/** Stable identity for maps and tree keys. */
export function bytesId(b: KvBytes): string {
  return isHex(b) ? `h:${b.hex}` : `t:${b}`;
}

export function sameBytes(a: KvBytes, b: KvBytes): boolean {
  return bytesId(a) === bytesId(b);
}

export function bytesCell(b: KvBytes): Cell {
  return isHex(b) ? { blob: { len: b.hex.length / 2, hex: b.hex } } : b;
}

export function byteLength(b: KvBytes): number {
  return isHex(b) ? b.hex.length / 2 : new TextEncoder().encode(b).length;
}

/** Parses the text of a hex editor ("0a ff", "0x0aff") back into bytes. */
export function parseHexInput(text: string): KvBytes | null {
  const clean = text.replace(/^0x/i, "").replace(/[\s:,-]/g, "");
  if (clean.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(clean)) return null;
  return { hex: clean.toLowerCase() };
}

/** Hex dump with offsets and printable characters, 16 bytes per line. */
export function hexDump(hex: string, maxBytes = 64 * 1024): string {
  const n = Math.min(hex.length / 2, maxBytes);
  const lines: string[] = [];
  for (let off = 0; off < n; off += 16) {
    const bytes: number[] = [];
    for (let k = off; k < Math.min(off + 16, n); k++) bytes.push(Number.parseInt(hex.slice(k * 2, k * 2 + 2), 16));
    const hexPart = bytes.map((b) => b.toString(16).padStart(2, "0")).join(" ");
    const ascii = bytes.map((b) => (b >= 0x20 && b < 0x7f ? String.fromCharCode(b) : ".")).join("");
    lines.push(`${off.toString(16).padStart(8, "0")}  ${hexPart.padEnd(47)}  ${ascii}`);
  }
  if (hex.length / 2 > n) lines.push(tr("redis.moreBytes", { moreCount: hex.length / 2 - n }));
  return lines.join("\n");
}

/** `short` fits the fixed-width badge in the sidebar; `label` is used where there is room. */
export const TYPE_INFO: Record<string, { label: string; short: string; color: string }> = {
  string: { label: "STR", short: "STR", color: "#2f9e5b" },
  hash: { label: "HASH", short: "HASH", color: "#0090ff" },
  list: { label: "LIST", short: "LIST", color: "#8e4ec6" },
  set: { label: "SET", short: "SET", color: "#f76b15" },
  zset: { label: "ZSET", short: "ZSET", color: "#e5484d" },
  stream: { label: "STREAM", short: "STRM", color: "#12a594" },
};

export function typeInfo(t: string): { label: string; short: string; color: string } {
  const label = t.slice(0, 6).toUpperCase() || "?";
  return TYPE_INFO[t] ?? { label, short: label.slice(0, 4), color: "#8b8d98" };
}

/** "db3" → 3. */
export function dbIndex(name: string): number {
  const n = Number.parseInt(name.replace(/^db/i, ""), 10);
  return Number.isFinite(n) ? n : 0;
}

export const dbName = (index: number) => `db${index}`;

/**
 * The SCAN MATCH pattern for the sidebar filter: used as is when it already has glob
 * characters, otherwise "contains" (`*text*`).
 */
export function filterPattern(filter: string): string | null {
  const f = filter.trim();
  if (!f) return null;
  if (/[*?[]/.test(f)) return f;
  return `*${f.replace(/([\\*?[\]])/g, "\\$1")}*`;
}

/** Human TTL: "永久", "45 秒", "2 小时 5 分"… */
export function ttlText(ttl: number): string {
  if (ttl === -1) return tr("redis.noExpiry");
  if (ttl === -2) return tr("redis.gone");
  if (ttl < 60) return tr("redis.s", { ttl });
  const d = Math.floor(ttl / 86400);
  const h = Math.floor((ttl % 86400) / 3600);
  const m = Math.floor((ttl % 3600) / 60);
  const s = ttl % 60;
  if (d > 0) return tr("redis.d", { d, h: h ? tr("redis.h", { h }) : "" });
  if (h > 0) return tr("redis.hH", { h, min: m ? tr("redis.min", { m }) : "" });
  return tr("redis.mMin", { m, secondsPart: s ? tr("redis.secondsSuffix", { s }) : "" });
}

// ---- Key tree ------------------------------------------------------------------------

export interface KeyFolder {
  /** Segment name ("user"). */
  name: string;
  /** Full prefix including the trailing separator ("app:user:"). */
  prefix: string;
  folders: KeyFolder[];
  keys: { key: ScannedKey; label: string }[];
  /** Keys anywhere below. */
  count: number;
}

const collator = new Intl.Collator("en", { numeric: true, sensitivity: "base" });
const cache = new WeakMap<ScannedKey[], Map<string, KeyFolder>>();

/** Groups keys into folders by `sep`. Cached per key list, so re-renders are cheap. */
export function keyTree(keys: ScannedKey[], sep: string): KeyFolder {
  let bySep = cache.get(keys);
  const hit = bySep?.get(sep);
  if (hit) return hit;

  type Building = { name: string; prefix: string; folders: Map<string, Building>; keys: KeyFolder["keys"]; count: number };
  const root: Building = { name: "", prefix: "", folders: new Map(), keys: [], count: 0 };
  for (const k of keys) {
    root.count++;
    if (isHex(k.key) || !sep) {
      root.keys.push({ key: k, label: bytesText(k.key) });
      continue;
    }
    const parts = k.key.split(sep);
    let node = root;
    // A key "a:b:" ends with the separator: its last segment is empty; show it as such.
    for (let p = 0; p < parts.length - 1; p++) {
      const name = parts[p];
      let next = node.folders.get(name);
      if (!next) {
        next = { name, prefix: node.prefix + name + sep, folders: new Map(), keys: [], count: 0 };
        node.folders.set(name, next);
      }
      next.count++;
      node = next;
    }
    node.keys.push({ key: k, label: parts[parts.length - 1] });
  }
  const finish = (b: Building): KeyFolder => ({
    name: b.name,
    prefix: b.prefix,
    count: b.count,
    folders: [...b.folders.values()].sort((x, y) => collator.compare(x.name, y.name)).map(finish),
    keys: b.keys.sort((x, y) => collator.compare(x.label, y.label)),
  });
  const tree = finish(root);
  if (!bySep) {
    bySep = new Map();
    cache.set(keys, bySep);
  }
  bySep.set(sep, tree);
  return tree;
}

/** `*`, `?`, `[`, `]` and `\` taken literally in a SCAN MATCH pattern. */
export function escapeGlob(s: string): string {
  return s.replace(/[*?[\]\\]/g, (c) => `\\${c}`);
}

/** Slot ranges for people: "0-5460, 10923". */
export function slotRanges(ranges: [number, number][]): string {
  return ranges.map(([a, b]) => (a === b ? `${a}` : `${a}-${b}`)).join(", ");
}

/** Masters, each followed by its replicas; replicas of unknown masters and sentinels last. */
export function orderNodes(nodes: RedisNode[]): { node: RedisNode; child: boolean }[] {
  const out: { node: RedisNode; child: boolean }[] = [];
  const used = new Set<RedisNode>();
  const masters = nodes.filter((n) => n.role === "master").sort((a, b) => (a.slots[0]?.[0] ?? 0) - (b.slots[0]?.[0] ?? 0));
  for (const m of masters) {
    out.push({ node: m, child: false });
    used.add(m);
    for (const r of nodes.filter((n) => n.role === "replica" && (n.master === m.address || (!!m.id && n.master === m.id)))) {
      out.push({ node: r, child: true });
      used.add(r);
    }
  }
  for (const n of nodes) if (!used.has(n) && n.role !== "sentinel") out.push({ node: n, child: false });
  for (const n of nodes) if (n.role === "sentinel") out.push({ node: n, child: false });
  return out;
}
