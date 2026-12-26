// Debug builds only (imported behind `import.meta.env.DEV`, so release bundles never contain it).
// ⌃⌥ + right-click acts as "the pointer rests here": synthetic pointer / mouse move and over
// events at that point. For walkthroughs driven from outside the app, where background input
// can click but cannot move the real pointer, so hover-only UI (grid value meanings, ER
// tooltips) would otherwise never show.

const KINDS = ["pointerover", "pointerenter", "mouseover", "mouseenter", "pointermove", "mousemove"] as const;

export function installHoverProbe(): void {
  window.addEventListener(
    "contextmenu",
    (e) => {
      if (!(e.altKey && e.ctrlKey)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      const target = document.elementFromPoint(e.clientX, e.clientY);
      if (!target) return;
      const init = { bubbles: true, cancelable: true, composed: true, clientX: e.clientX, clientY: e.clientY, screenX: e.screenX, screenY: e.screenY, view: window };
      for (const kind of KINDS) {
        const ev = kind.startsWith("pointer")
          ? new PointerEvent(kind, { ...init, pointerId: 1, pointerType: "mouse", isPrimary: true, bubbles: kind !== "pointerenter" })
          : new MouseEvent(kind, { ...init, bubbles: kind !== "mouseenter" });
        target.dispatchEvent(ev);
      }
    },
    true,
  );
}
