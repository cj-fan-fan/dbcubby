// Over-the-cell editor of a document field: the value as text plus its BSON type, chosen
// explicitly (typing digits into a string field keeps a string). Nested documents, arrays
// and the rarer types go to the JSON editor instead.
import type { ProvideEditorComponent } from "@glideapps/glide-data-grid";
import { Braces, ChevronDown } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { EDITOR_ATTR } from "@/components/grid/cellEditors";
import { runCommand } from "@/lib/commands";
import { type BsonType, bsonType, editText, isUnset, parseTyped, SCALAR_TYPES, UNSET } from "@/lib/docEdit";
import { cn } from "@/lib/utils";
import { altCmd, cmd } from "@/lib/keys";

import { type DocCell, type DocCellInfo, useDocGridApi } from "./DocEditGrid";
import { tr } from "@/i18n";

export const needsJson = (t: BsonType) => t === "object" || t === "array" || t === "other";

type Move = readonly [-1 | 0 | 1, -1 | 0 | 1];

/** The type a cell starts with: its value's, or String for a missing field / null. */
function startType(info: DocCellInfo): BsonType {
  const v = info.value;
  if (!v || isUnset(v) || v.t === "null") return "string";
  return bsonType(v);
}

export const CellEditor: ProvideEditorComponent<DocCell> = (props) => {
  const api = useDocGridApi();
  const info = props.value.loc && api ? api.info(props.value.loc) : null;
  if (!api || !info || !props.value.loc) return null;
  if (info.readOnly || needsJson(startType(info))) return <JsonLauncher {...props} />;
  return <TypedEditor {...props} info={info} />;
};

/** Hands the cell to the JSON editor (the overlay closes at once). */
const JsonLauncher: ProvideEditorComponent<DocCell> = ({ value, onFinishedEditing, initialValue }) => {
  const api = useDocGridApi();
  const [text] = useState(() => (initialValue === undefined ? undefined : (api?.typed() ?? initialValue)));
  useEffect(() => {
    onFinishedEditing(undefined, [0, 0]);
    if (value.loc) api?.openJson(value.loc, text);
    api?.typedTaken();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  return null;
};

type EditorProps = Parameters<ProvideEditorComponent<DocCell>>[0] & { info: DocCellInfo };

function TypedEditor({ value: cell, onChange, onFinishedEditing, initialValue: glideInitial, info }: EditorProps) {
  const api = useDocGridApi()!;
  // Typed over the cell (Chinese from an input method too), else the key Glide saw.
  const [initial] = useState(() => (glideInitial === undefined ? undefined : (api.typed() ?? glideInitial)));
  const loaded = info.value && !isUnset(info.value) && info.value.t !== "null" ? editText(info.value) : "";
  const [type, setType] = useState<BsonType>(() => startType(info));
  const [text, setText] = useState(initial ?? loaded);
  const [touched, setTouched] = useState(initial !== undefined);
  const [showError, setShowError] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const parsed = parseTyped(type, text);
  const error = "error" in parsed ? parsed.error : null;

  const finish = (v: DocCell["result"] | undefined, move: Move) =>
    onFinishedEditing(v ? { ...cell, data: text, result: v } : undefined, move);
  const commit = (move: Move) => {
    if (!touched) {
      finish(undefined, move);
      return true;
    }
    if (error) {
      setShowError(true);
      input.current?.focus();
      return false;
    }
    if ("value" in parsed) finish(parsed.value, move);
    return true;
  };

  const report = (t: string, ty: BsonType) => {
    const p = parseTyped(ty, t);
    onChange("value" in p ? { ...cell, data: t, result: p.value } : { ...cell, result: undefined });
  };

  useEffect(() => {
    const el = input.current;
    api.typedTaken();
    if (!el) return;
    el.focus();
    if (initial === undefined) el.select();
    else el.setSelectionRange(el.value.length, el.value.length);
    if (initial !== undefined) report(text, type);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const set = (t: string, ty = type) => {
    setText(t);
    setType(ty);
    setTouched(true);
    report(t, ty);
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    let handled = true;
    if (altCmd(e) && e.code === "KeyN") finish({ t: "null" }, [0, 0]);
    else if (cmd(e) && !e.altKey && !e.shiftKey && e.code === "KeyS") {
      if (commit([0, 0])) window.setTimeout(() => runCommand("save_edits"), 0);
    } else if (e.key === "Enter" && !e.altKey) commit(e.shiftKey ? [0, -1] : cmd(e) ? [0, 0] : [0, 1]);
    else if (e.key === "Tab") commit([e.shiftKey ? -1 : 1, 0]);
    else handled = false;
    if (handled) {
      e.preventDefault();
      e.stopPropagation();
    }
  };

  const typeName = SCALAR_TYPES.find((t) => t.type === type)?.label ?? type;
  const numeric = type === "int" || type === "long" || type === "double" || type === "decimal";
  return (
    <div {...{ [EDITOR_ATTR]: "" }} className="flex w-full min-w-[300px] flex-col gap-1 p-1.5" onKeyDown={onKeyDown}>
      <div className="flex gap-1">
        <label className="relative flex shrink-0 items-center" title={tr("mongo.valueTypeChangingSavesNew")}>
          <select
            value={type}
            onChange={(e) => {
              const next = e.target.value as BsonType | "json";
              if (next === "json") {
                finish(undefined, [0, 0]);
                if (cell.loc) api.openJson(cell.loc);
                return;
              }
              set(next === "null" ? "" : text, next);
              requestAnimationFrame(() => input.current?.focus());
            }}
            className="h-6 appearance-none rounded-[4px] border border-border bg-muted pr-5 pl-1.5 text-[11px] text-foreground"
          >
            {SCALAR_TYPES.map((t) => (
              <option key={t.type} value={t.type}>
                {t.label}
              </option>
            ))}
            <option value="json">Object / Array…</option>
          </select>
          <ChevronDown className="pointer-events-none absolute right-1 size-3 text-muted-foreground" />
        </label>
        <input
          ref={input}
          autoFocus
          value={type === "null" ? "" : text}
          disabled={type === "null"}
          spellCheck={false}
          autoComplete="off"
          onChange={(e) => set(e.target.value)}
          placeholder={type === "null" ? "null" : type === "string" ? tr("grid.emptyString") : type === "date" ? tr("mongo.utc") : ""}
          className={cn(
            "h-6 min-w-0 flex-1 rounded-[4px] border bg-background px-1.5 text-[12px] outline-none disabled:opacity-60",
            showError && error ? "border-destructive" : "border-border focus:border-primary",
            numeric && "text-right font-mono tabular-nums",
          )}
        />
      </div>
      <div className="flex min-h-5 items-center gap-1 text-[11px]">
        <span
          className={cn("min-w-0 flex-1 truncate", showError && error ? "text-destructive" : "text-faint-foreground")}
          title={error ?? undefined}
        >
          {showError && error ? error : touched && error ? tr("mongo.typeNameColonError", { typeName, error }) : `${info.field} · ${typeName}`}
        </span>
        <Mini title={tr("mongo.setNullN")} onClick={() => finish({ t: "null" }, [0, 0])}>
          null
        </Mini>
        {info.value !== undefined && !isUnset(info.value) && (
          <Mini title={tr("mongo.removeFieldDocument")} onClick={() => finish(UNSET, [0, 0])}>
            {tr("mongo.removeField")}</Mini>
        )}
        <Mini
          title={tr("mongo.editJSONNestedDocumentsArrays")}
          onClick={() => {
            finish(undefined, [0, 0]);
            if (cell.loc) api.openJson(cell.loc);
          }}
        >
          <Braces className="size-3" />
        </Mini>
      </div>
    </div>
  );
}

function Mini({ children, title, onClick }: { children: React.ReactNode; title?: string; onClick: () => void }) {
  return (
    <button
      type="button"
      title={title}
      onMouseDown={(e) => e.preventDefault()}
      onClick={onClick}
      className="flex h-5 shrink-0 items-center rounded-[4px] border border-border px-1.5 text-[10.5px] text-muted-foreground hover:bg-hover hover:text-foreground"
    >
      {children}
    </button>
  );
}
