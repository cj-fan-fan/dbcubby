import { useEffect, useId } from "react";

/** Unsaved edits that live only in a component's own state (not in a store). A language switch
 * re-mounts the UI and would drop them, so it asks here first and refuses while any exist. */
const drafts = new Map<string, string>();

/** Marks the edits of `id` as unsaved (`label` says whose), or saved/gone (`null`). */
export function markDraft(id: string, label: string | null) {
  if (label === null) drafts.delete(id);
  else drafts.set(id, label);
}

/** Registers `label` while `dirty` is true. */
export function useLocalDraft(dirty: boolean, label: string) {
  const id = useId();
  useEffect(() => {
    if (!dirty) return;
    markDraft(id, label);
    return () => markDraft(id, null);
  }, [id, dirty, label]);
}

/** Labels of the unsaved local edits right now, without repeats. */
export function localDrafts(): string[] {
  return [...new Set(drafts.values())];
}
