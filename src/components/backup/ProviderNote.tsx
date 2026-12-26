// What the hosting provider itself keeps as backups (1.12.0), from its official pages (checked
// 2026-12-13, sources in docs/providers.md). Plain facts and a link; no API tokens, no calls.
import { invoke } from "@/lib/invoke";
import { ExternalLink, LifeBuoy } from "lucide-react";

import { tr } from "@/i18n";
import { type Provider, PROVIDER_NAMES } from "@/lib/project";

type Name = "Supabase" | "Neon" | "PlanetScale" | "Railway" | "Render" | "Upstash" | "Atlas";
type Fact = { text: `backup.provider${Name}`; where: `backup.provider${Name}Where`; url: string };

/** The URLs must stay in `BACKUP_DOC_LINKS` (providers.rs): only those are opened. */
export const PROVIDER_BACKUPS: Partial<Record<Provider, Fact>> = {
  supabase: { text: "backup.providerSupabase", where: "backup.providerSupabaseWhere", url: "https://supabase.com/docs/guides/platform/backups" },
  neon: { text: "backup.providerNeon", where: "backup.providerNeonWhere", url: "https://neon.com/docs/introduction/branch-restore" },
  planetScale: { text: "backup.providerPlanetScale", where: "backup.providerPlanetScaleWhere", url: "https://planetscale.com/docs/postgres/backups" },
  railway: { text: "backup.providerRailway", where: "backup.providerRailwayWhere", url: "https://docs.railway.com/reference/backups" },
  render: { text: "backup.providerRender", where: "backup.providerRenderWhere", url: "https://render.com/docs/postgresql-backups" },
  upstash: { text: "backup.providerUpstash", where: "backup.providerUpstashWhere", url: "https://upstash.com/docs/redis/features/backup" },
  atlas: { text: "backup.providerAtlas", where: "backup.providerAtlasWhere", url: "https://www.mongodb.com/docs/atlas/backup-restore-cluster/" },
};

export const PROVIDER_CHECKED = "2026-12-13";

export function ProviderNote({ provider }: { provider: Provider }) {
  const fact = PROVIDER_BACKUPS[provider];
  if (!fact) return null;
  return (
    <div className="mx-3 mt-2 flex items-start gap-2 rounded-md border border-border bg-muted/50 px-3 py-2 text-[12px]">
      <LifeBuoy className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" />
      <div className="flex min-w-0 flex-col gap-1">
        <div className="font-medium">{tr("backup.providerTitle", { provider: PROVIDER_NAMES[provider] })}</div>
        <div className="text-foreground/80">{tr(fact.text)}</div>
        <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11.5px] text-muted-foreground">
          <span>{tr("backup.providerWhere", { where: tr(fact.where) })}</span>
          <span>
            {tr("backup.providerNote")} · {tr("backup.providerChecked", { date: PROVIDER_CHECKED })}
          </span>
          <button type="button" className="flex items-center gap-1 text-primary hover:underline" onClick={() => void invoke("open_provider_docs", { url: fact.url })}>
            <ExternalLink className="size-3" />
            {tr("backup.providerLink")}
          </button>
        </div>
      </div>
    </div>
  );
}
