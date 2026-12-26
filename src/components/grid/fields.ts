// What the app's shortcut handler needs to know about grid editors, without loading the grid
// (App.tsx is in the main bundle; the grids load with the first tab that shows one).

/** Marks editor DOM: app shortcuts leave keys inside it to the editor. */
export const EDITOR_ATTR = "data-cell-editor";

/** Marks the grid's typing field (it holds the keyboard focus for an editable grid). */
export const TYPING_ATTR = "data-grid-typing";

/** The grid's typing field while nothing is typed in it: keys there are the grid's. */
export function isIdleTypingField(target: EventTarget | null): boolean {
  return target instanceof HTMLTextAreaElement && target.hasAttribute(TYPING_ATTR) && target.value === "";
}

export function inCellEditor(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest(`[${EDITOR_ATTR}]`) !== null;
}
