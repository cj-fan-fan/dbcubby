// The connection dialog's "AI 助手" tab (1.9.0): what this connection may send to the AI
// helpers, and whether only a local model may see it. Saved as soon as it changes. Loaded the
// first time the tab opens.
import { Loader2 } from "lucide-react";
import { useEffect, useState } from "react";

import { Toggle } from "@/components/connection/formBits";
import { aiApi, type ConnAi, type ConnAiInfo, SEND_LABELS, type SendLevel, SOURCE_LABELS } from "@/lib/ai";
import { toDbError } from "@/lib/api";
import type { DbKind, Environment } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

const HINTS: Record<SendLevel, string> = {
  get none() { return tr("ai.connectionDoesntUseAIAssistant"); },
  get schema() { return tr("ai.sendsOnlyStructureRelatedTables"); },
  get samples() { return tr("ai.alsoSendsFewSampleRows"); },
};

export default function AiConnTab({ connId, kind, environment }: { connId: string; kind: DbKind; environment: Environment }) {
  const [info, setInfo] = useState<ConnAiInfo | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    aiApi.conn(connId).then(setInfo, (e) => setError(toDbError(e).message));
  }, [connId]);

  const save = async (patch: Partial<ConnAi>) => {
    if (!info) return;
    try {
      setInfo(await aiApi.setConn(connId, { ...info.conn, ...patch }));
      setError(null);
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  if (kind === "redis") {
    return <p className="text-xs leading-relaxed text-muted-foreground">{tr("ai.redisDoesntHaveAIAssistant")}</p>;
  }
  if (!info) return error ? <div className="text-xs text-destructive">{error}</div> : <Loader2 className="mx-auto mt-6 size-4 animate-spin text-muted-foreground" />;

  const prod = info.production || environment === "prod";
  return (
    <div className="flex flex-col gap-3 text-[12.5px]">
      <p className="text-xs leading-relaxed text-muted-foreground">
        {tr("ai.whatConnectionSendAIWhen")}</p>
      <section className="flex flex-col gap-1.5">
        <h4 className="font-medium">{tr("ai.whatSentAI")}</h4>
        <div className="overflow-hidden rounded-md border border-border">
          {(["none", "schema", "samples"] as SendLevel[]).map((lv) => {
            const disabled = lv === "samples" && prod;
            return (
              <label
                key={lv}
                className={cn(
                  "flex items-start gap-2 border-b border-border/60 px-2.5 py-2 last:border-b-0",
                  info.conn.send === lv && "bg-active/60",
                  disabled && "opacity-50",
                )}
                title={disabled ? tr("ai.productionConnectionsSendMostStructu") : undefined}
              >
                <input
                  type="radio"
                  name="ai-send"
                  className="mt-0.5"
                  checked={info.conn.send === lv}
                  disabled={disabled}
                  onChange={() => void save({ send: lv })}
                />
                <span className="min-w-0 flex-1">
                  <span>
                    {SEND_LABELS[lv]}
                    {lv === "schema" && <span className="text-muted-foreground">{tr("ai.default")}</span>}
                    {disabled && <span className="ml-1 text-[11px] text-destructive">{tr("ai.notAvailableProductionConnections")}</span>}
                  </span>
                  <span className="block text-xs leading-relaxed text-muted-foreground">{HINTS[lv]}</span>
                </span>
              </label>
            );
          })}
        </div>
        {info.effective !== info.conn.send && (
          <p className="text-xs text-warning">{tr("ai.productionConnectionActuallySendsOnl", { SEND_LABELS: SEND_LABELS[info.effective] })}</p>
        )}
        <p className="text-xs text-muted-foreground">
          {tr("ai.sensitiveColumnsSameAIAgent")}</p>
      </section>
      <section className="flex flex-col gap-1">
        <div className="flex items-center gap-2.5">
          <Toggle checked={info.conn.localOnly} onChange={(v) => void save({ localOnly: v })} label={tr("ai.localLANModelsOnly")} id="ai-local-only" />
          <label htmlFor="ai-local-only">{tr("ai.localLANModelsOnly")}</label>
        </div>
        <p className="text-xs text-muted-foreground">
          {tr("ai.whenConnectionsRequestsGoOnly")}</p>
      </section>
      <div className="text-xs text-muted-foreground">
        {tr("ai.currentlySends")}{info.source ? (
          <span className="text-foreground">{SOURCE_LABELS[info.source]}</span>
        ) : (
          <span className="text-warning">{info.sourceError ?? tr("ai.notSet")}</span>
        )}
        <button
          className="ml-2 text-primary hover:underline"
          onClick={() => {
            useUi.getState().closeConnectionDialog();
            useUi.getState().openSettings("ai");
          }}
        >
          {tr("ai.aiSettings")}</button>
      </div>
      {error && <div className="text-xs text-destructive">{error}</div>}
    </div>
  );
}
