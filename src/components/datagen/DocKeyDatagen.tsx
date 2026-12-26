// 生成测试数据 for a MongoDB collection (a JSON template, inferred from sampled documents or
// written by hand) and for a Redis database (key pattern, type, elements, TTL).
import { seenOf } from "@/lib/place";
import { Eye, Loader2, Sparkles, Wand2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { Hint, Row, Segmented, Toggle } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api } from "@/lib/api";
import {
  datagenApi,
  datagenBlocked,
  formatRows,
  type KeyType,
  keyPatternProblem,
  type Locale,
  MAX_ROWS,
  mongoTemplateHint,
  mongoPlace,
  type MongoRequest,
  parseCount,
  parseSeed,
  PLACEHOLDER_HELP,
  randomSeed,
  REDIS_KEY_TYPES,
  redisPlace,
  type RedisRequest,
  redisValueDefault,
} from "@/lib/datagen";
import type { DbError } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { type DatagenTarget, useTransfers } from "@/stores/transfers";

import { LocalePicker, numClass, ProdBanner, refreshAfter, SeedField } from "./shared";
import { tr } from "@/i18n";

function PreviewList({ items, error }: { items: string[] | null; error: DbError | null }) {
  if (error)
    return (
      <div className="selectable rounded-md border border-border p-2 text-xs text-destructive">
        {error.message}
        {error.hint && <div className="text-muted-foreground">{error.hint}</div>}
      </div>
    );
  if (!items) return null;
  return (
    <div className="selectable h-[190px] shrink-0 overflow-auto rounded-md border border-border bg-input p-2 font-mono text-[11.5px] leading-snug">
      <div className="mb-1 font-sans text-[11px] text-muted-foreground">{tr("datagen.firstGeneratedOrderNothingWritten", { itemsCount: items.length })}</div>
      {items.map((t, i) => (
        <div key={i} className="border-b border-border/50 py-0.5 break-all whitespace-pre-wrap last:border-b-0">
          {t}
        </div>
      ))}
    </div>
  );
}

function PlaceholderChips({ onPick, redis }: { onPick: (t: string) => void; redis?: boolean }) {
  return (
    <div className="flex flex-wrap gap-1">
      {PLACEHOLDER_HELP.filter((p) => !redis || p.text !== "{{objectId}}").map((p) => (
        <button
          key={p.text}
          type="button"
          title={tr("datagen.insert", { text: p.text })}
          onClick={() => onPick(p.text)}
          className="rounded border border-border px-1.5 py-px font-mono text-[11px] text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          {p.label}
        </button>
      ))}
    </div>
  );
}

// ---- MongoDB -----------------------------------------------------------------------------------

type MongoTarget = Extract<DatagenTarget, { kind: "mongo" }>;

interface MongoSaved {
  template: string;
  count: number;
  locale: Locale;
  batchSize: number;
  rollback: boolean;
}

export function MongoDatagen({ target, onClose }: { target: MongoTarget; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === target.connId));
  const blocked = datagenBlocked(cfg);
  const [collections, setCollections] = useState<string[]>([]);
  const [collection, setCollection] = useState(target.collection ?? "");
  const [template, setTemplate] = useState("");
  const [count, setCount] = useState("1000");
  const [locale, setLocale] = useState<Locale>("zh");
  const [seed, setSeed] = useState(() => String(randomSeed()));
  const [batchSize, setBatchSize] = useState(1000);
  const [rollback, setRollback] = useState(true);
  const [inferring, setInferring] = useState(false);
  const [inferNote, setInferNote] = useState<string | null>(null);
  const [preview, setPreview] = useState<string[] | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [busy, setBusy] = useState(false);
  const area = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    if (blocked) return;
    api.listTables(target.connId, target.database, null).then(
      (l) => setCollections(l.filter((t) => t.kind === "collection").map((t) => t.name)),
      () => {},
    );
  }, [target, blocked]);

  const infer = async (name: string, l: Locale) => {
    if (!name) return;
    setInferring(true);
    setError(null);
    try {
      const r = await datagenApi.mongoInfer(target.connId, target.database, name, l);
      setTemplate(r.template);
      setInferNote(r.sampled > 0 ? tr("datagen.templateInferredSampledDocumentsEdit", { sampled: r.sampled }) : tr("datagen.collectionEmptyExampleTemplateEdit"));
      setPreview(null);
    } catch (e) {
      setError(e as DbError);
    } finally {
      setInferring(false);
    }
  };

  // The remembered template of the collection, else one inferred from its documents.
  useEffect(() => {
    if (blocked || !collection) return;
    let live = true;
    datagenApi.prefsGet<MongoSaved>(target.connId, mongoPlace(target.database, collection)).then(
      (s) => {
        if (!live) return;
        if (s?.template) {
          setTemplate(s.template);
          setCount(String(s.count));
          setLocale(s.locale);
          setBatchSize(s.batchSize);
          setRollback(s.rollback);
          setInferNote(tr("datagen.lastUsedTemplate"));
        } else void infer(collection, locale);
      },
      () => live && void infer(collection, locale),
    );
    return () => {
      live = false;
    };
  }, [collection, blocked]);

  const n = parseCount(count) ?? 0;
  const seedValue = parseSeed(seed);
  const request = (): MongoRequest => ({
    database: target.database,
    collection: collection.trim(),
    template,
    count: n,
    locale,
    seed: seedValue,
    batchSize,
    rollback,
  });
  const remember = () =>
    void datagenApi
      .prefsSave(target.connId, mongoPlace(target.database, collection.trim()), { template, count: n, locale, batchSize, rollback } satisfies MongoSaved)
      .catch(() => {});

  const runPreview = async () => {
    setBusy(true);
    setError(null);
    try {
      setPreview(await datagenApi.mongoPreview(target.connId, request()));
      remember();
    } catch (e) {
      setPreview(null);
      setError(e as DbError);
    } finally {
      setBusy(false);
    }
  };

  const start = async () => {
    const req = request();
    const ok = await confirmAction({
      title: tr("datagen.generateTestData"),
      message: tr("datagen.insertDocumentsInto", { database: target.database, collection: req.collection, count: formatRows(req.count), failureNote: rollback ? tr("datagen.failureStopDocumentsInsertedTime") : tr("datagen.failureStopDocumentsAlreadyInserted") }),
      detail: tr("datagen.seed", { seed }),
      confirmLabel: tr("datagen.startGenerating"),
    });
    if (!ok) return;
    remember();
    void useTransfers.getState().start(
      {
        kind: "datagen",
        title: tr("datagen.generateTest", { collection: req.collection }),
        connId: target.connId,
        path: "",
        unit: tr("datagen.documents"),
        cancelNote: rollback ? tr("datagen.documentsInsertedTimeWereDeleted") : tr("datagen.docsKeptNote", { rows: "{rows}" }),
      },
      () => datagenApi.mongoStart(target.connId, seenOf(target.from), req),
      () => refreshAfter(target.connId, target.database, null, [req.collection], true),
    );
    onClose();
  };

  const insert = (text: string) => {
    const el = area.current;
    if (!el) return setTemplate((t) => t + text);
    const { selectionStart: a, selectionEnd: b } = el;
    const quoted = /"$/.test(template.slice(0, a)) ? text : `"${text}"`;
    setTemplate(template.slice(0, a) + quoted + template.slice(b));
    requestAnimationFrame(() => {
      el.focus();
      el.selectionStart = el.selectionEnd = a + quoted.length;
    });
  };

  return (
    <DialogContent
      className={cn("flex max-w-[820px] flex-col", !blocked && "h-[min(760px,92vh)]")}
      onOpenAutoFocus={(e) => e.preventDefault()}
    >
      <DialogHeader>
        <DialogTitle>{tr("datagen.generateTestData")}</DialogTitle>
        <DialogDescription>
          {tr("datagen.generatesDocumentsJSONTemplateNested", { name: cfg?.name, database: target.database })}</DialogDescription>
      </DialogHeader>
      {blocked && <ProdBanner reason={blocked} />}
      {!blocked && (
        <div className="flex min-h-0 flex-1 flex-col gap-2.5 px-5 pb-3 text-[13px]">
          <div className="flex items-center gap-2 text-xs">
            {tr("explain.collection")}<Input
              list="datagen-collections"
              value={collection}
              onChange={(e) => setCollection(e.target.value)}
              className="h-6 w-56 font-mono text-xs"
              aria-label={tr("explain.collection")}
              placeholder={tr("datagen.existingNewCollectionName")}
            />
            <datalist id="datagen-collections">
              {collections.map((c) => (
                <option key={c} value={c} />
              ))}
            </datalist>
            <Button size="sm" variant="secondary" disabled={!collection.trim() || inferring} onClick={() => void infer(collection.trim(), locale)}>
              {inferring ? <Loader2 className="animate-spin" /> : <Wand2 />}
              {tr("datagen.inferExistingDocuments")}</Button>
            {inferNote && <span className="truncate text-muted-foreground">{inferNote}</span>}
          </div>
          <textarea
            ref={area}
            value={template}
            onChange={(e) => (setTemplate(e.target.value), setPreview(null))}
            spellCheck={false}
            aria-label={tr("datagen.documentTemplate")}
            className="selectable min-h-[160px] flex-1 resize-none rounded-md border border-input-border bg-input p-2 font-mono text-[12px] leading-snug outline-none focus-visible:ring-2 focus-visible:ring-ring/40"
          />
          <PlaceholderChips onPick={insert} />
          <Hint>{mongoTemplateHint()}</Hint>
          <div className="flex flex-wrap items-center gap-x-4 gap-y-2 text-xs">
            <label className="flex items-center gap-1.5">
              {tr("status.documents")}<Input value={count} onChange={(e) => setCount(e.target.value)} className={cn(numClass, "w-24", parseCount(count) === null && "border-destructive")} aria-label={tr("status.documents")} />
            </label>
            <label className="flex items-center gap-1.5">
              {tr("datagen.language")}<LocalePicker value={locale} onChange={(l) => (setLocale(l), setPreview(null))} />
            </label>
            <label className="flex items-center gap-1.5">
              {tr("datagen.seedLabel")}<SeedField value={seed} onChange={(s) => (setSeed(s), setPreview(null))} />
            </label>
            <label className="flex items-center gap-1.5">
              {tr("datagen.perBatch")}<Input
                value={batchSize}
                onChange={(e) => setBatchSize(Math.max(1, Math.min(100_000, Number(e.target.value.replace(/\D/g, "")) || 1)))}
                className={cn(numClass, "w-16")}
                aria-label={tr("datagen.documentsPerBatch")}
              />
            </label>
            <label className="flex items-center gap-1.5" title={tr("datagen.documentsInsertedTimeDeletedExactly")}>
              <Toggle checked={rollback} onChange={setRollback} />
              {tr("datagen.deleteWhatWasInsertedFailure")}</label>
          </div>
          {n > MAX_ROWS && <Hint tone="danger">{tr("datagen.up10MillionDocumentsTime")}</Hint>}
          <PreviewList items={preview} error={error} />
        </div>
      )}
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button variant="secondary" disabled={!!blocked || busy || !collection.trim() || !template.trim() || seedValue === null} onClick={() => void runPreview()}>
          {busy ? <Loader2 className="animate-spin" /> : <Eye />}
          {tr("transfer.preview")}</Button>
        <Button
          disabled={!!blocked || !collection.trim() || !template.trim() || n === 0 || n > MAX_ROWS || seedValue === null}
          onClick={() => void start()}
        >
          <Sparkles />
          {tr("datagen.generate")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}

// ---- Redis -------------------------------------------------------------------------------------

type RedisTarget = Extract<DatagenTarget, { kind: "redis" }>;

type RedisSaved = Omit<RedisRequest, "db" | "seed">;

const REDIS_DEFAULTS: RedisSaved = {
  keyType: "hash",
  pattern: "test:user:{seq}",
  count: 1000,
  start: 1,
  membersMin: 3,
  membersMax: 10,
  ttlMin: 0,
  ttlMax: 0,
  value: redisValueDefault("hash"),
  locale: "zh",
  replace: false,
  batchSize: 1000,
};

export function RedisDatagen({ target, onClose }: { target: RedisTarget; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === target.connId));
  const blocked = datagenBlocked(cfg);
  const cluster = cfg?.redis?.mode === "cluster";
  const [s, setS] = useState<RedisSaved>(REDIS_DEFAULTS);
  const [countText, setCountText] = useState(String(REDIS_DEFAULTS.count));
  const [ttlOn, setTtlOn] = useState(false);
  const [seed, setSeed] = useState(() => String(randomSeed()));
  const [preview, setPreview] = useState<string[] | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (blocked) return;
    datagenApi.prefsGet<RedisSaved>(target.connId, redisPlace(target.db)).then(
      (saved) => {
        if (!saved) return;
        setS({ ...REDIS_DEFAULTS, ...saved });
        setCountText(String(saved.count));
        setTtlOn(saved.ttlMax > 0);
      },
      () => {},
    );
  }, [target, blocked]);

  const set = (p: Partial<RedisSaved>) => {
    setS((cur) => ({ ...cur, ...p }));
    setPreview(null);
  };
  const count = parseCount(countText) ?? 0;
  const seedValue = parseSeed(seed);
  // A hash whose value template is an object gets the object's fields: no count to choose.
  const objectHash = s.keyType === "hash" && s.value.trim().startsWith("{");
  const collectionType = s.keyType !== "string" && !objectHash;
  const problem =
    keyPatternProblem(s.pattern, count) ??
    (collectionType && s.membersMin > s.membersMax ? tr("datagen.elementCountMinGreaterThan") : null) ??
    (ttlOn && (s.ttlMax <= 0 || s.ttlMin > s.ttlMax) ? tr("datagen.ttlRangeWrong") : null);
  const request = (): RedisRequest => ({
    ...s,
    count,
    ttlMin: ttlOn ? s.ttlMin : 0,
    ttlMax: ttlOn ? s.ttlMax : 0,
    db: target.db,
    seed: seedValue,
  });
  const remember = () => void datagenApi.prefsSave(target.connId, redisPlace(target.db), { ...request(), db: undefined, seed: undefined }).catch(() => {});

  const runPreview = async () => {
    setBusy(true);
    setError(null);
    try {
      setPreview(await datagenApi.redisPreview(target.connId, request()));
      remember();
    } catch (e) {
      setPreview(null);
      setError(e as DbError);
    } finally {
      setBusy(false);
    }
  };

  const start = async () => {
    const req = request();
    const ok = await confirmAction({
      title: tr("datagen.generateTestData"),
      message: tr("datagen.writeKeys", { cluster: cluster ? tr("datagen.cluster") : `db${target.db}`, count: formatRows(req.count), keyType: req.keyType, pattern: req.pattern, overwriteNote: req.replace ? tr("datagen.existingKeysSameNameOverwritten") : tr("datagen.existingKeysSameNameSkipped") }),
      detail: tr("datagen.seed", { seed }),
      confirmLabel: tr("datagen.startGenerating"),
      tone: req.replace ? "danger" : undefined,
    });
    if (!ok) return;
    remember();
    void useTransfers.getState().start(
      {
        kind: "datagen",
        title: tr("datagen.generateTestDataPattern", { pattern: req.pattern }),
        connId: target.connId,
        path: "",
        keys: true,
        cancelNote: tr("datagen.keysKeptNote", { rows: "{rows}" }),
      },
      () => datagenApi.redisStart(target.connId, seenOf(target.from), req),
      () => void useConnections.getState().refresh(target.connId, `db${target.db}`),
    );
    onClose();
  };

  return (
    <DialogContent className="flex max-h-[92vh] max-w-[720px] flex-col" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{tr("datagen.generateTestData")}</DialogTitle>
        <DialogDescription>
          {cfg?.name} · {cluster ? tr("datagen.clusterSpreadAcrossPrimariesSlot") : `db${target.db}`}
        </DialogDescription>
      </DialogHeader>
      {blocked && <ProdBanner reason={blocked} />}
      {!blocked && (
        <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-auto px-5 pb-3 text-[13px]">
          <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-2.5">
            <Row label={tr("common.type")}>
              <Segmented
                small
                value={s.keyType}
                onChange={(keyType: KeyType) => set({ keyType, value: s.value === redisValueDefault(s.keyType) ? redisValueDefault(keyType) : s.value })}
                options={REDIS_KEY_TYPES}
              />
            </Row>
            <Row label={tr("schedule.keyPattern")}>
              <div className="flex items-center gap-2">
                <Input value={s.pattern} onChange={(e) => set({ pattern: e.target.value })} className="h-6 w-64 font-mono text-xs" aria-label={tr("schedule.keyPattern")} />
                <span className="text-xs text-muted-foreground">{tr("datagen.patternPlaceholders", { seq: "{seq}", uuid: "{uuid}", rand: "{rand}" })}</span>
              </div>
            </Row>
            <Row label={tr("datagen.count")}>
              <div className="flex items-center gap-2 text-xs text-muted-foreground">
                <Input value={countText} onChange={(e) => (setCountText(e.target.value), setPreview(null))} className={cn(numClass, "w-24", parseCount(countText) === null && "border-destructive")} aria-label={tr("datagen.keyCount")} />
                {tr("datagen.keysSequence")}<Input value={s.start} onChange={(e) => set({ start: Number(e.target.value.replace(/\D/g, "")) || 0 })} className={cn(numClass, "w-20")} aria-label={tr("datagen.sequenceStart")} />
                {tr("datagen.onward")}</div>
            </Row>
            {collectionType && (
              <Row label={tr("datagen.eachKey")}>
                <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
                  <Input value={s.membersMin} onChange={(e) => set({ membersMin: Number(e.target.value.replace(/\D/g, "")) || 1 })} className={cn(numClass, "w-14")} aria-label={tr("datagen.minElements")} />~
                  <Input value={s.membersMax} onChange={(e) => set({ membersMax: Number(e.target.value.replace(/\D/g, "")) || 1 })} className={cn(numClass, "w-14")} aria-label={tr("datagen.maxElements")} />
                  {s.keyType === "hash" ? tr("datagen.fieldsField1ValuesTemplate") : s.keyType === "stream" ? tr("redis.messages") : tr("redis.elements")}
                </div>
              </Row>
            )}
            <Row label="TTL">
              <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
                <Toggle checked={ttlOn} onChange={(v) => (setTtlOn(v), v && s.ttlMax === 0 && set({ ttlMin: 3600, ttlMax: 86400 }))} />
                {ttlOn ? (
                  <>
                    <Input value={s.ttlMin} onChange={(e) => set({ ttlMin: Number(e.target.value.replace(/\D/g, "")) || 0 })} className={cn(numClass, "w-20")} aria-label={tr("datagen.shortestTTL")} />~
                    <Input value={s.ttlMax} onChange={(e) => set({ ttlMax: Number(e.target.value.replace(/\D/g, "")) || 0 })} className={cn(numClass, "w-20")} aria-label={tr("datagen.longestTTL")} />{tr("datagen.secondsRandom")}</>
                ) : (
                  tr("datagen.noExpiry")
                )}
              </div>
            </Row>
            <Row label={tr("mongo.valueColumn")} top>
              <div className="flex flex-col gap-1">
                <Input value={s.value} onChange={(e) => set({ value: e.target.value })} className="h-6 font-mono text-xs" aria-label={tr("datagen.valueTemplate")} />
                <PlaceholderChips redis onPick={(t) => set({ value: s.value + t })} />
                <span className="text-[11.5px] text-muted-foreground">
                  {tr("datagen.placeholdersMongoDBTemplateHashStrea", { zsetNote: s.keyType === "zset" && tr("datagen.scoresRandom") })}
                </span>
              </div>
            </Row>
            <Row label={tr("design.options")}>
              <div className="flex flex-wrap items-center gap-x-4 gap-y-2 text-xs">
                <label className="flex items-center gap-1.5">
                  {tr("datagen.language")}<LocalePicker value={s.locale} onChange={(locale) => set({ locale })} />
                </label>
                <label className="flex items-center gap-1.5">
                  {tr("datagen.seedLabel")}<SeedField value={seed} onChange={(v) => (setSeed(v), setPreview(null))} />
                </label>
                <label className="flex items-center gap-1.5">
                  <Toggle checked={s.replace} onChange={(replace) => set({ replace })} />
                  {tr("datagen.overwriteExistingKeysSameName")}</label>
              </div>
            </Row>
          </div>
          {problem && <Hint tone="danger">{problem}</Hint>}
          {count > MAX_ROWS && <Hint tone="danger">{tr("datagen.up10MillionKeysTime")}</Hint>}
          <PreviewList items={preview} error={error} />
        </div>
      )}
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button variant="secondary" disabled={!!blocked || busy || !!problem || seedValue === null} onClick={() => void runPreview()}>
          {busy ? <Loader2 className="animate-spin" /> : <Eye />}
          {tr("transfer.preview")}</Button>
        <Button disabled={!!blocked || !!problem || count === 0 || count > MAX_ROWS || seedValue === null} onClick={() => void start()}>
          <Sparkles />
          {tr("datagen.generate")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}

