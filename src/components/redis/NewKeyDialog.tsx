import { AlertTriangle, Loader2 } from "lucide-react";
import { useState } from "react";

import { Button } from "@/components/ui/button";
import { confirmProdWrite } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { api, toDbError } from "@/lib/api";
import { typeInfo } from "@/lib/redis";
import type { NewValue } from "@/lib/types";
import { cn } from "@/lib/utils";
import { schemasKey, useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { type EditorValue, fromEditor, ValueEditor } from "./ValueEditor";
import { type Place, seenOf } from "@/lib/place";
import { tr } from "@/i18n";

const TYPES = ["string", "hash", "list", "set", "zset", "stream"] as const;
type KeyType = (typeof TYPES)[number];

/** Creates a key with its first value (a key cannot exist empty). */
export function NewKeyDialog() {
  const target = useUi((s) => s.newKey);
  const close = () => useUi.getState().setNewKey(null);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target && <Body key={`${target.connId}/${target.db}`} connId={target.connId} db={target.db} from={target.from} onClose={close} />}
    </Dialog>
  );
}

function Body({ connId, db, from, onClose }: { connId: string; db: number; from?: Place | null; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === connId));
  const sep = cfg?.keySeparator || ":";
  const [key, setKey] = useState("");
  const [type, setType] = useState<KeyType>("string");
  const [field, setField] = useState("");
  const [value, setValue] = useState<EditorValue>({ mode: "text", text: "" });
  const [score, setScore] = useState("0");
  const [ttl, setTtl] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const needsField = type === "hash" || type === "stream";

  const create = async () => {
    setError(null);
    if (!key) return setError(tr("redis.enterKeyName"));
    if (needsField && !field) return setError(type === "hash" ? tr("redis.enterFieldName") : tr("redis.enterMessagesFieldName"));
    if (type === "zset" && !/^\s*[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?\s*$/.test(score)) return setError(tr("redis.scoreMustNumber"));
    if (ttl && !(/^\d+$/.test(ttl) && Number(ttl) > 0)) return setError(tr("redis.ttlMustPositiveWholeNumber"));
    let v: NewValue;
    try {
      const bytes = fromEditor(value);
      v =
        type === "string"
          ? { type, value: bytes }
          : type === "hash" || type === "stream"
            ? { type, field, value: bytes }
            : type === "list"
              ? { type, value: bytes }
              : type === "set"
                ? { type, member: bytes }
                : { type, member: bytes, score: score.trim() };
    } catch (e) {
      return setError((e as Error).message);
    }
    if (!(await confirmProdWrite(cfg?.environment === "prod", tr("redis.createKey"), key))) return;
    setSaving(true);
    let sid: string | null = null;
    try {
      const seen = seenOf(from);
      sid = await api.openSession(connId, null, false, seen);
      await api.redisWrite(sid, seen, db, { op: "create", key, value: v, ttl: ttl ? Number(ttl) : null });
    } catch (e) {
      setError(toDbError(e).message);
      setSaving(false);
      return;
    } finally {
      if (sid) void api.closeSession(sid).catch(() => {});
    }
    const c = useConnections.getState();
    void c.refreshRedisCounts(connId);
    if (c.redisKeys[schemasKey(connId, `db${db}`)]) void c.scanKeys(connId, `db${db}`);
    onClose();
    useTabs.getState().openRedisKey(connId, db, key);
  };

  return (
    <DialogContent className="max-w-[560px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{tr("redis.newKeyDb", { db })}</DialogTitle>
        <DialogDescription>{tr("redis.redisHasNoEmptyKeys")}</DialogDescription>
      </DialogHeader>
      <form
        className="grid grid-cols-[72px_1fr] items-center gap-x-3 gap-y-2.5 px-5 pb-4"
        onSubmit={(e) => {
          e.preventDefault();
          void create();
        }}
      >
        <Label className="text-right">key</Label>
        <Input
          autoFocus
          value={key}
          placeholder={`app${sep}user${sep}1001`}
          className="font-mono text-xs"
          onChange={(e) => setKey(e.target.value)}
        />
        <Label className="text-right">{tr("common.type")}</Label>
        <div className="flex flex-wrap gap-1">
          {TYPES.map((t) => {
            const info = typeInfo(t);
            return (
              <button
                key={t}
                type="button"
                onClick={() => setType(t)}
                className={cn(
                  "rounded-md border px-2 py-0.5 text-[11px] font-semibold tracking-wide",
                  type === t ? "border-transparent" : "border-border text-muted-foreground hover:bg-hover",
                )}
                style={type === t ? { color: info.color, background: `${info.color}22` } : undefined}
              >
                {info.label}
              </button>
            );
          })}
        </div>
        {needsField && (
          <>
            <Label className="text-right">{tr("transfer.field")}</Label>
            <Input value={field} className="font-mono text-xs" onChange={(e) => setField(e.target.value)} />
          </>
        )}
        <Label className="self-start pt-1 text-right">{type === "set" || type === "zset" ? tr("redis.member") : tr("design.value")}</Label>
        <ValueEditor value={value} onChange={setValue} className="h-36" compactMode />
        {type === "zset" && (
          <>
            <Label className="text-right">{tr("redis.score")}</Label>
            <Input value={score} className="w-32 font-mono text-xs" onChange={(e) => setScore(e.target.value)} />
          </>
        )}
        <Label className="text-right">TTL</Label>
        <div className="flex items-center gap-2">
          <Input
            value={ttl}
            inputMode="numeric"
            placeholder={tr("redis.never")}
            className="w-32"
            onChange={(e) => setTtl(e.target.value.replace(/\D/g, ""))}
          />
          <span className="text-xs text-muted-foreground">{tr("redis.secondsEmptyMeansNoExpiry")}</span>
        </div>
        <button type="submit" hidden />
      </form>
      {error && (
        <div className="px-5 pb-3">
          <div className="flex items-start gap-1.5 rounded-md bg-destructive/10 px-2.5 py-1.5 text-xs text-destructive">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            {error}
          </div>
        </div>
      )}
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={() => void create()} disabled={saving}>
          {saving && <Loader2 className="animate-spin" />}
          {tr("users.create")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}
