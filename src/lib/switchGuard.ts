import { tr } from "@/i18n";
import { localDrafts } from "@/lib/localDrafts";
import { unsavedCount, useTabs } from "@/stores/tabs";

/** What can find open dialogs (the page's `document`; tests pass their own). */
export interface DialogFinder {
  querySelectorAll(selector: string): ArrayLike<DialogElement>;
}
interface DialogElement {
  closest(selector: string): unknown;
  getAttribute(name: string): string | null;
  ownerDocument?: { getElementById(id: string): { textContent: string | null } | null } | null;
}

function dialogTitle(d: DialogElement): string | null {
  const by = d.getAttribute("aria-labelledby");
  const title = by ? d.ownerDocument?.getElementById(by)?.textContent : d.getAttribute("aria-label");
  return title?.trim() || null;
}

/**
 * Why the language can't be switched now (empty: it can). A switch re-mounts the UI, which
 * keeps what lives in the stores but drops what a view or dialog holds itself; to be safe,
 * any tab with unsaved changes counts too (grid edits, a designer, document edits, pending
 * user and permission changes), so does every local draft (see `localDrafts`) and every
 * open dialog other than Settings itself (`data-switch-ok`).
 */
export function switchBlockers(doc: DialogFinder | null = typeof document === "undefined" ? null : document): string[] {
  const out: string[] = [];
  for (const t of useTabs.getState().tabs) if (unsavedCount(t) > 0) out.push(tr("settings.draftTab", { title: t.title }));
  out.push(...localDrafts());
  for (const d of Array.from(doc?.querySelectorAll('[role="dialog"], [role="alertdialog"]') ?? [])) {
    if (d.closest("[data-switch-ok]")) continue;
    const title = dialogTitle(d);
    out.push(title ? tr("settings.draftDialog", { title }) : tr("settings.draftOpenDialog"));
  }
  return [...new Set(out)];
}
