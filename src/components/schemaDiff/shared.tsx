// Parts shared by the structure and data comparison tabs: the source / target picker and
// the one-line banners.
import { X } from "lucide-react";
import { useEffect, useState, type ReactNode } from "react";

import { api } from "@/lib/api";
import { isDesignable } from "@/lib/designable";
import type { Side } from "@/lib/schemaDiff";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { tr } from "@/i18n";

export const selectClass =
  "h-7 min-w-0 rounded-md border border-input-border bg-input px-1.5 text-[12.5px] text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring/40 disabled:opacity-50";

export function SidePicker({
  label,
  value,
  onChange,
  extra,
  onExtra,
}: {
  label: string;
  value: Side | null;
  onChange: (s: Side | null) => void;
  /** More choices at the end of the connection list (structure comparison: a snapshot, a file). */
  extra?: { value: string; label: string }[];
  onExtra?: (value: string) => void;
}) {
  const configs = useConnections((s) => s.configs);
  const usable = configs.filter((c) => isDesignable(c.kind));
  const cfg = usable.find((c) => c.id === value?.connId);
  const [dbs, setDbs] = useState<string[]>([]);
  const [schemas, setSchemas] = useState<string[]>([]);
  const [loading, setLoading] = useState(false);

  const connId = value?.connId ?? null;
  useEffect(() => {
    if (!connId) {
      setDbs([]);
      return;
    }
    let cancelled = false;
    setLoading(true);
    void (async () => {
      const ok = await useConnections.getState().connect(connId);
      const list = ok ? await api.listDatabases(connId).catch(() => []) : [];
      if (!cancelled) {
        setDbs(list);
        setLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [connId]);

  const pg = cfg?.kind === "postgres";
  const database = value?.database ?? "";
  useEffect(() => {
    if (!connId || !pg || !database) {
      setSchemas([]);
      return;
    }
    let cancelled = false;
    void api
      .listSchemas(connId, database)
      .then((s) => !cancelled && setSchemas(s))
      .catch(() => !cancelled && setSchemas([]));
    return () => {
      cancelled = true;
    };
  }, [connId, database, pg]);

  const pickConn = (id: string) => {
    if (extra?.some((x) => x.value === id)) return onExtra?.(id);
    const c = usable.find((x) => x.id === id);
    if (!c) return onChange(null);
    const db = c.kind === "sqlite" ? "main" : (c.database ?? "");
    onChange({ connId: c.id, database: db, schema: c.kind === "postgres" ? "public" : null });
  };

  const dbOptions = database && !dbs.includes(database) ? [database, ...dbs] : dbs;
  const schemaOptions = value?.schema && !schemas.includes(value.schema) ? [value.schema, ...schemas] : schemas;
  return (
    <div className="flex min-w-0 items-center gap-1.5">
      {label && <span className="shrink-0 text-xs font-medium text-muted-foreground">{label}</span>}
      <select className={cn(selectClass, cfg?.kind === "sqlite" ? "w-[200px]" : "w-[128px]")} value={connId ?? ""} onChange={(e) => pickConn(e.target.value)} aria-label={tr("schemaDiff.connection", { label })} title={cfg?.name ?? tr("schemaDiff.chooseConnection")}>
        <option value="">{tr("schemaDiff.chooseConnection")}</option>
        {usable.map((c) => (
          <option key={c.id} value={c.id}>
            {c.name}
            {c.environment === "prod" ? tr("schemaDiff.production") : ""}
          </option>
        ))}
        {extra && extra.length > 0 && (
          <optgroup label={tr("transfer.other")}>
            {extra.map((x) => (
              <option key={x.value} value={x.value}>
                {x.label}
              </option>
            ))}
          </optgroup>
        )}
      </select>
      {cfg && cfg.kind !== "sqlite" && (
        <select
          className={cn(selectClass, pg ? "w-[104px]" : "w-[160px]")}
          value={database}
          disabled={loading}
          onChange={(e) => onChange({ ...value!, database: e.target.value, schema: pg ? "public" : null })}
          aria-label={tr("schemaDiff.database", { label })}
        >
          <option value="">{loading ? tr("grid.reading") : tr("schemaDiff.databaseMenu")}</option>
          {dbOptions.map((d) => (
            <option key={d} value={d}>
              {d}
            </option>
          ))}
        </select>
      )}
      {pg && (
        <select
          className={cn(selectClass, "w-[112px]")}
          value={value?.schema ?? "public"}
          onChange={(e) => onChange({ ...value!, schema: e.target.value })}
          aria-label={`${label} schema`}
        >
          {schemaOptions.map((s) => (
            <option key={s} value={s}>
              {s}
            </option>
          ))}
        </select>
      )}
      {cfg?.environment === "prod" && <span className="rounded bg-prod px-1.5 py-px text-[10.5px] font-semibold text-white">{tr("schemaDiff.productionLabel")}</span>}
    </div>
  );
}

export function Banner({ tone, children, onClose, tall }: { tone: "error" | "warning" | "muted" | "success"; children: ReactNode; onClose?: () => void; /** The first line has a button in it: × is in its middle. */ tall?: boolean }) {
  return (
    <div
      className={cn(
        "selectable flex shrink-0 items-start gap-2 border-b border-border px-3 py-1.5 text-[12.5px]",
        tone === "error" && "bg-destructive/10 text-destructive",
        tone === "warning" && "bg-warning/10 text-warning",
        tone === "muted" && "text-muted-foreground",
        tone === "success" && "bg-success/10 text-success",
      )}
    >
      <div className="min-w-0 flex-1">{children}</div>
      {onClose && (
        <button className={cn("flex shrink-0 items-center opacity-70 hover:opacity-100", tall ? "h-6" : "h-[1lh]")} onClick={onClose} aria-label={tr("common.close")}>
          <X className="size-3.5" />
        </button>
      )}
    </div>
  );
}
