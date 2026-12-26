// The questions asked before quitting, closing or refreshing (unsaved changes, open transactions)
// put the keyboard on the same button: Cancel, which changes nothing in the database. Until
// 1.18.0 the first of them had it on Save, so Return wrote the rows, and the second on Cancel.

/** On the button that gets the focus when the question opens. */
export const SAFE_CHOICE = { "data-safe-choice": "" } as const;

export function focusSafeChoice() {
  document.querySelector<HTMLButtonElement>("[data-safe-choice]")?.focus();
}
