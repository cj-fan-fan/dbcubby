import { useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { missedText } from "@/lib/scheduleText";
import { formatTime } from "@/lib/utils";
import { useSchedule } from "@/stores/schedule";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

/** Runs missed while the app was closed or the Mac asleep: one line per task, run each once? */
export default function MissedDialog() {
  const missed = useSchedule((s) => s.missed);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  useEffect(() => setPicked(new Set(missed.map((m) => m.taskId))), [missed]);
  const answer = (run: string[]) => void useSchedule.getState().answerMissed(run);
  return (
    <Dialog open={missed.length > 0} onOpenChange={(o) => !o && answer([])}>
      {missed.length > 0 && (
        <DialogContent className="max-w-[480px]" onOpenAutoFocus={(e) => e.preventDefault()}>
          <DialogHeader>
            <DialogTitle>{tr("schedule.someScheduledTasksMissedTheir")}</DialogTitle>
            <DialogDescription className="text-[12.5px] leading-relaxed">
              {tr("schedule.runTimeCameWhileApp")}</DialogDescription>
          </DialogHeader>
          <ul className="mx-5 mb-2 flex max-h-72 flex-col gap-1 overflow-auto">
            {missed.map((m) => (
              <li key={m.taskId}>
                <label className="flex items-center gap-2.5 rounded-md px-2 py-1.5 text-[13px] hover:bg-hover">
                  <input
                    type="checkbox"
                    className="accent-primary"
                    checked={picked.has(m.taskId)}
                    onChange={(e) =>
                      setPicked((s) => {
                        const n = new Set(s);
                        if (e.target.checked) n.add(m.taskId);
                        else n.delete(m.taskId);
                        return n;
                      })
                    }
                  />
                  <span className="min-w-0 flex-1 truncate font-medium">{m.name}</span>
                  <span className="shrink-0 text-xs text-muted-foreground">
                    {tr("schedule.missedLast", { span: missedText(m.span), time: formatTime(m.span.last * 1000) })}
                  </span>
                </label>
              </li>
            ))}
          </ul>
          <p className="mx-5 mb-4 text-xs text-muted-foreground">
            {tr("schedule.changeCatchUpOnceAutomatically")}<button
              className="mx-0.5 text-primary hover:underline"
              onClick={() => {
                answer([]);
                useUi.getState().openSettings("schedule");
              }}
            >
              {tr("schedule.settingsScheduledTasks")}</button>
            {tr("schedule.missedRunsSettingTail")}</p>
          <DialogFooter>
            <Button variant="secondary" onClick={() => answer([])}>
              {tr("schedule.dontCatchUp")}</Button>
            <Button disabled={picked.size === 0} onClick={() => answer([...picked])}>
              {tr("schedule.runSelected", { size: picked.size })}</Button>
          </DialogFooter>
        </DialogContent>
      )}
    </Dialog>
  );
}
