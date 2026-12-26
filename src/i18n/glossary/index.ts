// Loads the glossary of the current language the first time a term is shown. Static files in
// the app, never fetched from the network or written by AI.
import { useEffect, useState } from "react";

import { type Lang, useLang } from "..";
import type { Glossary } from "./types";

export type { Glossary, GlossaryEntry, TermId } from "./types";

const loaders: Record<Lang, () => Promise<{ default: Glossary }>> = {
  zh: () => import("./zh"),
  en: () => import("./en"),
};
const cache: Partial<Record<Lang, Glossary>> = {};
const pending: Partial<Record<Lang, Promise<Glossary>>> = {};

export function loadGlossary(lang: Lang): Promise<Glossary> {
  const done = cache[lang];
  if (done) return Promise.resolve(done);
  const p =
    pending[lang] ??
    loaders[lang]().then(
      (m) => {
        cache[lang] = m.default;
        delete pending[lang];
        return m.default;
      },
      (e: unknown) => {
        delete pending[lang];
        throw e;
      },
    );
  pending[lang] = p;
  return p;
}

/** The glossary of the current language, or null while it loads (or when `want` is false). */
export function useGlossary(want = true): Glossary | null {
  const lang = useLang();
  const [g, setG] = useState<{ lang: Lang; g: Glossary } | null>(() => (cache[lang] ? { lang, g: cache[lang] } : null));
  useEffect(() => {
    if (!want) return;
    let live = true;
    loadGlossary(lang).then(
      (x) => live && setG({ lang, g: x }),
      () => {},
    );
    return () => {
      live = false;
    };
  }, [lang, want]);
  return want && g && g.lang === lang ? g.g : null;
}
