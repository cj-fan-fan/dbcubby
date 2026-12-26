import { PencilLine } from "lucide-react";
import { useEffect } from "react";
import { create } from "zustand";

import { Button } from "@/components/ui/button";
import { focusSafeChoice, SAFE_CHOICE } from "@/components/ui/safeChoice";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { ProdBadge } from "@/components/ui/toolbar";
import { HOLD_DIALOG_MS, useClickHold } from "@/hooks/useClickHold";
import { tr } from "@/i18n";

/** `saved`: nothing was left unsaved before the user chose (a save in progress ended). */
export type UnsavedChoice = "save" | "discard" | "cancel" | "saved";

export interface UnsavedTab {
  title: string;
  connName: string;
  database: string | null;
  count: number;
  prod: boolean;
  /** A table designer's structure changes (not rows). */
  structure?: boolean;
}

interface Request {
  /** What the user is doing: "关闭标签页", "刷新", "退出"… */
  action: string;
  tabs: UnsavedTab[];
  resolve: (choice: UnsavedChoice) => void;
}

const useUnsaved = create<{ current: Request | null }>(() => ({ current: null }));

/** What is still unsaved, as it changes: `null` when nothing is. */
export type ShowUnsaved = (tabs: UnsavedTab[] | null) => void;

/**
 * Asks whether to save or discard unsaved table changes before `action`.
 *
 * `watch`, when given, is called with a function to report what is still unsaved while the
 * question is open (a save already in progress can end meanwhile); it returns a function that
 * stops watching. The counts follow; once nothing is left the dialog closes by itself with
 * `saved` and the action goes on. A save that failed leaves the changes, and the dialog, as
 * they were.
 */
export function chooseUnsaved(action: string, tabs: UnsavedTab[], watch?: (show: ShowUnsaved) => () => void): Promise<UnsavedChoice> {
  return new Promise((resolve) => {
    useUnsaved.getState().current?.resolve("cancel");
    let ended = false;
    let stop = () => {};
    const done = (choice: UnsavedChoice) => {
      if (ended) return;
      ended = true;
      stop();
      resolve(choice);
    };
    useUnsaved.setState({ current: { action, tabs, resolve: done } });
    if (!watch) return;
    stop = watch((now) => {
      const current = useUnsaved.getState().current;
      if (ended || current?.resolve !== done) return;
      if (!now || now.length === 0) {
        useUnsaved.setState({ current: null });
        done("saved");
      } else {
        useUnsaved.setState({ current: { ...current, tabs: now } });
      }
    });
    if (ended) stop();
  });
}

export function UnsavedHost() {
  const current = useUnsaved((s) => s.current);
  const finish = (choice: UnsavedChoice) => {
    current?.resolve(choice);
    useUnsaved.setState({ current: null });
  };

  // Once per question: the counts changing while it is open don't move the focus.
  const asked = current?.resolve;
  useEffect(() => {
    if (asked) requestAnimationFrame(focusSafeChoice);
  }, [asked]);
  // Held as the question appears (not as its counts change): a click on its way doesn't save or discard.
  const choiceHold = useClickHold(asked, HOLD_DIALOG_MS);

  const tabs = current?.tabs ?? [];
  const total = tabs.reduce((n, t) => n + t.count, 0);
  const prod = tabs.some((t) => t.prod);

  return (
    <Dialog open={!!current} onOpenChange={(o) => !o && finish("cancel")}>
      {current && (
        <DialogContent
          className="max-w-[460px]"
          hideClose
          onOpenAutoFocus={(e) => e.preventDefault()}
          onInteractOutside={(e) => e.preventDefault()}
        >
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <PencilLine className="size-4 text-warning" />
              {tabs.length === 1 ? tr("tabs.changesArentSaved", { total }) : tr("tabs.changesTablesArentSaved", { tabsCount: tabs.length, total })}
              {prod && (
                <ProdBadge />
              )}
            </DialogTitle>
            <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
              {tr("tabs.saveTheseChangesBeforeIf", { action: current.action, structureNote: tabs.every((t) => t.structure)
                ? tr("tabs.structureChangesUndone")
                : tabs.some((t) => t.structure)
                  ? tr("tabs.editsNewRowsDeletionsStructure")
                  : tr("tabs.editsNewRowsDeletionsAll") })}
            </DialogDescription>
          </DialogHeader>
          <div className="mx-5 mb-4 flex max-h-52 flex-col divide-y divide-border overflow-auto rounded-md border border-border text-xs">
            {tabs.map((t, i) => (
              <div key={i} className="flex items-center gap-2 px-2.5 py-1.5">
                <span className="size-1.5 shrink-0 rounded-full bg-warning" />
                <span className="font-medium">{t.title}</span>
                <span className="min-w-0 truncate text-muted-foreground">
                  {t.connName}
                  {t.database ? ` · ${t.database}` : ""}
                </span>
                <span className="ml-auto shrink-0 text-muted-foreground tabular-nums">{tr("tabs.changes", { count: t.count })}</span>
              </div>
            ))}
          </div>
          <DialogFooter>
            <Button {...SAFE_CHOICE} variant="ghost" onClick={() => finish("cancel")}>
              {tr("tabs.cancel")}</Button>
            <Button variant="secondary" hold={choiceHold} onClick={() => finish("discard")}>
              {tr("tabs.discardChanges")}</Button>
            <Button hold={choiceHold} onClick={() => finish("save")}>
              {tr("tabs.save")}</Button>
          </DialogFooter>
        </DialogContent>
      )}
    </Dialog>
  );
}
