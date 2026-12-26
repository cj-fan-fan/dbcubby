// Provider, TLS and pooler notes shared by the project list and the connection dialog (1.11.0).
import { type FoundView, PROVIDER_NAMES } from "@/lib/project";
import { tr } from "@/i18n";

/** Notes about the provider, TLS and pooler for an item. */
export function providerNotes(f: {
  provider: FoundView["provider"];
  transactionPool: boolean;
  cockroach: boolean;
  host?: string | null;
}): string[] {
  const out: string[] = [];
  const p = f.provider;
  if (p) {
    const name = PROVIDER_NAMES[p.provider];
    if (p.endpoint === "internal") {
      out.push(p.provider === "railway" ? tr("project.railwayInternal") : tr("project.renderInternal"));
    } else {
      if (p.tls === "verifyFull") out.push(tr("project.tlsVerifyFull", { provider: name }));
      if (p.tls === "requireOnly") out.push(tr("project.tlsRequire", { provider: name }));
      if (p.provider === "supabase") {
        if (p.endpoint === "direct") out.push(tr("project.supabaseDirect"));
        if (p.endpoint === "sessionPooler") out.push(tr("project.supabaseSession"));
        if (p.endpoint === "transactionPooler") out.push(tr("project.supabaseTransaction"));
      }
      if (p.provider === "neon") {
        if (p.endpoint === "transactionPooler") out.push(tr("project.neonPooler"));
        out.push(tr("project.neonWakes"));
      }
    }
  }
  if (f.transactionPool && p?.endpoint !== "internal") out.push(tr("project.transactionPool"));
  if (f.cockroach) out.push(tr("project.cockroachNote"));
  return out;
}

