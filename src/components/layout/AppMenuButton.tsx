// Windows: the app's menu (the one macOS has in its menu bar) under a ☰ button at the top left.
// Alt pressed alone, or F10, opens it too. The menu itself is src-tauri/src/menu.rs.
import { invoke } from "@/lib/invoke";
import { Menu } from "lucide-react";

import { tr } from "@/i18n";

const ATTR = "data-app-menu";

/** Opens the menu under the button (the window's top left corner when it isn't there). */
export function openAppMenu() {
  const r = document.querySelector(`[${ATTR}]`)?.getBoundingClientRect();
  void invoke("app_menu", { x: r?.left ?? 0, y: r ? r.bottom + 2 : 0 }).catch(() => {});
}

export function AppMenuButton() {
  return (
    <div className="group relative">
      <button
        type="button"
        {...{ [ATTR]: "" }}
        aria-label={tr("win.menu")}
        aria-haspopup="menu"
        onClick={openAppMenu}
        className="flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground"
      >
        <Menu className="size-4" />
      </button>
      {/* Beside the button: a `title` shows under it, over the open menu's first item (1.18.0). */}
      <span
        aria-hidden
        className="pointer-events-none absolute top-1/2 left-full z-50 ml-1 -translate-y-1/2 rounded border border-border bg-popover px-1.5 py-0.5 text-[11px] whitespace-nowrap text-popover-foreground opacity-0 shadow-sm group-hover:opacity-100 group-hover:delay-500"
      >
        {tr("win.menu")}
      </span>
    </div>
  );
}
