// Plain-language explanation of a failed connection (1.11.0): what happened, the likely
// cause, what to do; the raw error (passwords masked) under 「技术细节」. The backend sorts
// the error into a category (src-tauri/src/project/diagnose.rs); the words are here.
import { ExternalLink } from "lucide-react";
import { invoke } from "@/lib/invoke";
import { useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { type AllowListPlace, type Diagnosis, projectApi, PROVIDER_NAMES } from "@/lib/project";
import type { ConnectionConfig, DbError } from "@/lib/types";
import { joinSentences, tr } from "@/i18n";

function allowPlace(p: AllowListPlace): string {
  switch (p) {
    case "supabaseNetworkRestrictions":
      return tr("project.placeSupabase");
    case "neonIpAllow":
      return tr("project.placeNeon");
    case "planetScalePassword":
      return tr("project.placePlanetScale");
    case "renderAccessControl":
      return tr("project.placeRender");
    case "upstashAllowlist":
      return tr("project.placeUpstash");
    default:
      return tr("project.placeAtlas");
  }
}

/** Title, cause and action lines of a diagnosis. */
export function diagnosisText(d: Diagnosis): { title: string; cause: string; actions: string[] } {
  const host = d.host ?? "";
  const port = String(d.port ?? "");
  switch (d.category) {
    case "auth":
      return { title: tr("project.diagAuthTitle"), cause: tr("project.diagAuthCause"), actions: [tr("project.diagAuthAction")] };
    case "poolerTenant":
      return { title: tr("project.diagPoolerTenantTitle"), cause: tr("project.diagPoolerTenantCause"), actions: [tr("project.diagPoolerTenantAction")] };
    case "hostNotFound":
      return {
        title: tr("project.diagHostNotFoundTitle"),
        cause: tr("project.diagHostNotFoundCause", { host }),
        actions: [d.suggestion ? tr("project.diagDidYouMean", { suggestion: d.suggestion }) : tr("project.diagHostNotFoundAction")],
      };
    case "supabasePaused":
      return { title: tr("project.diagSupabasePausedTitle"), cause: tr("project.diagSupabasePausedCause"), actions: [tr("project.diagSupabasePausedAction")] };
    case "refused":
      return d.local
        ? { title: tr("project.diagRefusedTitle"), cause: tr("project.diagRefusedCauseLocal", { port }), actions: [tr("project.diagRefusedActionLocal")] }
        : { title: tr("project.diagRefusedTitle"), cause: tr("project.diagRefusedCause", { host, port }), actions: [tr("project.diagRefusedAction")] };
    case "timeout": {
      const actions = [tr("project.diagTimeoutAction")];
      if (d.allowList) actions.push(tr("project.diagAllowListAt", { place: allowPlace(d.allowList) }));
      if (d.provider === "neon") actions.push(tr("project.diagNeonWaking"));
      return { title: tr("project.diagTimeoutTitle"), cause: tr("project.diagTimeoutCause", { seconds: d.timeoutSecs }), actions };
    }
    case "ipv6Unreachable":
      return d.provider === "supabase"
        ? { title: tr("project.diagIpv6Title"), cause: tr("project.diagIpv6Cause"), actions: [tr("project.diagIpv6Action")] }
        : { title: tr("project.diagIpv6Title"), cause: tr("project.diagIpv6CauseGeneric"), actions: [tr("project.diagIpv6ActionGeneric")] };
    case "sslRequired":
      return { title: tr("project.diagSslTitle"), cause: tr("project.diagSslCause"), actions: [tr("project.diagSslAction")] };
    case "sslOrAllowList": {
      // The same message for both causes: both are told, the likelier first.
      const ssl = tr("project.diagSslOrAllowSsl");
      const ip = d.allowList ? joinSentences([tr("project.diagSslOrAllowIp"), tr("project.diagAllowListAt", { place: allowPlace(d.allowList) })]) : tr("project.diagSslOrAllowIp");
      return { title: tr("project.diagSslOrAllowTitle"), cause: tr("project.diagSslOrAllowCause"), actions: d.sslFirst ? [ssl, ip] : [ip, ssl] };
    }
    case "databaseNotFound":
      return { title: tr("project.diagDbTitle"), cause: tr("project.diagDbCause"), actions: [tr("project.diagDbAction")] };
    case "tooManyConnections":
      return { title: tr("project.diagTooManyTitle"), cause: tr("project.diagTooManyCause"), actions: [tr("project.diagTooManyAction")] };
    default:
      return {
        title: tr("project.diagInternalTitle"),
        cause: tr("project.diagInternalCause", { host }),
        actions: [d.provider === "railway" ? tr("project.railwayInternal") : tr("project.renderInternal")],
      };
  }
}

/** Asks the backend for the diagnosis of `error` (null while loading or when there is none). */
export function useDiagnosis(
  error: DbError | null | undefined,
  target: { id?: string; config?: ConnectionConfig; password?: string | null },
): { diagnosis: Diagnosis | null; loading: boolean } {
  const [state, setState] = useState<{ diagnosis: Diagnosis | null; loading: boolean }>({ diagnosis: null, loading: !!error });
  const key = error ? `${error.message}\u0000${error.detail ?? ""}\u0000${error.code ?? ""}` : "";
  const { id, config, password } = target;
  useEffect(() => {
    if (!error) {
      setState({ diagnosis: null, loading: false });
      return;
    }
    let live = true;
    setState({ diagnosis: null, loading: true });
    projectApi.diagnose(error, { id, config, password }).then(
      (d) => live && setState({ diagnosis: d, loading: false }),
      () => live && setState({ diagnosis: null, loading: false }),
    );
    return () => {
      live = false;
    };
    // `config` changes identity on every render of the dialog; the error is what matters.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, id]);
  return state;
}

export function DiagnosisView({ d, onUseSuggestion }: { d: Diagnosis; onUseSuggestion?: (host: string) => void }) {
  const t = diagnosisText(d);
  return (
    <div className="flex flex-col gap-1">
      <span className="font-medium text-destructive">{t.title}</span>
      <div>
        <span className="text-muted-foreground">{tr("project.diagCause")} · </span>
        {t.cause}
      </div>
      <div>
        <span className="text-muted-foreground">{tr("project.diagAction")} · </span>
        {joinSentences(t.actions)}
      </div>
      <div className="flex flex-wrap items-center gap-2">
        {d.suggestion && onUseSuggestion && (
          <Button size="sm" variant="secondary" className="h-6" onClick={() => onUseSuggestion(d.suggestion!)}>
            {tr("project.useSuggestion")}
          </Button>
        )}
        {d.docs && d.provider && (
          <button type="button" className="flex items-center gap-1 text-primary hover:underline" onClick={() => void invoke("open_provider_docs", { url: d.docs })}>
            <ExternalLink className="size-3" />
            {tr("project.docsLink", { provider: PROVIDER_NAMES[d.provider] })}
          </button>
        )}
      </div>
      <details className="mt-0.5">
        <summary className="cursor-default text-muted-foreground">{tr("project.technicalDetails")}</summary>
        <pre className="selectable mt-1 font-mono text-[11px] break-words whitespace-pre-wrap text-muted-foreground">{d.technical}</pre>
      </details>
    </div>
  );
}
