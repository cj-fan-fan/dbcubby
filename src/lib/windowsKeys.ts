// Windows: keys of the window itself. Alt alone and F10 open the app's menu; keys a browser
// would take (F5 and the like) do nothing. Installed once, only on Windows.

/** Keys WebView2 could give a meaning of its own: reload, find, caret browsing, back, forward. */
const BROWSER_KEYS = new Set(["F3", "F5", "F7", "BrowserRefresh", "BrowserBack", "BrowserForward", "BrowserSearch", "BrowserHome", "BrowserFavorites", "BrowserStop"]);

export function installWindowsKeys(openMenu: () => void, target: Window = window) {
  // Alt went down and nothing else happened since: its release opens the menu.
  let alone = false;
  const other = () => {
    alone = false;
  };
  target.addEventListener(
    "keydown",
    (e) => {
      if (e.key === "Alt" && !e.ctrlKey && !e.shiftKey && !e.metaKey) {
        if (!e.repeat) alone = true;
        return;
      }
      alone = false;
      const plain = !e.altKey && !e.metaKey && !e.shiftKey && !e.ctrlKey;
      if (e.key === "F10" && plain) {
        e.preventDefault();
        openMenu();
      } else if (BROWSER_KEYS.has(e.key) || (e.altKey && !e.ctrlKey && !e.shiftKey && (e.key === "ArrowLeft" || e.key === "ArrowRight") && !inEditor(e.target))) {
        e.preventDefault();
      }
    },
    true,
  );
  target.addEventListener(
    "keyup",
    (e) => {
      if (e.key !== "Alt") return;
      if (alone) {
        e.preventDefault();
        openMenu();
      }
      alone = false;
    },
    true,
  );
  for (const type of ["pointerdown", "wheel", "blur"]) target.addEventListener(type, other, { capture: true, passive: true });
}

function inEditor(t: EventTarget | null): boolean {
  return t instanceof Element && !!t.closest(".cm-editor");
}
