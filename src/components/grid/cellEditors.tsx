// Editors of the table grid: small ones open over the cell (Glide's overlay), large text,
// JSON and binary values in a window of their own.
import type { ProvideEditorComponent, TextCell } from "@glideapps/glide-data-grid";
import { writeText } from "@/lib/clipboard";
import { Check, Copy, Expand, Loader2, Lock, X } from "lucide-react";
import { createContext, useContext, useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { Button } from "@/components/ui/button";
import { EDITOR_ATTR } from "./fields";
import { runCommand } from "@/lib/commands";
import { checkValue, editText, formatJson, looksTemporal, nowText, temporalHint } from "@/lib/tableEdit";
import type { Cell, CellHex, DbKind, EditColumn, EditValue } from "@/lib/types";
import { byteSize, cn, formatCount } from "@/lib/utils";
import { altCmd, cmd, keys } from "@/lib/keys";
import { tr, trx } from "@/i18n";
import { keepLineEndings, shown as inArea } from "@/lib/lineEndings";

/** A grid cell that knows where it is; editors hand their value back in `result`. */
export interface EditCell extends TextCell {
  loc?: readonly [number, number];
  result?: EditValue;
}

export interface CellInfo {
  column: EditColumn;
  dialect: DbKind;
  /** The value shown: the edit, else as loaded (`undefined`: new row, left to the default). */
  value: Cell | EditValue | undefined;
  isNew: boolean;
  /** Why it cannot be changed here; `null` = editable. */
  readOnly: string | null;
}

export interface GridEditApi {
  info: (loc: readonly [number, number]) => CellInfo | null;
  /** The big editor / viewer, starting with `text` when given (typing over a cell). */
  openModal: (loc: readonly [number, number], text?: string) => void;
  /**
   * Text typed over the selected cell that opened its editor (an input method composes it
   * outside the grid, see TableGrid). Reading has no effect (React may render twice);
   * the editor calls `typedTaken` once it is up.
   */
  typed: () => string | undefined;
  typedTaken: () => void;
}

export { EDITOR_ATTR, inCellEditor, isIdleTypingField, TYPING_ATTR } from "./fields";

export const GridEditContext = createContext<GridEditApi | null>(null);

/** Typed text for an editor Glide opened for a key (`initialValue` set), not for a double-click. */
function typedFor(api: GridEditApi | null, glideInitial: string | undefined): string | undefined {
  return glideInitial === undefined ? undefined : (api?.typed() ?? glideInitial);
}

/** Text values this long (or with line breaks) open in the big editor. */
export const LONG_TEXT = 120;

export function needsModal(info: CellInfo): boolean {
  if (info.readOnly || info.column.editor === "binary" || info.column.editor === "json") return true;
  const v = info.value;
  const text = typeof v === "string" ? v : v && !("blob" in v) && v.kind === "text" ? v.value : "";
  return info.column.editor === "text" && (text.length > LONG_TEXT || text.includes("\n"));
}

const withResult = (cell: EditCell, v: EditValue): EditCell => ({ ...cell, data: editText(v), result: v });

/** Can be set to DEFAULT: has a default, or a new row (where it means "leave it out"). */
export const canDefault = (info: CellInfo) =>
  info.column.default !== null || (info.isNew && (info.column.auto || info.column.nullable));

/** Over-the-cell editor: text, numbers, dates and times, booleans, ENUM and SET. */
export const InlineEditor: ProvideEditorComponent<EditCell> = (props) => {
  const api = useContext(GridEditContext);
  const info = props.value.loc && api ? api.info(props.value.loc) : null;
  if (!api || !info || !props.value.loc) return null;
  const ed = info.column.editor;
  if (ed === "bool" || ed === "enum") return <ChoiceEditor {...props} info={info} />;
  if (ed === "set") return <SetEditor {...props} info={info} />;
  return <TextEditor {...props} info={info} api={api} />;
};

/** Hands the cell to the big editor / viewer (the overlay closes at once). */
export const ModalLauncher: ProvideEditorComponent<EditCell> = ({ value, onFinishedEditing, initialValue }) => {
  const api = useContext(GridEditContext);
  const [text] = useState(() => typedFor(api, initialValue));
  useEffect(() => {
    onFinishedEditing(undefined, [0, 0]);
    if (value.loc) api?.openModal(value.loc, text);
    api?.typedTaken();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  return null;
};

type EditorProps = Parameters<ProvideEditorComponent<EditCell>>[0] & { info: CellInfo };
type Move = readonly [-1 | 0 | 1, -1 | 0 | 1];

/** Keys every editor understands: ⌥⌘N NULL, ⌥⌘E DEFAULT, ⌘S save. */
function commonKeys(
  e: React.KeyboardEvent,
  info: CellInfo,
  finish: (v: EditValue | undefined, move: Move) => void,
  commit: (move: Move) => boolean,
): boolean {
  if (altCmd(e) && e.code === "KeyN") {
    if (info.column.nullable) finish({ kind: "null" }, [0, 0]);
    return true;
  }
  if (altCmd(e) && e.code === "KeyE") {
    if (canDefault(info)) finish({ kind: "default" }, [0, 0]);
    return true;
  }
  if (cmd(e) && !e.altKey && !e.shiftKey && e.code === "KeyS") {
    if (commit([0, 0])) window.setTimeout(() => runCommand("save_edits"), 0);
    return true;
  }
  return false;
}

function TextEditor({ value: cell, onChange, onFinishedEditing, initialValue: glideInitial, info, api }: EditorProps & { api: GridEditApi }) {
  const col = info.column;
  // Typed over the cell (Chinese from an input method too), else the key Glide saw.
  const [initialValue] = useState(() => typedFor(api, glideInitial));
  const start = initialValue ?? editText(info.value);
  const [text, setText] = useState(start);
  const [showError, setShowError] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const error = checkValue(col, text, info.dialect);
  const hint = temporalHint(col, info.dialect);
  const odd = !error && hint && text !== "" && !looksTemporal(col, text);

  const report = (t: string) => onChange(checkValue(col, t, info.dialect) ? cell : withResult(cell, { kind: "text", value: t }));
  const finish = (v: EditValue | undefined, move: Move) => onFinishedEditing(v ? withResult(cell, v) : undefined, move);
  const commit = (move: Move) => {
    if (error) {
      setShowError(true);
      input.current?.focus();
      return false;
    }
    finish({ kind: "text", value: text }, move);
    return true;
  };

  useEffect(() => {
    const el = input.current;
    if (!el) return;
    api.typedTaken();
    el.focus();
    if (initialValue === undefined) el.select();
    else el.setSelectionRange(el.value.length, el.value.length);
    if (initialValue !== undefined) report(start);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const set = (t: string) => {
    setText(t);
    report(t);
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    let handled = commonKeys(e, info, finish, commit);
    if (!handled && e.key === "Enter" && !e.altKey) {
      commit(e.shiftKey ? [0, -1] : cmd(e) ? [0, 0] : [0, 1]);
      handled = true;
    } else if (!handled && e.key === "Tab") {
      commit([e.shiftKey ? -1 : 1, 0]);
      handled = true;
    }
    if (handled) {
      e.preventDefault();
      e.stopPropagation();
    }
  };

  const numeric = col.editor === "integer" || col.editor === "decimal" || col.editor === "float";
  return (
    <div {...{ [EDITOR_ATTR]: "" }} className="flex w-full min-w-[260px] flex-col gap-1 p-1.5">
      <input
        ref={input}
        // Focus while mounting: the keys typed right after the first one land here.
        autoFocus
        value={text}
        spellCheck={false}
        autoComplete="off"
        onChange={(e) => set(e.target.value)}
        onKeyDown={onKeyDown}
        placeholder={hint ?? (col.editor === "text" ? tr("grid.emptyString") : "")}
        className={cn(
          "h-6 w-full rounded-[4px] border bg-background px-1.5 text-[12px] outline-none",
          showError && error ? "border-destructive" : "border-border focus:border-primary",
          numeric && "text-right font-mono tabular-nums",
        )}
      />
      <div className="flex min-h-5 items-center gap-1 text-[11px]">
        <span
          className={cn(
            "min-w-0 flex-1 truncate",
            showError && error ? "text-destructive" : odd ? "text-warning" : "text-faint-foreground",
          )}
          title={error ?? undefined}
        >
          {showError && error
            ? error
            : odd
              ? tr("grid.formatMayWrongExpected", { hint })
              : `${col.typeName}${hint ? ` · ${hint}` : ""}`}
        </span>
        {hint && <MiniButton onClick={() => set(nowText(col))}>{tr("grid.now")}</MiniButton>}
        {col.nullable && (
          <MiniButton title={tr("grid.setNULLN")} onClick={() => finish({ kind: "null" }, [0, 0])}>
            NULL
          </MiniButton>
        )}
        {canDefault(info) && (
          <MiniButton title={tr("grid.setDEFAULTE")} onClick={() => finish({ kind: "default" }, [0, 0])}>
            {tr("grid.default")}</MiniButton>
        )}
        {col.editor === "text" && (
          <MiniButton
            title={tr("grid.editLarge")}
            onClick={() => {
              finish(undefined, [0, 0]);
              if (cell.loc) api.openModal(cell.loc, text);
            }}
          >
            <Expand className="size-3" />
          </MiniButton>
        )}
      </div>
    </div>
  );
}

function MiniButton({ children, title, onClick }: { children: React.ReactNode; title?: string; onClick: () => void }) {
  return (
    <button
      type="button"
      title={title}
      // Keep focus in the input (a blur would not commit anything, but the caret jumps).
      onMouseDown={(e) => e.preventDefault()}
      onClick={onClick}
      className="flex h-5 shrink-0 items-center rounded-[4px] border border-border px-1.5 text-[10.5px] text-muted-foreground hover:bg-hover hover:text-foreground"
    >
      {children}
    </button>
  );
}

interface Choice {
  label: string;
  value: EditValue;
  note?: string;
}

/** Booleans and ENUM: a short list, arrows + Enter or a click. */
function ChoiceEditor({ value: cell, onChange, onFinishedEditing, initialValue, info }: EditorProps) {
  const col = info.column;
  const choices = useMemo<Choice[]>(() => {
    const out: Choice[] =
      col.editor === "bool"
        ? info.dialect === "postgres"
          ? [
              { label: "true", value: { kind: "text", value: "t" } },
              { label: "false", value: { kind: "text", value: "f" } },
            ]
          : [
              { label: "1", note: "true", value: { kind: "text", value: "1" } },
              { label: "0", note: "false", value: { kind: "text", value: "0" } },
            ]
        : (col.values ?? []).map((v) => ({ label: v === "" ? tr("grid.emptyStringInParens") : v, value: { kind: "text", value: v } }));
    if (col.nullable) out.push({ label: "NULL", value: { kind: "null" } });
    if (canDefault(info)) out.push({ label: "DEFAULT", value: { kind: "default" }, note: col.default ?? tr("grid.defaultValue") });
    return out;
  }, [col, info]);
  const current = choices.findIndex((c) => sameEdit(c.value, info.value));
  const typed = initialValue
    ? choices.findIndex((c) => c.label.toLowerCase().startsWith(initialValue.toLowerCase()))
    : -1;
  const [active, setActive] = useState(Math.max(0, typed >= 0 ? typed : current));
  const list = useRef<HTMLDivElement>(null);
  const finish = (v: EditValue | undefined, move: Move) => onFinishedEditing(v ? withResult(cell, v) : undefined, move);

  useEffect(() => {
    list.current?.focus();
  }, []);
  useEffect(() => {
    onChange(withResult(cell, choices[active].value));
    list.current?.querySelector(`[data-i="${active}"]`)?.scrollIntoView({ block: "nearest" });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [active]);

  const onKeyDown = (e: React.KeyboardEvent) => {
    let handled = commonKeys(e, info, finish, (move) => (finish(choices[active].value, move), true));
    if (handled) {
      // done
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      setActive((a) => (a + (e.key === "ArrowDown" ? 1 : -1) + choices.length) % choices.length);
      handled = true;
    } else if (e.key === "Enter") {
      finish(choices[active].value, e.shiftKey ? [0, -1] : [0, 1]);
      handled = true;
    } else if (e.key === "Tab") {
      finish(choices[active].value, [e.shiftKey ? -1 : 1, 0]);
      handled = true;
    } else if (e.key.length === 1 && !e.metaKey && !e.ctrlKey) {
      const i = choices.findIndex((c) => c.label.toLowerCase().startsWith(e.key.toLowerCase()));
      if (i >= 0) setActive(i);
      handled = true;
    }
    if (handled) {
      e.preventDefault();
      e.stopPropagation();
    }
  };

  return (
    <div
      {...{ [EDITOR_ATTR]: "" }}
      ref={list}
      tabIndex={0}
      role="listbox"
      onKeyDown={onKeyDown}
      className="flex max-h-64 w-full min-w-[180px] flex-col overflow-auto p-1 outline-none"
    >
      {choices.map((c, i) => (
        <button
          key={i}
          data-i={i}
          role="option"
          aria-selected={i === active}
          tabIndex={-1}
          onMouseDown={(e) => e.preventDefault()}
          onMouseMove={() => setActive(i)}
          onClick={() => finish(c.value, [0, 0])}
          className={cn(
            "flex h-6 shrink-0 items-center gap-2 rounded-[4px] px-2 text-left text-[12px]",
            i === active ? "bg-primary text-primary-foreground" : "",
            c.value.kind !== "text" && "italic",
          )}
        >
          <Check className={cn("size-3 shrink-0", i === current ? "opacity-100" : "opacity-0")} />
          <span className="truncate">{c.label}</span>
          {c.note && <span className="ml-auto truncate pl-3 text-[11px] opacity-60">{c.note}</span>}
        </button>
      ))}
    </div>
  );
}

function sameEdit(a: EditValue, b: Cell | EditValue | undefined): boolean {
  if (b === undefined) return a.kind === "default";
  if (b === null) return a.kind === "null";
  if (typeof b === "string") return a.kind === "text" && a.value === b;
  if ("blob" in b) return false;
  return a.kind === b.kind && (a.kind !== "text" || (b.kind === "text" && a.value === b.value));
}

/** MySQL SET: any number of members, written in definition order. */
function SetEditor({ value: cell, onChange, onFinishedEditing, info }: EditorProps) {
  const col = info.column;
  const members = col.values ?? [];
  const initial = editText(info.value);
  const [picked, setPicked] = useState(() => new Set(initial === "" ? [] : initial.split(",")));
  const [active, setActive] = useState(0);
  const box = useRef<HTMLDivElement>(null);
  const valueOf = (p: Set<string>): EditValue => ({ kind: "text", value: members.filter((m) => p.has(m)).join(",") });
  const finish = (v: EditValue | undefined, move: Move) => onFinishedEditing(v ? withResult(cell, v) : undefined, move);

  useEffect(() => {
    box.current?.focus();
  }, []);

  const toggle = (m: string) => {
    const next = new Set(picked);
    if (next.has(m)) next.delete(m);
    else next.add(m);
    setPicked(next);
    onChange(withResult(cell, valueOf(next)));
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    let handled = commonKeys(e, info, finish, (move) => (finish(valueOf(picked), move), true));
    if (handled) {
      // done
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      setActive((a) => (a + (e.key === "ArrowDown" ? 1 : -1) + members.length) % Math.max(1, members.length));
      handled = true;
    } else if (e.key === " ") {
      if (members[active] !== undefined) toggle(members[active]);
      handled = true;
    } else if (e.key === "Enter") {
      finish(valueOf(picked), e.shiftKey ? [0, -1] : [0, 1]);
      handled = true;
    } else if (e.key === "Tab") {
      finish(valueOf(picked), [e.shiftKey ? -1 : 1, 0]);
      handled = true;
    }
    if (handled) {
      e.preventDefault();
      e.stopPropagation();
    }
  };

  return (
    <div
      {...{ [EDITOR_ATTR]: "" }}
      ref={box}
      tabIndex={0}
      onKeyDown={onKeyDown}
      className="flex w-full min-w-[200px] flex-col gap-1 p-1 outline-none"
    >
      <div className="flex max-h-56 flex-col overflow-auto">
        {members.map((m, i) => (
          <label
            key={m}
            onMouseMove={() => setActive(i)}
            className={cn("flex h-6 shrink-0 items-center gap-2 rounded-[4px] px-2 text-[12px]", i === active && "bg-hover")}
          >
            <input type="checkbox" tabIndex={-1} className="accent-primary" checked={picked.has(m)} onChange={() => toggle(m)} />
            {m === "" ? <span className="italic opacity-60">{tr("grid.emptyStringInParens")}</span> : m}
          </label>
        ))}
      </div>
      <div className="flex items-center gap-1 border-t border-border px-1 pt-1 text-[11px] text-faint-foreground">
        <span className="flex-1">{tr("grid.spaceCheckReturnWhenDone")}</span>
        {col.nullable && <MiniButton onClick={() => finish({ kind: "null" }, [0, 0])}>NULL</MiniButton>}
        <MiniButton onClick={() => finish(valueOf(picked), [0, 0])}>{tr("tabs.done")}</MiniButton>
      </div>
    </div>
  );
}

// ---- Big editor and viewers -----------------------------------------------------------------

export interface ModalProps {
  info: CellInfo;
  /** Text to start with instead of the value (typing over the cell, "大编辑框" from the inline editor). */
  text?: string;
  onSave: (v: EditValue) => void;
  onClose: () => void;
  loadHex: () => Promise<CellHex>;
}

export function CellModal(props: ModalProps) {
  return createPortal(
    <div
      {...{ [EDITOR_ATTR]: "" }}
      className="fixed inset-0 z-50 flex items-center justify-center bg-overlay p-6 animate-[fade-in_120ms_ease-out]"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) props.onClose();
      }}
    >
      {props.info.column.editor === "binary" ? <HexViewer {...props} /> : <BigEditor {...props} />}
    </div>,
    document.body,
  );
}

function ModalFrame({
  info,
  children,
  footer,
  onClose,
}: {
  info: CellInfo;
  children: React.ReactNode;
  footer: React.ReactNode;
  onClose: () => void;
}) {
  return (
    <div
      role="dialog"
      aria-label={info.column.name}
      className="flex h-[min(580px,82vh)] w-[min(780px,92vw)] flex-col overflow-hidden rounded-xl border border-border-strong bg-popover text-popover-foreground shadow-popover"
    >
      <div className="flex h-10 shrink-0 items-center gap-2 border-b border-border px-4">
        <span className="truncate text-[13px] font-semibold">{info.column.name}</span>
        <span className="truncate font-mono text-[11px] text-muted-foreground">{info.column.typeName}</span>
        <button
          onClick={onClose}
          title={tr("conn.closeEsc")}
          className="ml-auto flex size-6 items-center justify-center rounded text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <X className="size-4" />
        </button>
      </div>
      {info.readOnly && (
        <div className="flex shrink-0 items-center gap-1.5 border-b border-border bg-muted/50 px-4 py-1.5 text-[12px] text-muted-foreground">
          <Lock className="size-3 shrink-0" />
          {info.readOnly}
        </div>
      )}
      <div className="relative min-h-0 flex-1">{children}</div>
      <div className="flex h-12 shrink-0 items-center gap-2 border-t border-border px-4">{footer}</div>
    </div>
  );
}

function BigEditor({ info, text, onSave, onClose }: ModalProps) {
  const col = info.column;
  const json = col.editor === "json";
  const current = info.value;
  const isNull = current === null || (typeof current === "object" && current !== null && "kind" in current && current.kind === "null");
  const raw = editText(current);
  const shown = useMemo(() => {
    if (!json || !raw) return raw;
    try {
      return formatJson(raw);
    } catch {
      return raw;
    }
  }, [json, raw]);
  const start = text ?? shown;
  const [value, setValue] = useState(start);
  const [showError, setShowError] = useState(false);
  const [copied, setCopied] = useState(false);
  const area = useRef<HTMLTextAreaElement>(null);
  const readOnly = !!info.readOnly;
  const error = !readOnly && !(value === "" && json) ? checkValue(col, value, info.dialect) : null;
  const emptyJson = json && value.trim() === "";

  useEffect(() => {
    // After the grid takes focus back from its overlay.
    const t = window.setTimeout(() => {
      area.current?.focus();
      if (text !== undefined) area.current?.setSelectionRange(text.length, text.length);
    }, 30);
    return () => window.clearTimeout(t);
  }, [text]);

  const save = () => {
    if (readOnly) return onClose();
    if (value === start && text === undefined) return onClose(); // nothing changed
    if (emptyJson) {
      if (col.nullable) return onSave({ kind: "null" });
      setShowError(true);
      return;
    }
    if (error) {
      setShowError(true);
      return;
    }
    // JSON that was on one line goes back on one line (only the edited value changes).
    let out = value;
    if (json && raw && !raw.includes("\n")) {
      try {
        out = formatJson(value, null);
      } catch {
        // checked above
      }
    }
    onSave({ kind: "text", value: out });
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    // Keys stay here (the grid's overlay must not see Enter / Tab).
    e.stopPropagation();
    if (e.key === "Escape") {
      e.preventDefault();
      onClose();
    } else if ((cmd(e) && e.key === "Enter") || (cmd(e) && !e.altKey && e.code === "KeyS")) {
      e.preventDefault();
      save();
      if (e.code === "KeyS" && !readOnly) window.setTimeout(() => runCommand("save_edits"), 0);
    } else if (!readOnly && altCmd(e) && e.code === "KeyN" && col.nullable) {
      e.preventDefault();
      onSave({ kind: "null" });
    } else if (!readOnly && altCmd(e) && e.code === "KeyE" && canDefault(info)) {
      e.preventDefault();
      onSave({ kind: "default" });
    } else if (json && e.key === "Tab" && !e.shiftKey && !readOnly) {
      e.preventDefault();
      const el = e.currentTarget as HTMLTextAreaElement;
      el.setRangeText("  ", el.selectionStart, el.selectionEnd, "end");
      setValue(keepLineEndings(value, el.value));
    }
  };

  const format = () => {
    try {
      setValue(formatJson(value));
      setShowError(false);
    } catch {
      setShowError(true);
    }
  };

  const status = readOnly ? (
    <span className="text-muted-foreground">{tr("grid.characters", { charCount: formatCount([...value].length) })}</span>
  ) : showError && (error || emptyJson) ? (
    <span className="truncate text-destructive" title={error ?? undefined}>
      {emptyJson ? tr("grid.jsonCantEmptyColumnDoesnt") : error}
    </span>
  ) : json ? (
    error ? (
      <span className="truncate text-warning" title={error}>
        {tr("grid.jsonIsntCompleteYet")}</span>
    ) : (
      <span className="flex items-center gap-1 text-success">
        <Check className="size-3" /> {tr("grid.validJSON")}</span>
    )
  ) : (
    <span className="text-muted-foreground">
      {tr("grid.nullcountCurrentlynull", { charCount: formatCount([...value].length), currentlyNULL: isNull && text === undefined && value === "" ? tr("grid.currentlyNULL") : "" })}
    </span>
  );

  return (
    <ModalFrame
      info={info}
      onClose={onClose}
      footer={
        <>
          <div className="min-w-0 flex-1 text-[12px]">{status}</div>
          {readOnly ? (
            <>
              <Button
                variant="ghost"
                size="sm"
                onClick={() => void writeText(value).then(() => setCopied(true), () => {})}
              >
                {copied ? <Check /> : <Copy />}
                {tr("common.copy")}</Button>
              <Button size="sm" onClick={onClose}>
                {tr("common.close")}</Button>
            </>
          ) : (
            <>
              {json && (
                <Button variant="ghost" size="sm" onClick={format} title={tr("grid.indentNumbersStayThey")}>
                  {tr("grid.format")}</Button>
              )}
              {col.nullable && (
                <Button variant="ghost" size="sm" title={tr("grid.setNULLN")} onClick={() => onSave({ kind: "null" })}>
                  {tr("grid.setNULL")}</Button>
              )}
              {canDefault(info) && (
                <Button variant="ghost" size="sm" title={tr("grid.setDEFAULTE")} onClick={() => onSave({ kind: "default" })}>
                  {tr("grid.setDEFAULT")}</Button>
              )}
              <Button variant="secondary" size="sm" onClick={onClose}>
                {tr("tabs.cancel")}</Button>
              <Button size="sm" onClick={save} title={keys("⌘↵")}>
                {trx("grid.done", { shortcut: <span className="opacity-60">{keys("⌘↵")}</span> })}
              </Button>
            </>
          )}
        </>
      }
    >
      <textarea
        ref={area}
        value={inArea(value)}
        readOnly={readOnly}
        spellCheck={false}
        placeholder={isNull ? "NULL" : json ? "{ }" : tr("grid.emptyString")}
        onChange={(e) => {
          // The text area shows \r\n and \r as \n; the value keeps its own endings.
          setValue(keepLineEndings(value, e.target.value));
          if (showError) setShowError(false);
        }}
        onKeyDown={onKeyDown}
        className={cn(
          "selectable absolute inset-0 size-full resize-none bg-transparent px-4 py-3 text-[12.5px] leading-relaxed outline-none",
          json && "font-mono text-[12px]",
        )}
      />
    </ModalFrame>
  );
}

function HexViewer({ info, onClose, loadHex }: ModalProps) {
  const [hex, setHex] = useState<CellHex | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const pane = useRef<HTMLPreElement>(null);

  useEffect(() => {
    loadHex().then(setHex, (e) => setError((e as { message?: string })?.message ?? String(e)));
    window.setTimeout(() => pane.current?.focus(), 30);
  }, [loadHex]);

  const dump = useMemo(() => (hex && !hex.null ? hexDump(hex.hex) : ""), [hex]);
  const shownBytes = hex ? hex.hex.length / 2 : 0;

  return (
    <ModalFrame
      info={{ ...info, readOnly: info.readOnly ?? tr("grid.binaryColumnViewOnlyHex") }}
      onClose={onClose}
      footer={
        <>
          <div className="min-w-0 flex-1 text-[12px] text-muted-foreground">
            {hex
              ? hex.null
                ? "NULL"
                : `${byteSize(hex.len)}${shownBytes < hex.len ? tr("grid.showingOnlyFirst", { shownBytes: byteSize(shownBytes) }) : ""}`
              : error
                ? <span className="text-destructive">{error}</span>
                : tr("grid.reading")}
          </div>
          <Button
            variant="ghost"
            size="sm"
            disabled={!hex || hex.null}
            onClick={() => void writeText(hex!.hex.toUpperCase()).then(() => setCopied(true), () => {})}
          >
            {copied ? <Check /> : <Copy />}
            {tr("grid.copyHex")}</Button>
          <Button size="sm" onClick={onClose}>
            {tr("common.close")}</Button>
        </>
      }
    >
      <pre
        ref={pane}
        tabIndex={-1}
        onKeyDown={(e) => {
          e.stopPropagation();
          if (e.key === "Escape" || e.key === "Enter") {
            e.preventDefault();
            onClose();
          }
        }}
        className="selectable absolute inset-0 overflow-auto px-4 py-3 font-mono text-[11.5px] leading-[18px] outline-none"
      >
        {hex ? (hex.null ? <span className="text-muted-foreground italic">NULL</span> : dump || tr("grid.empty")) : !error && <Loader2 className="size-4 animate-spin text-muted-foreground" />}
      </pre>
    </ModalFrame>
  );
}

/** `00000000  48 65 6c 6c 6f …  |Hello…|`, 16 bytes a line. */
export function hexDump(hex: string): string {
  const lines: string[] = [];
  const bytes = hex.length / 2;
  for (let off = 0; off < bytes; off += 16) {
    const cols: string[] = [];
    let ascii = "";
    for (let i = 0; i < 16; i++) {
      const at = off + i;
      if (at >= bytes) {
        cols.push("  ");
        continue;
      }
      const h = hex.slice(at * 2, at * 2 + 2);
      cols.push(h.toUpperCase());
      const b = parseInt(h, 16);
      ascii += b >= 0x20 && b < 0x7f ? String.fromCharCode(b) : ".";
    }
    lines.push(`${off.toString(16).padStart(8, "0")}  ${cols.slice(0, 8).join(" ")}  ${cols.slice(8).join(" ")}  |${ascii}|`);
  }
  return lines.join("\n");
}
