// Debug builds only (imported behind `import.meta.env.DEV`, so release bundles never contain it).
// While the window doesn't have focus, CSS animations and transitions are switched off. A
// WKWebView that is covered by other windows doesn't run animations, so a dialog that fades in
// (Radix: opacity 0 → 1) would stay invisible for a walkthrough driven in the background.
// `animation: none` also lets Radix unmount closing dialogs at once (it waits for
// `animationend` otherwise).
export function installMotionProbe(): void {
  const style = document.createElement("style");
  style.textContent = "html[data-dev-still] *, html[data-dev-still] *::before, html[data-dev-still] *::after { animation: none !important; transition: none !important; }";
  document.head.appendChild(style);
  const sync = () => document.documentElement.toggleAttribute("data-dev-still", !document.hasFocus());
  window.addEventListener("focus", sync);
  window.addEventListener("blur", sync);
  // The webview doesn't always get a blur when another app comes to the front.
  setInterval(sync, 500);
  sync();
}
