// Updates (1.18.0): the backend's view, and whether its window is open. The backend looks by
// itself, silently; here only what was found is shown, or what somebody asked for.
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";

import { toDbError } from "@/lib/api";
import { updateApi, updateUnderWay, type UpdateView } from "@/lib/update";
import { afterQuitQuestions } from "@/lib/quit";
import { tr } from "@/i18n";

interface UpdateState {
  view: UpdateView | null;
  open: boolean;
  /** A command itself failed (not the update: that is in `view.problem`). */
  error: string | null;
  init: () => void;
  reload: () => Promise<void>;
  /** 检查更新…: opens the window and looks, unless a version is on its way already. */
  check: () => Promise<void>;
  /** From the banner: what was found, without looking again. */
  show: () => void;
  close: () => void;
  setAuto: (on: boolean) => Promise<void>;
  later: () => void;
  skip: () => void;
  seen: () => void;
  download: () => Promise<void>;
  cancel: () => void;
  /** Unpacks, asks what quitting asks, puts the new version in place. */
  install: () => Promise<void>;
}

let reading = false;
let again = false;
/** That the last installation went well is shown, and the backend knows. */
let told = false;

export const useUpdate = create<UpdateState>((set, get) => {
  const tried = async <T>(p: Promise<T>): Promise<T | null> => {
    try {
      return await p;
    } catch (e) {
      set({ error: toDbError(e).message });
      return null;
    } finally {
      await get().reload();
    }
  };
  return {
    view: null,
    open: false,
    error: null,

    init: () => {
      void listen("update://changed", () => void get().reload());
      // Only what the last installation came to is known this early.
      window.setTimeout(() => void get().reload(), 1500);
    },

    // One at a time; what changed meanwhile is read right after.
    reload: async () => {
      if (reading) {
        again = true;
        return;
      }
      reading = true;
      try {
        do {
          again = false;
          const view = await updateApi.state();
          set({ view });
          if (view.outcome?.installed && !told) {
            told = true;
            void updateApi.shown().catch(() => {});
          }
        } while (again);
      } catch {
        // Nothing to show then.
      } finally {
        reading = false;
      }
    },

    check: async () => {
      set({ open: true, error: null });
      await get().reload();
      const v = get().view;
      if (v && updateUnderWay(v)) return;
      await tried(updateApi.check());
    },
    show: () => set({ open: true, error: null }),
    close: () => {
      set({ open: false, error: null });
      void updateApi.closed().catch(() => {});
    },

    setAuto: async (on) => {
      await tried(updateApi.setAuto(on));
    },
    later: () => {
      set({ open: false });
      void tried(updateApi.later());
    },
    skip: () => {
      set({ open: false });
      void tried(updateApi.skip());
    },
    seen: () => void tried(updateApi.seen()),

    download: async () => {
      set({ error: null });
      await tried(updateApi.download());
    },
    cancel: () => void updateApi.cancel().catch(() => {}),

    install: async () => {
      set({ error: null });
      if (!(await tried(updateApi.prepare()))) return;
      let went = false;
      try {
        went = await afterQuitQuestions(tr("update.installing"), () => updateApi.install());
      } catch (e) {
        set({ error: toDbError(e).message });
      }
      if (!went) await tried(updateApi.putBack());
      await get().reload();
    },
  };
});
