// Table / chart view of a result, kept per tab and result, and saved with the favorite the
// statement came from (so running that favorite again opens the same chart). Small and free of
// chart code: the chart itself loads on demand (components/chart).
import { useCallback, useEffect, useMemo } from "react";

import type { ChartState } from "@/lib/chart/data";
import { api } from "@/lib/api";
import type { DbKind, Favorite } from "@/lib/types";
import { useFavorites } from "@/stores/favorites";
import { LOAD_ALL_LIMIT, type MongoTab, type Tab, useTabs } from "@/stores/tabs";

/** A tab's chart state for one result, with the statement it was made for. */
export interface StoredChart extends ChartState {
  /** Normalised statement of the result (to tell a favorite run apart from an old state). */
  for?: string | null;
}

export const TABLE_VIEW: ChartState = { show: false, spec: null };

/** Statement text compared with favorites: no comments at the ends, one space, no final `;`. */
export function normStatement(s: string): string {
  return s.replace(/\s+/g, " ").trim().replace(/;+\s*$/, "").trim();
}

/** The favorite a statement was run from: same text and type, its connection or every one. */
export function matchFavorite(list: Favorite[], statement: string | null | undefined, connId: string, kind: DbKind | undefined): Favorite | null {
  if (!statement || !kind) return null;
  const n = normStatement(statement);
  if (!n) return null;
  return list.find((f) => f.kind === kind && (!f.connId || f.connId === connId) && normStatement(f.statement) === n) ?? null;
}

let favoritesLoading = false;
function loadFavoritesOnce() {
  if (favoritesLoading) return;
  favoritesLoading = true;
  void useFavorites
    .getState()
    .load()
    .catch(() => {})
    .finally(() => (favoritesLoading = false));
}

const saveTimers = new Map<string, number>();

/** Saves the chart into the favorite a moment after the last change. */
function saveToFavorite(fav: Favorite, state: ChartState) {
  window.clearTimeout(saveTimers.get(fav.id));
  saveTimers.set(
    fav.id,
    window.setTimeout(() => {
      saveTimers.delete(fav.id);
      void saveFavoriteChart(fav.id, { show: state.show, spec: state.spec }).catch(() => {});
    }, 500),
  );
}

/**
 * The view of result `key` of a tab (`r<index>`, `p:<pin id>`, `t` for table pages) and a
 * setter. `source` is the result's statement when it can come from a favorite.
 */
export function useChartState(
  tabId: string,
  key: string,
  source: { statement: string | null | undefined; connId: string; kind: DbKind | undefined } | null,
): [ChartState, (s: ChartState) => void] {
  const stored = useTabs((s) => {
    const t = s.tabs.find((x) => x.id === tabId);
    return t && "charts" in t ? t.charts?.[key] : undefined;
  });
  const loaded = useFavorites((s) => s.loaded);
  const list = useFavorites((s) => s.list);
  const hasSource = !!source;
  useEffect(() => {
    if (hasSource && !loaded) loadFavoritesOnce();
  }, [hasSource, loaded]);
  const statement = source?.statement;
  const connId = source?.connId ?? "";
  const kind = source?.kind;
  const fav = useMemo(
    () => (hasSource ? matchFavorite(list, statement, connId, kind) : null),
    [hasSource, list, statement, connId, kind],
  );
  const norm = statement ? normStatement(statement) : null;
  let state: ChartState = stored ?? TABLE_VIEW;
  // A favorite's chart wins over a state left from another statement in the same place.
  if (fav?.chart && (!stored || stored.for !== norm)) state = fav.chart;
  const set = useCallback(
    (s: ChartState) => {
      setTabChart(tabId, key, { ...s, for: norm });
      if (fav) saveToFavorite(fav, s);
    },
    [tabId, key, norm, fav],
  );
  return [state, set];
}

export function setTabChart(tabId: string, key: string, s: StoredChart) {
  const tabs = useTabs.getState();
  const t = tabs.tabs.find((x) => x.id === tabId);
  if (!t || !("charts" in t || t.kind === "query" || t.kind === "mongo" || t.kind === "table" || t.kind === "collection")) return;
  const charts = { ...((t as Tab & { charts?: Record<string, StoredChart> }).charts ?? {}), [key]: s };
  tabs.patchTab(tabId, { charts } as never);
}

/** The chart of the active tab's shown result when its statement is `statement` (new favorites). */
export function chartForStatement(statement: string): ChartState | null {
  const tabs = useTabs.getState();
  const t = tabs.tabs.find((x) => x.id === tabs.activeId);
  if (!t || (t.kind !== "query" && t.kind !== "mongo")) return null;
  const n = normStatement(statement);
  for (const s of Object.values(t.charts ?? {})) {
    if (s.for === n && (s.spec || s.show)) return { show: s.show, spec: s.spec };
  }
  return null;
}

/** Writes a favorite's chart, keeping its place in the list. */
async function saveFavoriteChart(id: string, chart: ChartState) {
  const f = useFavorites.getState().list.find((x) => x.id === id);
  if (!f || JSON.stringify(f.chart ?? null) === JSON.stringify(chart)) return;
  const saved = await api.favoriteSave({ ...f, chart });
  useFavorites.setState((st) => ({ list: st.list.map((x) => (x.id === id ? saved : x)) }));
}

/** After 钉住 result `index`: its chart goes with it, later results move up one place. */
export function movePinnedChart(tabId: string, index: number, pinId: string) {
  const t = useTabs.getState().tabs.find((x) => x.id === tabId);
  if (t?.kind !== "query" || !t.charts) return;
  const next: Record<string, StoredChart> = {};
  for (const [k, v] of Object.entries(t.charts)) {
    const m = /^r(\d+)$/.exec(k);
    if (!m) next[k] = v;
    else if (+m[1] === index) next[`p:${pinId}`] = v;
    else next[`r${+m[1] > index ? +m[1] - 1 : +m[1]}`] = v;
  }
  useTabs.getState().patchTab(tabId, { charts: next });
}

const mongoStops = new Set<string>();

/** 全部加载 for a MongoDB result's chart: 50 000 documents per request until the end or 停止. */
export async function loadAllMongo(tabId: string) {
  const tabs = useTabs.getState();
  const find = () => useTabs.getState().tabs.find((x) => x.id === tabId) as MongoTab | undefined;
  if (find()?.loadingMore) return;
  mongoStops.delete(tabId);
  tabs.patchTab(tabId, { loadingMore: "all" });
  try {
    for (;;) {
      await tabs.loadMoreMongo(tabId, 50_000);
      const cur = find();
      const last = cur?.results[cur.results.length - 1]?.result;
      if (!cur || cur.error || !last?.hasMore || mongoStops.has(tabId) || last.docs.length >= LOAD_ALL_LIMIT) break;
    }
  } finally {
    mongoStops.delete(tabId);
    if (find()) useTabs.getState().patchTab(tabId, { loadingMore: false });
  }
}

export function stopLoadAllMongo(tabId: string) {
  mongoStops.add(tabId);
}
