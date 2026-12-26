// "Changed outside DBCubby since last time" (1.12.0): one line per connection with a report
// that has outside changes, in plain words; "Restore from Snapshot" when a backup has the table;
// own changes (made in DBCubby) folded away. Loaded only when a report arrives.
import { ArchiveRestore, ChevronDown, ChevronRight, Info } from "lucide-react";
import { useState } from "react";

import { Banner } from "@/components/schemaDiff/shared";
import { tr } from "@/i18n";
import { changeRef, changeText, type DriftReport, driftSentence, unknownOwnSentence } from "@/lib/backup";
import { Button } from "@/components/ui/button";
import { answerIntro } from "@/lib/backupIntro";
import { dismissDrift, useDrift } from "@/stores/backupAsk";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";

export default function DriftBanner() {
  const reports = useDrift((s) => s.reports);
  const intro = useDrift((s) => s.intro);
  const introDone = useDrift((s) => s.introDone);
  return (
    <>
      {intro && intro.length > 0 && (
        <Banner tone="muted" onClose={() => void answerIntro(false)}>
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
            <span className="font-medium text-foreground">{tr("backup.introTitle")}</span>
            <span>{tr("backup.introMessage", { count: intro.length })}</span>
            <span className="flex gap-1.5">
              <Button size="sm" onClick={() => void answerIntro(true)}>
                {tr("backup.introTurnOn")}
              </Button>
              <Button size="sm" variant="ghost" onClick={() => void answerIntro(false)}>
                {tr("backup.introLater")}
              </Button>
            </span>
          </div>
        </Banner>
      )}
      {introDone !== null && (
        <Banner tone="success" onClose={() => useDrift.setState({ introDone: null })}>
          {tr("backup.introDone", { count: introDone })}
        </Banner>
      )}
      {Object.values(reports).map((r) => (
        <DriftLine key={r.connId} report={r} />
      ))}
    </>
  );
}

function DriftLine({ report }: { report: DriftReport }) {
  const name = useConnections((s) => s.configs.find((c) => c.id === report.connId)?.name ?? report.connId);
  const [explain, setExplain] = useState(false);
  const [ownOpen, setOwnOpen] = useState(false);
  const outside = report.changes.filter((c) => !c.own);
  const own = report.changes.filter((c) => c.own);
  if (outside.length === 0) return null;
  const restorable = outside.filter((c) => c.backup);
  return (
    <Banner tone="warning" onClose={() => dismissDrift(report.connId)}>
      <div className="flex flex-col gap-1">
        <div className="font-medium">
          {tr("backup.driftConn", { name })}
          {tr("backup.driftTitle")}
        </div>
        <div className="text-foreground/85">{driftSentence(report)}</div>
        {unknownOwnSentence(report) && <div className="text-[12px] text-muted-foreground">{unknownOwnSentence(report)}</div>}
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[12px]">
          {restorable.map((c, i) => (
            <button
              key={i}
              type="button"
              className="flex items-center gap-1 text-primary hover:underline"
              onClick={() => useTabs.getState().openBackup(report.connId, null, { entryId: c.backup, table: changeRef(c) })}
            >
              <ArchiveRestore className="size-3.5" />
              {tr("backup.restoreFromSnapshot")}
              {restorable.length > 1 && <span className="ml-0.5 rounded bg-primary/10 px-1 font-mono">{changeRef(c)}</span>}
            </button>
          ))}
          {own.length > 0 && (
            <button type="button" className="flex items-center gap-0.5 text-muted-foreground hover:text-foreground" onClick={() => setOwnOpen((v) => !v)}>
              {ownOpen ? <ChevronDown className="size-3" /> : <ChevronRight className="size-3" />}
              {tr("backup.ownChanges", { count: own.length })}
            </button>
          )}
          <button type="button" className="flex items-center gap-1 text-muted-foreground hover:text-foreground" onClick={() => setExplain((v) => !v)}>
            <Info className="size-3.5" />
            {tr("backup.whatIsThis")}
          </button>
        </div>
        {ownOpen && (
          <ul className="ml-4 list-disc text-[12px] text-muted-foreground">
            {own.map((c, i) => (
              <li key={i}>{changeText(c)}</li>
            ))}
          </ul>
        )}
        {explain && <div className="text-[12px] text-muted-foreground">{tr("backup.driftExplain")}</div>}
      </div>
    </Banner>
  );
}
