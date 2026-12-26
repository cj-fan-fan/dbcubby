// The web view's own context menu. On empty places it offers Reload, which drops every tab,
// rolls back open transactions and sends running queries again: it only opens where it has
// something to offer, that is in text fields, in the editor, and on text that is selected
// (Copy, Look Up). The app's own menus open by themselves.

/** Inputs of these types hold no text. */
const NO_TEXT = /^(button|checkbox|color|file|image|radio|range|reset|submit)$/i;

/** A right-click at (x, y): whether the web view may open its menu there. */
export function webMenuAt(target: EventTarget | null, x: number, y: number, win: Window = window): boolean {
  const el = target instanceof Element ? target : target instanceof Node ? target.parentElement : null;
  if (!el) return false;
  const field = el.closest<HTMLInputElement | HTMLTextAreaElement>("input, textarea");
  if (field) {
    if (field.disabled || NO_TEXT.test(field.type)) return false;
    // Read-only: like other text, the selection decides.
    return !field.readOnly || field.selectionStart !== field.selectionEnd;
  }
  const editable = el.closest("[contenteditable]")?.getAttribute("contenteditable");
  if (editable != null && editable !== "false") return true;
  if (!el.closest(".selectable, .cm-editor")) return false;
  const s = win.getSelection();
  if (!s || s.isCollapsed || !s.toString().trim()) return false;
  // On the selected text itself: next to it the menu is the page's again.
  for (let i = 0; i < s.rangeCount; i++)
    for (const r of s.getRangeAt(i).getClientRects())
      if (x >= r.left && x <= r.right && y >= r.top && y <= r.bottom) return true;
  return false;
}

export function installWebMenu(target: Window = window) {
  target.addEventListener("contextmenu", (e) => {
    if (!webMenuAt(e.target, e.clientX, e.clientY)) e.preventDefault();
  });
}
