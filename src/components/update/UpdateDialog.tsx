// 检查更新 (1.18.0): looks, says what is new, downloads when asked, installs when asked again.
// The notes are plain text (src-tauri/src/update/notes.rs): nothing in them is a link or HTML.
// Loaded the first time it opens.
import { AlertCircle, Check, ExternalLink, Loader2 } from "lucide-react";
import { useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { toDbError } from "@/lib/api";
import { openSitePage } from "@/lib/report";
import { megabytes, type UpdateNote, type UpdateProblem, type UpdateView } from "@/lib/update";
import { useUpdate } from "@/stores/update";
import { tr } from "@/i18n";

import { percent } from "./UpdateBanner";

export default function UpdateDialog() {
  const open = useUpdate((s) => s.open);
  const view = useUpdate((s) => s.view);
  const error = useUpdate((s) => s.error);
  const close = useUpdate.getState().close;
  // Nothing is to be closed while files change places.
  const busy = view?.phase === "installing" || view?.phase === "preparing" || view?.phase === "prepared";
  return (
    <Dialog open={open} onOpenChange={(o) => !o && !busy && close()}>
      <DialogContent className="flex max-h-[85vh] max-w-[520px] flex-col" hideClose={busy} data-testid="update-dialog">
        {view ? <UpdateContents view={view} error={error} /> : <DialogTitle className="p-5 text-[15px]">{tr("update.title")}</DialogTitle>}
      </DialogContent>
    </Dialog>
  );
}

/** What the window says and offers, by the state. (Titles are given, for the tests without a dialog around it.) */
export function UpdateContents({ view, error, Title = DialogTitle, Description = DialogDescription }: { view: UpdateView; error: string | null; Title?: React.ElementType; Description?: React.ElementType }) {
  const u = useUpdate.getState();
  const [pageError, setPageError] = useState<string | null>(null);
  const page = () => {
    setPageError(null);
    openSitePage("downloads").catch((e) => setPageError(toDbError(e).message));
  };
  const { found, phase } = view;
  const problem: UpdateProblem | null = error ? { code: "command", text: error, page: true } : view.problem;
  const pageButton = (
    <Button variant="secondary" onClick={page} data-testid="update-page">
      <ExternalLink />
      {tr("update.downloadPage")}
    </Button>
  );
  const later = (
    <Button variant="secondary" onClick={u.later} data-testid="update-later">
      {tr("update.later")}
    </Button>
  );

  let title: string;
  let description: string | null = null;
  let buttons: React.ReactNode;
  if (phase === "checking") {
    title = tr("update.checking");
    buttons = (
      <Button variant="secondary" onClick={u.close}>
        {tr("common.close")}
      </Button>
    );
  } else if (!found) {
    title = problem ? tr("update.checkFailed") : view.latest ? tr("update.latest") : tr("update.title");
    description = view.latest ? tr("update.currentAndLatest", { version: view.version, latest: view.latest.version, date: view.latest.date }) : tr("update.current", { version: view.version });
    buttons = (
      <>
        {problem?.page && pageButton}
        {problem && problem.code !== "none" && (
          <Button variant="secondary" onClick={() => void u.check()} data-testid="update-again">
            {tr("update.tryAgain")}
          </Button>
        )}
        <Button autoFocus onClick={u.close}>
          {tr("common.close")}
        </Button>
      </>
    );
  } else {
    title = phase === "ready" ? tr("update.readyTitle", { version: found.version }) : phase === "downloading" ? tr("update.downloadingTitle", { version: found.version }) : phase === "idle" ? tr("update.bannerFound", { version: found.version }) : tr("update.bannerInstalling", { version: found.version });
    description = tr("update.about", { current: view.version, date: found.date, size: megabytes(found.size) });
    if (phase === "downloading") {
      buttons = (
        <>
          <Button variant="secondary" onClick={u.close}>
            {tr("update.hide")}
          </Button>
          <Button variant="secondary" onClick={u.cancel} data-testid="update-cancel">
            {tr("common.cancel")}
          </Button>
        </>
      );
    } else if (phase === "ready") {
      buttons = (
        <>
          {problem?.page && pageButton}
          <Button variant="secondary" onClick={u.close}>
            {tr("update.notNow")}
          </Button>
          <Button autoFocus onClick={() => void u.install()} data-testid="update-install">
            {problem ? tr("update.tryAgain") : tr("update.install")}
          </Button>
        </>
      );
    } else if (phase !== "idle") {
      buttons = null;
    } else if (view.blocked) {
      buttons = (
        <>
          {pageButton}
          {later}
        </>
      );
    } else {
      buttons = (
        <>
          {problem?.page && pageButton}
          {!found.skipped && (
            <Button variant="ghost" className="mr-auto" onClick={u.skip} data-testid="update-skip">
              {tr("update.skip")}
            </Button>
          )}
          {later}
          <Button autoFocus onClick={() => void u.download()} data-testid="update-download">
            {problem ? tr("update.tryAgain") : tr("update.download")}
          </Button>
        </>
      );
    }
  }

  return (
    <>
      <div className="flex min-h-0 flex-1 flex-col gap-2.5 px-5 pt-5 pb-4">
        <Title className="flex items-center gap-2 pr-6 text-[15px]">
          {(phase === "checking" || phase === "preparing" || phase === "prepared" || phase === "installing") && <Loader2 className="size-4 animate-spin text-muted-foreground" />}
          {title}
        </Title>
        {description && <Description className="selectable text-[12.5px] leading-relaxed text-muted-foreground">{description}</Description>}
        {view.test && <div className="rounded-md bg-warning/10 px-2.5 py-1.5 text-[12px] text-warning">{tr("update.testBuild")}</div>}
        {found && phase === "idle" && found.skipped && <p className="text-[12.5px] text-muted-foreground">{tr("update.skippedNote")}</p>}
        {found && (phase === "idle" || phase === "downloading") && <Notes notes={found.notes} />}
        {phase === "downloading" && (
          <div className="flex flex-col gap-1.5">
            <div role="progressbar" aria-valuenow={percent(view)} aria-valuemin={0} aria-valuemax={100} className="h-1.5 overflow-hidden rounded-full bg-hover">
              <div className="h-full rounded-full bg-primary transition-[width]" style={{ width: `${percent(view)}%` }} />
            </div>
            <span className="text-[12px] text-muted-foreground tabular-nums">{tr("update.progress", { got: megabytes(view.got), size: megabytes(found?.size ?? 0) })}</span>
          </div>
        )}
        {phase === "ready" && (
          <div className="flex flex-col gap-1.5 text-[12.5px] leading-relaxed">
            <span className="flex items-start gap-1.5">
              <Check className="mt-0.5 size-3.5 shrink-0 text-success" />
              {tr("update.verified")}
            </span>
            <span className="text-muted-foreground">{tr("update.readyNote")}</span>
          </div>
        )}
        {found && phase === "idle" && view.blocked && <Trouble text={view.blocked.text} tone="warning" />}
        {problem && phase !== "checking" && <Trouble text={problem.text} tone="error" />}
        {pageError && <Trouble text={tr("update.pageFailed", { message: pageError })} tone="error" />}
      </div>
      {buttons && <DialogFooter>{buttons}</DialogFooter>}
    </>
  );
}

function Trouble({ text, tone }: { text: string; tone: "warning" | "error" }) {
  return (
    <div className={`flex items-start gap-1.5 text-[12.5px] leading-relaxed ${tone === "error" ? "text-destructive" : "text-warning"}`} data-testid="update-trouble">
      <AlertCircle className="mt-0.5 size-3.5 shrink-0" />
      <span className="selectable min-w-0 break-words whitespace-pre-line">{text}</span>
    </div>
  );
}

function Notes({ notes }: { notes: UpdateNote[] }) {
  // Neighbouring bullets are one list.
  const groups: { bullet: boolean; lines: string[] }[] = [];
  for (const n of notes) {
    const last = groups[groups.length - 1];
    if (last && last.bullet && n.bullet) last.lines.push(n.text);
    else groups.push({ bullet: n.bullet, lines: [n.text] });
  }
  return (
    <div className="selectable min-h-0 flex-1 overflow-y-auto rounded-md border border-border bg-background px-3 py-2.5 text-[12.5px] leading-relaxed break-words" tabIndex={0} data-testid="update-notes">
      {groups.length === 0 && <span className="text-muted-foreground">{tr("update.noNotes")}</span>}
      {groups.map((g, i) =>
        g.bullet ? (
          <ul key={i} className="my-1 list-disc pl-4">
            {g.lines.map((l, j) => (
              <li key={j}>{l}</li>
            ))}
          </ul>
        ) : (
          <p key={i} className="my-1 font-medium">
            {g.lines[0]}
          </p>
        ),
      )}
    </div>
  );
}
