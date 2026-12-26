// Input methods (Chinese, Japanese…). While one is composing, Enter, Esc, Tab and the arrows
// choose or drop its candidates; they must not submit a form, close a dialog or move in a list.
// One listener in front of all others, so no field has to think of it.

const ITS_KEYS = new Set(["Enter", "Escape", "Tab", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"]);

/**
 * Whether the key belongs to an input method. `keyCode` is 229 for the key that ends a
 * composition, when `isComposing` is already false (WebKit; Chromium does the same on Windows).
 */
export function composing(e: Pick<KeyboardEvent, "isComposing" | "keyCode">): boolean {
  return e.isComposing || e.keyCode === 229;
}

/** Call once, before anything else listens to keys. */
export function installImeGuard(target: Window = window) {
  target.addEventListener(
    "keydown",
    (e) => {
      if (!composing(e) || !ITS_KEYS.has(e.key)) return;
      // CodeMirror follows compositions itself.
      if (e.target instanceof Element && e.target.closest(".cm-editor")) return;
      // The browser still hands the key to the input method.
      e.stopImmediatePropagation();
    },
    true,
  );
}
