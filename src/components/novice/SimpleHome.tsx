// 新手界面 (1.15.0): the empty page in simple mode — 「连上你的项目」, a field for a pasted
// connection string, 「用示例库试一试」 — and the first-launch question for a fresh install.
// Loaded only when shown (simple mode, or the question).
import { BookOpen, ClipboardPaste, Database, FolderOpen, LayoutGrid, Loader2, MessagesSquare, Sparkles, Stethoscope } from "lucide-react";
import { useState } from "react";

import { AppIcon } from "@/components/layout/AppIcon";
import { Button } from "@/components/ui/button";
import { api, toDbError } from "@/lib/api";
import { chooseProjectFolder, openBackupRestore, openDbNotes, openHealthCheck, openQa } from "@/lib/commands";
import { knownScheme, looksLikeConnectionString, pasteProblem, projectApi, UNSUPPORTED_NAMES } from "@/lib/project";
import { nodeKey, useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

/** 「你熟悉数据库吗？」: a card on the empty page, not a modal (menus and ⌘K stay usable). */
export function FirstRunQuestion() {
  const setMode = useNovice((s) => s.setMode);
  const choice = (mode: "full" | "simple", title: string, sub: string, icon: React.ReactNode, testId: string) => (
    <button
      data-testid={testId}
      onClick={() => void setMode(mode, true)}
      className="flex w-[260px] flex-col items-start gap-1.5 rounded-xl border border-border bg-background p-4 text-left transition-colors hover:border-primary hover:bg-hover"
    >
      <span className="flex items-center gap-2 text-[13.5px] font-semibold">
        {icon}
        {title}
      </span>
      <span className="text-[12px] leading-relaxed text-muted-foreground">{sub}</span>
    </button>
  );
  return (
    <div className="flex h-full flex-col items-center justify-center gap-5 p-8 text-center" role="group" aria-label={tr("novice.askTitle")}>
      <AppIcon />
      <div>
        <div className="text-[17px] font-semibold">{tr("novice.askTitle")}</div>
        <div className="mt-1 text-[13px] text-muted-foreground">{tr("novice.askLead")}</div>
      </div>
      <div className="flex flex-wrap justify-center gap-3">
        {choice("full", tr("novice.askFamiliar"), tr("novice.askFamiliarSub"), <LayoutGrid className="size-4 text-primary" />, "novice-full")}
        {choice("simple", tr("novice.askNew"), tr("novice.askNewSub"), <Sparkles className="size-4 text-primary" />, "novice-simple")}
      </div>
      <div className="text-xs text-faint-foreground">{tr("novice.askLater")}</div>
    </div>
  );
}

/** The connection string field: the same path as pasting on the empty page (1.11.0). */
function PasteField() {
  const [text, setText] = useState("");
  const [note, setNote] = useState<string | null>(null);
  const go = async () => {
    const t = text.trim();
    if (!t) return;
    // The type is recognized but something in it is wrong: say what.
    const problem = pasteProblem(t);
    if (problem) return setNote(problem.kind === "port" ? tr("novice.pasteBadPort", { port: problem.port }) : tr("novice.pasteNoHost"));
    // A recognized type that still doesn't read: the backend says why (unencoded characters…).
    if (!looksLikeConnectionString(t) && !knownScheme(t)) return setNote(tr("novice.pasteNotRecognized"));
    try {
      const r = await projectApi.parse(t);
      if (!r.config) {
        return setNote(
          r.failure === "unsupported" && r.scheme
            ? tr("project.pasteUnsupported", { scheme: UNSUPPORTED_NAMES[r.scheme] ?? r.scheme })
            : r.failure === "malformed"
              ? tr("project.pasteMalformed")
              : r.failure === "unencodedChars"
                ? tr("project.pasteUnencoded")
                : tr("novice.pasteNotRecognized"),
        );
      }
      setNote(null);
      setText("");
      useUi.getState().openPrefilledConnection({ config: r.config, password: r.password, source: "paste" });
    } catch (e) {
      setNote(toDbError(e).message);
    }
  };
  return (
    <div className="flex w-full max-w-[460px] flex-col gap-1.5">
      <form
        className="flex gap-2"
        onSubmit={(e) => {
          e.preventDefault();
          void go();
        }}
      >
        <input
          value={text}
          onChange={(e) => {
            setText(e.target.value);
            // Emptied: the red note about what was there goes too.
            if (!e.target.value.trim()) setNote(null);
          }}
          aria-label={tr("novice.pasteTitle")}
          placeholder={tr("novice.pastePlaceholder")}
          spellCheck={false}
          autoComplete="off"
          className="h-8 min-w-0 flex-1 rounded-md border border-border bg-background px-2.5 font-mono text-[12px] outline-none placeholder:font-sans placeholder:text-faint-foreground focus:border-primary"
        />
        <Button type="submit" variant="secondary" disabled={!text.trim()}>
          <ClipboardPaste />
          {tr("novice.pasteGo")}
        </Button>
      </form>
      <div className={note ? "text-left text-xs text-destructive" : "text-left text-xs text-muted-foreground"}>{note ?? tr("novice.pasteHint")}</div>
    </div>
  );
}

/** 「用示例库试一试」: the app's own copy (never the repository's file), then Ask on it. */
export async function trySample(setBusy: (b: boolean) => void, setError: (e: string | null) => void) {
  setBusy(true);
  setError(null);
  try {
    const before = useConnections.getState().configs.find((c) => c.id === useNovice.getState().sampleConn)?.filePath ?? null;
    const cfg = await api.noviceSample();
    const conns = useConnections.getState();
    // Rebuilt after its file was deleted: the new copy is another file, and an
    // open connection still reads the deleted one, so it is closed first (asking as usual when
    // something unsaved is open on it), then opened on the new file.
    if (before && before !== cfg.filePath && (conns.status[cfg.id]?.state ?? "idle") !== "idle") {
      await conns.disconnect(cfg.id);
    }
    await conns.reloadConfigs();
    useNovice.setState({ sampleConn: cfg.id });
    conns.setSelected(nodeKey.conn(cfg.id));
    await conns.expandConnection(cfg.id);
    useTabs.getState().openQa(cfg.id, { database: null });
  } catch (e) {
    setError(tr("novice.sampleFailed", { message: toDbError(e).message }));
  } finally {
    setBusy(false);
  }
}

function SampleButton({ compact = false }: { compact?: boolean }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  return (
    <div className="flex flex-col items-center gap-1">
      <Button variant={compact ? "ghost" : "secondary"} size={compact ? "sm" : "default"} disabled={busy} onClick={() => void trySample(setBusy, setError)}>
        {busy ? <Loader2 className="animate-spin" /> : <Sparkles />}
        {busy ? tr("novice.sampleBusy") : tr("novice.sampleButton")}
      </Button>
      {!compact && !error && <div className="max-w-[420px] text-xs text-muted-foreground">{tr("novice.sampleHint")}</div>}
      {error && (
        <div role="alert" className="max-w-[420px] text-xs text-destructive">
          {error}
        </div>
      )}
    </div>
  );
}

/** The four things simple mode shows, for the connection selected (else the first one). */
function QuickActions() {
  const configs = useConnections((s) => s.configs);
  const selected = useConnections((s) => s.selected);
  const connId = (selected && configs.find((c) => selected.includes(c.id))?.id) ?? configs[0]?.id;
  const name = configs.find((c) => c.id === connId)?.name ?? "";
  if (!connId) return null;
  const btn = (label: string, icon: React.ReactNode, run: () => void) => (
    <Button variant="secondary" onClick={run}>
      {icon}
      {label}
    </Button>
  );
  return (
    <div className="flex flex-col items-center gap-2">
      <div className="text-xs text-muted-foreground">{tr("novice.quickFor", { name })}</div>
      <div className="flex flex-wrap justify-center gap-2">
        {btn(tr("novice.quickAsk"), <MessagesSquare />, () => openQa(connId))}
        {btn(tr("novice.quickHealth"), <Stethoscope />, () => openHealthCheck(connId))}
        {btn(tr("novice.quickBackup"), <Database />, () => openBackupRestore(connId))}
        {btn(tr("novice.quickNotes"), <BookOpen />, () => openDbNotes(connId))}
      </div>
    </div>
  );
}

export default function SimpleHome() {
  const ask = useNovice((s) => s.ask);
  const hasConnections = useConnections((s) => s.configs.length > 0);
  if (ask) return <FirstRunQuestion />;
  const links = (
    <div className="flex gap-4 text-xs">
      <button className="text-primary hover:underline" onClick={() => useNovice.getState().openGlossary(null)}>
        {tr("novice.glossaryLink")}
      </button>
      <button className="text-primary hover:underline" onClick={() => useNovice.getState().setMoreOpen(true)}>
        {tr("novice.moreLink")}
      </button>
    </div>
  );
  if (hasConnections) {
    return (
      <div data-paste-connection className="flex h-full flex-col items-center justify-center-safe gap-6 overflow-auto p-8 text-center" data-testid="simple-home">
        <div className="text-[15px] font-semibold">{tr("novice.withConnLead")}</div>
        <QuickActions />
        <div className="flex flex-wrap items-center justify-center gap-2 border-t border-border pt-5">
          <Button variant="ghost" size="sm" onClick={() => void chooseProjectFolder()}>
            <FolderOpen />
            {tr("novice.homeTitle")}
          </Button>
          <SampleButton compact />
        </div>
        <PasteField />
        {links}
      </div>
    );
  }
  return (
    <div data-paste-connection className="flex h-full flex-col items-center justify-center-safe gap-5 overflow-auto p-8 text-center" data-testid="simple-home">
      <div className="flex size-14 items-center justify-center rounded-2xl bg-muted">
        <FolderOpen className="size-7 text-muted-foreground" strokeWidth={1.5} />
      </div>
      <div>
        <div className="text-[17px] font-semibold">{tr("novice.homeTitle")}</div>
        <div className="mx-auto mt-1 max-w-[460px] text-[13px] leading-relaxed text-muted-foreground">{tr("novice.homeLead")}</div>
      </div>
      <Button className="h-9 px-4 text-[14px]" onClick={() => void chooseProjectFolder()}>
        <FolderOpen />
        {tr("project.openProjectFolder")}
      </Button>
      <div className="mt-2 text-xs text-faint-foreground">{tr("novice.pasteTitle")}</div>
      <PasteField />
      <div className="mt-2 text-xs text-faint-foreground">{tr("novice.sampleTitle")}</div>
      <SampleButton />
      {links}
    </div>
  );
}
