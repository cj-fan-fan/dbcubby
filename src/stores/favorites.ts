// Saved statements, loaded once and kept in sync with the backend's favorites.json.
import { create } from "zustand";

import { locale } from "@/i18n";
import { api } from "@/lib/api";
import type { Favorite } from "@/lib/types";

interface FavoritesState {
  list: Favorite[];
  loaded: boolean;
  load: () => Promise<void>;
  save: (f: Favorite) => Promise<Favorite>;
  remove: (id: string) => Promise<void>;
}

export const useFavorites = create<FavoritesState>((set, get) => ({
  list: [],
  loaded: false,
  load: async () => {
    set({ list: await api.favoritesList(), loaded: true });
  },
  save: async (f) => {
    const saved = await api.favoriteSave(f);
    const list = get().list.filter((x) => x.id !== saved.id);
    set({ list: [...list, saved] });
    return saved;
  },
  remove: async (id) => {
    await api.favoriteDelete(id);
    set({ list: get().list.filter((x) => x.id !== id) });
  },
}));

/** Folder names in use, sorted. */
export function favoriteFolders(list: Favorite[]): string[] {
  return [...new Set(list.map((f) => f.folder?.trim()).filter((f): f is string => !!f))].sort((a, b) =>
    a.localeCompare(b, locale()),
  );
}
