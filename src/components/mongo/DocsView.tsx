import { ChevronRight } from "lucide-react";
import { memo, useCallback, useMemo, useState } from "react";

import { ResultGrid } from "@/components/grid/ResultGrid";
import { cn, formatCount } from "@/lib/utils";
import {
  cellDetail,
  type DocGrid,
  docsToGrid,
  type JVal,
  keyText,
  parseJson,
  preview,
  special,
  typeLabel,
} from "@/lib/ejson";
import type { DocResult, SortSpec } from "@/lib/types";
import { tr } from "@/i18n";

export type DocsMode = "table" | "json";

export function ViewToggle({
  value,
  onChange,
}: {
  value: DocsMode;
  onChange: (v: DocsMode) => void;
}) {
  return (
    <div className="inline-flex h-6 shrink-0 rounded-md border border-input-border bg-muted p-0.5">
      {(
        [
          ["table", tr("explain.table")],
          ["json", "JSON"],
        ] as const
      ).map(([v, label]) => (
        <button
          key={v}
          onClick={() => onChange(v)}
          className={cn(
            "rounded-[4px] px-2 text-[11.5px] whitespace-nowrap text-muted-foreground",
            value === v &&
              "bg-input text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]",
          )}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

/** Documents as a grid: one column per top-level field. */
export function DocsTable({
  grid,
  rowOffset,
  sort,
  onSort,
  onSelectRow,
  onRowActivated,
}: {
  grid: DocGrid;
  rowOffset?: number;
  sort?: SortSpec | null;
  onSort?: (column: string) => void;
  onSelectRow?: (row: number | null) => void;
  onRowActivated?: (row: number) => void;
}) {
  const getDetail = useCallback(
    (row: number, col: number) =>
      cellDetail(grid.parsed[row], grid.plain ? null : (grid.result.columns[col]?.name ?? "")),
    [grid],
  );
  if (grid.result.rows.length === 0) {
    return (
      <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
        {tr("mongo.noDocuments")}</div>
    );
  }
  return (
    <ResultGrid
      result={grid.result}
      rowOffset={rowOffset}
      sort={sort}
      onSort={onSort}
      onSelectRow={onSelectRow}
      onRowActivated={onRowActivated}
      getDetail={getDetail}
    />
  );
}

/** Documents as collapsible trees, one card each. */
export type DocMark = "modified" | "added" | "deleted";

const MARK_STYLE: Record<
  DocMark,
  { card: string; label: string; badge: string }
> = {
  modified: {
    card: "border-warning/60",
    get label() { return tr("mongo.changed"); },
    badge: "bg-warning/15 text-warning",
  },
  added: {
    card: "border-success/60",
    get label() { return tr("mongo.new"); },
    badge: "bg-success/15 text-success",
  },
  deleted: {
    card: "border-destructive/50 opacity-60 [&_.doc-body]:line-through",
    get label() { return tr("users.deleted"); },
    badge: "bg-destructive/15 text-destructive",
  },
};

export function DocsJson({
  docs,
  rowOffset = 0,
  actions,
  marks,
}: {
  docs: JVal[];
  rowOffset?: number;
  /** Buttons shown on a card's header (edit / delete). */
  actions?: (index: number) => React.ReactNode;
  /** Pending edits of each card. */
  marks?: (index: number) => DocMark | null;
}) {
  if (docs.length === 0) {
    return (
      <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
        {tr("mongo.noDocuments")}</div>
    );
  }
  return (
    <div className="selectable h-full overflow-auto px-3 py-2">
      {docs.map((d, i) => {
        const mark = marks?.(i) ?? null;
        return (
          <div
            key={i}
            className={cn(
              "group mb-2 rounded-md border border-border bg-background [contain-intrinsic-size:auto_160px] [content-visibility:auto]",
              mark && MARK_STYLE[mark].card,
            )}
          >
            <div className="flex h-6 items-center gap-2 border-b border-border/70 px-2 text-[11px] text-faint-foreground">
              <span className="tabular-nums">#{rowOffset + i + 1}</span>
              <span className="min-w-0 truncate font-mono">{idLine(d)}</span>
              {mark && (
                <span
                  className={cn(
                    "shrink-0 rounded px-1 text-[10px] font-medium",
                    MARK_STYLE[mark].badge,
                  )}
                >
                  {MARK_STYLE[mark].label}
                </span>
              )}
              {actions && (
                <span className="ml-auto flex items-center gap-0.5 opacity-0 group-hover:opacity-100">
                  {actions(i)}
                </span>
              )}
            </div>
            <div className="doc-body py-1 font-mono text-[12px] leading-[19px]">
              {d.t === "obj" ? (
                d.entries.map(([k, v]) => (
                  <JsonNode key={k} name={k} value={v} depth={0} />
                ))
              ) : (
                <JsonNode value={d} depth={0} open />
              )}
            </div>
          </div>
        );
      })}
    </div>
  );
}

function idLine(d: JVal): string {
  if (d.t !== "obj") return typeLabel(d);
  const id = d.entries.find(([k]) => k === "_id")?.[1];
  return id ? `_id: ${preview(id, 80)}` : tr("mongo.fields", { entriesCount: d.entries.length });
}

/** One field / element. Nested documents and arrays start collapsed unless small. */
const JsonNode = memo(function JsonNode({
  name,
  value,
  depth,
  open: openProp,
}: {
  name?: string;
  value: JVal;
  depth: number;
  open?: boolean;
}) {
  const sp = special(value);
  const container = !sp && (value.t === "obj" || value.t === "arr");
  const size =
    value.t === "obj"
      ? value.entries.length
      : value.t === "arr"
        ? value.items.length
        : 0;
  const [open, setOpen] = useState(
    openProp ?? (container && size <= 4 && depth < 1),
  );
  const pad = { paddingLeft: 8 + depth * 16 };

  const head = (
    <div
      className={cn(
        "flex min-w-0 items-start gap-1 pr-2 hover:bg-hover",
        container && "cursor-default",
      )}
      style={pad}
      onClick={container ? () => setOpen(!open) : undefined}
      title={typeLabel(value)}
    >
      <span className="flex h-[19px] w-3 shrink-0 items-center justify-center text-faint-foreground">
        {container && (
          <ChevronRight
            className={cn(
              "size-3 transition-transform duration-100",
              open && "rotate-90",
            )}
          />
        )}
      </span>
      {name !== undefined && (
        <span className="shrink-0 text-foreground">
          {keyText(name)}
          <span className="text-faint-foreground">:</span>
        </span>
      )}
      {container ? (
        <span className="min-w-0 truncate text-muted-foreground">
          {value.t === "obj" ? "{" : "["}
          {!open && (
            <>
              {size > 0 && (
                <span className="text-faint-foreground">
                  {" "}
                  {preview(value, 90).slice(1, -1).trim()}{" "}
                </span>
              )}
              {value.t === "obj" ? "}" : "]"}
              <span className="ml-1.5 font-sans text-[10.5px] text-faint-foreground">
                {value.t === "obj"
                  ? tr("mongo.size", { size })
                  : tr("mongo.items", { size: formatCount(size) })}
              </span>
            </>
          )}
        </span>
      ) : (
        <Scalar value={value} />
      )}
    </div>
  );

  if (!container || !open) return head;
  const children =
    value.t === "obj"
      ? value.entries.map(([k, v]) => (
          <JsonNode key={k} name={k} value={v} depth={depth + 1} />
        ))
      : value.t === "arr"
        ? value.items
            .slice(0, 500)
            .map((v, i) => (
              <JsonNode key={i} name={String(i)} value={v} depth={depth + 1} />
            ))
        : null;
  return (
    <>
      {head}
      {children}
      {value.t === "arr" && value.items.length > 500 && (
        <div
          className="text-faint-foreground"
          style={{ paddingLeft: 8 + (depth + 1) * 16 + 16 }}
        >
          {tr("mongo.more", { moreCount: formatCount(value.items.length - 500) })}</div>
      )}
      <div
        className="text-muted-foreground"
        style={{ paddingLeft: 8 + depth * 16 + 16 }}
      >
        {value.t === "obj" ? "}" : "]"}
      </div>
    </>
  );
});

function Scalar({ value }: { value: JVal }) {
  const sp = special(value);
  if (sp) {
    return (
      <span className="min-w-0 break-all text-[var(--syn-type)]">
        {sp.shell}
      </span>
    );
  }
  switch (value.t) {
    case "str":
      return (
        <span className="min-w-0 break-all whitespace-pre-wrap text-[var(--syn-string)]">
          {JSON.stringify(value.v)}
        </span>
      );
    case "num":
      return <span className="text-[var(--syn-number)]">{value.raw}</span>;
    case "bool":
      return (
        <span className="text-[var(--syn-keyword)]">{String(value.v)}</span>
      );
    case "null":
      return <span className="text-[var(--syn-keyword)] italic">null</span>;
    default:
      return null;
  }
}

/** Result of a statement that is not a document list: a count, distinct values, a write. */
export function ValueResult({ result }: { result: DocResult }) {
  const parsed = useMemo(() => {
    const text = result.docs[0];
    if (text === undefined) return null;
    try {
      return parseJson(text);
    } catch {
      return { t: "str", v: text } as JVal;
    }
  }, [result]);

  if (result.kind === "message" || !parsed) {
    return (
      <div className="flex h-full items-center justify-center text-[13px] text-foreground">
        {result.message ?? tr("layout.succeeded")}
      </div>
    );
  }
  const scalar = parsed.t !== "obj" && parsed.t !== "arr";
  if (scalar || special(parsed)) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-1">
        <div className="selectable font-mono text-2xl text-foreground tabular-nums">
          {parsed.t === "num"
            ? formatCount(Number(parsed.raw))
            : (special(parsed)?.shell ?? preview(parsed))}
        </div>
        {result.message && (
          <div className="text-xs text-muted-foreground">{result.message}</div>
        )}
      </div>
    );
  }
  return (
    <div className="flex h-full min-h-0 flex-col">
      {result.message && (
        <div className="shrink-0 border-b border-border px-3 py-1.5 text-[12.5px] text-foreground">
          {result.message}
        </div>
      )}
      <div className="min-h-0 flex-1">
        {parsed.t === "arr" &&
        parsed.items.every((x) => x.t === "obj" && !special(x)) &&
        parsed.items.length > 0 ? (
          <DocsJson docs={parsed.items} />
        ) : (
          <DocsJson docs={[parsed]} />
        )}
      </div>
    </div>
  );
}

/** Grid model for a list of documents, memoised on the docs array. */
export function useDocGrid(
  docs: string[],
  elapsedMs = 0,
  hasMore = false,
): DocGrid {
  return useMemo(
    () => docsToGrid(docs, elapsedMs, hasMore),
    [docs, elapsedMs, hasMore],
  );
}
