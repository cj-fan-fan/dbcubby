// 1.18.0: a new version, one on its way, or what became of the last installation; one line above
// the tabs, never a window of its own accord. Loaded only when there is something to say.
import { Download } from "lucide-react";

import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { openSitePage } from "@/lib/report";
import type { UpdateView } from "@/lib/update";
import { useUpdate } from "@/stores/update";
import { tr } from "@/i18n";

export default function UpdateBanner() {
  const view = useUpdate((s) => s.view);
  return view && <UpdateLines view={view} />;
}

export function UpdateLines({ view }: { view: UpdateView }) {
  const u = useUpdate.getState();
  const o = view.outcome;
  if (o?.installed) {
    return (
      <Banner tone="success" onClose={u.seen}>
        {tr("update.installed", { version: o.to })}
      </Banner>
    );
  }
  if (o) {
    return (
      <Banner tone="warning" tall onClose={u.seen}>
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          <span className="min-w-0 whitespace-pre-line">{tr("update.notInstalled", { to: o.to, current: view.version, why: o.why ?? "" })}</span>
          <Button size="sm" variant="secondary" onClick={() => void openSitePage("downloads").catch(() => {})}>
            {tr("update.downloadPage")}
          </Button>
        </div>
      </Banner>
    );
  }
  const version = view.found?.version ?? "";
  const line =
    view.phase === "downloading"
      ? tr("update.bannerDownloading", { version, percent: percent(view) })
      : view.phase === "ready" || view.phase === "prepared"
        ? tr("update.bannerReady", { version })
        : view.phase === "preparing" || view.phase === "installing"
          ? tr("update.bannerInstalling", { version })
          : tr("update.bannerFound", { version });
  return (
    <Banner tone="muted" tall onClose={view.phase === "idle" ? u.later : undefined}>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1" data-testid="update-banner">
        <span className="flex min-w-0 items-center gap-1.5 text-foreground">
          <Download className="size-3.5 shrink-0 text-primary" />
          {line}
        </span>
        <Button size="sm" variant="secondary" onClick={u.show}>
          {view.phase === "idle" ? tr("update.whatsNew") : tr("update.show")}
        </Button>
      </div>
    </Banner>
  );
}

export function percent(view: UpdateView): number {
  const size = view.found?.size ?? 0;
  return size > 0 ? Math.min(100, Math.floor((view.got / size) * 100)) : 0;
}
