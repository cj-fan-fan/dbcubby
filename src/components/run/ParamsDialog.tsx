// The placeholder panel: one row per name (type + value), the statement for context.
// Tab moves between fields, ⌘↩ runs, Esc cancels. Loaded the first time a statement has
// placeholders.
import { Braces, Play } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { HOLD_DIALOG_MS, useClickHold } from "@/hooks/useClickHold";
import { registerModalRunHandler } from "@/lib/commands";
import { checkParam, PARAM_TYPES, type ParamType, type ParamValue } from "@/lib/sqlParams";
import { cn } from "@/lib/utils";
import { cmd } from "@/lib/keys";
import { type ParamRequest, useParamAsk } from "@/stores/paramAsk";
import { tr } from "@/i18n";

export default function ParamsDialog() {
  const current = useParamAsk((s) => s.current);
  if (!current) return null;
  return <Panel key={current.names.join("\u0000") + current.statements.join("\u0000")} req={current} />;
}

const MAX_PREVIEW = 600;

function Panel({ req }: { req: ParamRequest }) {
  const [values, setValues] = useState<Record<string, ParamValue>>(() =>
    Object.fromEntries(req.names.map((n) => [n, req.initial[n] ?? { type: "text" as ParamType, value: "" }])),
  );
  const [tried, setTried] = useState(false);
  // It can follow a question at once (save the unsaved changes?): a click on its way doesn't run.
  const runHold = useClickHold(req, HOLD_DIALOG_MS);
  const first = useRef<HTMLInputElement | HTMLSelectElement | null>(null);
  const errors = useMemo(() => Object.fromEntries(req.names.map((n) => [n, checkParam(values[n])])), [req.names, values]);
  const blocked = Object.values(errors).some(Boolean);

  const finish = (ok: boolean) => {
    if (ok && blocked) {
      setTried(true);
      return;
    }
    useParamAsk.setState({ current: null });
    req.resolve(ok ? values : null);
  };
  const finishRef = useRef(finish);
  finishRef.current = finish;

  // ⌘↩ from the native menu reaches the app, not this dialog's key handler.
  useEffect(() => registerModalRunHandler(() => finishRef.current(true)), []);
  useEffect(() => {
    requestAnimationFrame(() => {
      first.current?.focus();
      if (first.current instanceof HTMLInputElement) first.current.select();
    });
  }, []);

  const set = (name: string, p: Partial<ParamValue>) =>
    setValues((v) => {
      const next = { ...v[name], ...p };
      if (p.type === "bool" && !/^(true|false)$/i.test(next.value)) next.value = "true";
      return { ...v, [name]: next };
    });

  const preview = req.statements.join(";\n\n");
  return (
    <Dialog open onOpenChange={(o) => !o && finish(false)}>
      <DialogContent
        className="max-w-[560px]"
        onOpenAutoFocus={(e) => e.preventDefault()}
        onKeyDown={(e) => {
          if (e.key === "Enter" && cmd(e)) {
            e.preventDefault();
            e.stopPropagation();
            finish(true);
          }
        }}
      >
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Braces className="size-4 text-muted-foreground" />
            {tr("run.fillParameters")}</DialogTitle>
          <DialogDescription className="text-xs text-muted-foreground">
            {tr("run.parametersValuesSentBoundParameters", { namesCount: req.names.length })}</DialogDescription>
        </DialogHeader>
        <pre className="selectable mx-5 mb-3 max-h-28 overflow-auto rounded-md border border-border bg-muted px-2.5 py-2 font-mono text-[11.5px] leading-relaxed break-all whitespace-pre-wrap">
          {preview.length > MAX_PREVIEW ? `${preview.slice(0, MAX_PREVIEW)}…` : preview}
        </pre>
        <div className="mx-5 mb-4 flex max-h-[45vh] flex-col gap-1.5 overflow-y-auto">
          {req.names.map((name, i) => {
            const v = values[name];
            const err = tried || v.value !== "" ? errors[name] : null;
            return (
              <div key={name} className="grid grid-cols-[minmax(72px,auto)_96px_1fr] items-center gap-2">
                <label htmlFor={`param-${i}`} className="truncate font-mono text-xs" title={name}>
                  {name}
                </label>
                <select
                  value={v.type}
                  onChange={(e) => set(name, { type: e.target.value as ParamType })}
                  className="h-7 rounded-md border border-border bg-transparent px-1.5 text-xs text-foreground hover:bg-hover"
                  aria-label={tr("run.type", { name })}
                  tabIndex={-1}
                >
                  {PARAM_TYPES.map((t) => (
                    <option key={t.type} value={t.type}>
                      {t.label}
                    </option>
                  ))}
                </select>
                <div className="flex min-w-0 flex-col">
                  {v.type === "bool" ? (
                    <select
                      id={`param-${i}`}
                      ref={i === 0 ? (el) => void (first.current = el) : undefined}
                      value={v.value.toLowerCase()}
                      onChange={(e) => set(name, { value: e.target.value })}
                      className="h-7 rounded-md border border-border bg-transparent px-1.5 font-mono text-xs text-foreground"
                    >
                      <option value="true">true</option>
                      <option value="false">false</option>
                    </select>
                  ) : (
                    <input
                      id={`param-${i}`}
                      ref={i === 0 ? (el) => void (first.current = el) : undefined}
                      value={v.type === "null" ? "" : v.value}
                      disabled={v.type === "null"}
                      placeholder={v.type === "null" ? "NULL" : v.type === "datetime" ? "2026-12-11 10:30:00" : v.type === "number" ? "0" : ""}
                      spellCheck={false}
                      autoComplete="off"
                      autoCorrect="off"
                      autoCapitalize="off"
                      onChange={(e) => set(name, { value: e.target.value })}
                      className={cn(
                        "h-7 w-full min-w-0 rounded-md border border-border bg-transparent px-2 font-mono text-xs text-foreground outline-none placeholder:text-faint-foreground focus:border-ring disabled:opacity-60",
                        err && "border-destructive",
                      )}
                    />
                  )}
                  {err && <span className="mt-0.5 text-[11px] text-destructive">{err}</span>}
                </div>
              </div>
            );
          })}
        </div>
        <DialogFooter>
          <span className="mr-auto text-[11px] text-faint-foreground">{tr("run.tabMoveRunEscCancel")}</span>
          <Button variant="secondary" onClick={() => finish(false)}>
            {tr("tabs.cancel")}</Button>
          <Button onClick={() => finish(true)} hold={runHold} disabled={tried && blocked}>
            <Play className="fill-current" />
            {tr("common.run")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
