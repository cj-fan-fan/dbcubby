// Small controls of the table designer: a combobox (pick from a list or type freely), a
// column picker (ordered chips), compact grid inputs and a section toolbar.
import { ChevronDown, Plus, X } from "lucide-react";
import { type ReactNode, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";

import type { Column } from "@/lib/design";
import { cn } from "@/lib/utils";
import { tr } from "@/i18n";

/** Grid cell input: no border until hovered / focused. */
export const cellInput =
  "h-[24px] w-full min-w-0 rounded-[4px] border border-transparent bg-transparent px-1.5 text-[12.5px] outline-none placeholder:text-faint-foreground hover:border-border focus:border-primary/60 focus:bg-input disabled:opacity-50";

export const fieldInput =
  "h-7 w-full min-w-0 rounded-md border border-input-border bg-input px-2 text-[12.5px] outline-none placeholder:text-faint-foreground focus:border-primary/60 disabled:opacity-50";

export interface ComboOption {
  value: string;
  /** Shown on the right in the list (category, charset…). */
  hint?: string;
}

/**
 * A text field with a list under it: typing filters the list, ↑ ↓ ↵ pick, anything else
 * typed is kept as is (types the list does not know, expressions).
 */
export function Combo({
  value,
  options,
  onChange,
  placeholder,
  className,
  mono,
  disabled,
  title,
  autoFocus,
  inputClassName = cellInput,
}: {
  value: string;
  options: ComboOption[];
  onChange: (v: string) => void;
  placeholder?: string;
  className?: string;
  mono?: boolean;
  disabled?: boolean;
  title?: string;
  autoFocus?: boolean;
  inputClassName?: string;
}) {
  const ref = useRef<HTMLInputElement>(null);
  const [open, setOpen] = useState(false);
  const [filter, setFilter] = useState<string | null>(null);
  const [active, setActive] = useState(0);
  const [rect, setRect] = useState<DOMRect | null>(null);
  const shown = useMemo(() => {
    const f = (filter ?? "").trim().toLowerCase();
    const list = f ? options.filter((o) => o.value.toLowerCase().includes(f)) : options;
    return list.slice(0, 200);
  }, [options, filter]);

  useLayoutEffect(() => {
    if (open && ref.current) setRect(ref.current.getBoundingClientRect());
  }, [open, filter]);

  useEffect(() => {
    if (!open) return;
    const close = (e: Event) => {
      if (e.target instanceof Node && ref.current?.parentElement?.contains(e.target)) return;
      if (e.target instanceof Element && e.target.closest("[data-combo-list]")) return;
      setOpen(false);
    };
    // The list is positioned once: scrolling what is behind it closes it; scrolling the list
    // itself (or bringing the current entry into view) does not.
    const scrolled = (e: Event) => {
      if (e.target instanceof Element && e.target.closest("[data-combo-list]")) return;
      setOpen(false);
    };
    window.addEventListener("pointerdown", close, true);
    window.addEventListener("scroll", scrolled, true);
    return () => {
      window.removeEventListener("pointerdown", close, true);
      window.removeEventListener("scroll", scrolled, true);
    };
  }, [open]);

  const pick = (v: string) => {
    onChange(v);
    setOpen(false);
    setFilter(null);
  };

  return (
    <div className={cn("relative flex min-w-0 items-center", className)}>
      <input
        ref={ref}
        value={value}
        disabled={disabled}
        title={title}
        autoFocus={autoFocus}
        spellCheck={false}
        autoComplete="off"
        placeholder={placeholder}
        className={cn(inputClassName, "pr-5", mono && "font-mono text-[12px]")}
        onFocus={() => {
          setFilter(null);
          setActive(Math.max(0, options.findIndex((o) => o.value === value)));
        }}
        onClick={() => setOpen(true)}
        onChange={(e) => {
          onChange(e.target.value);
          setFilter(e.target.value);
          setActive(0);
          setOpen(true);
        }}
        onKeyDown={(e) => {
          if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            if (!open) {
              setOpen(true);
              return;
            }
            const n = shown.length;
            if (n) setActive((a) => (a + (e.key === "ArrowDown" ? 1 : n - 1)) % n);
          } else if (e.key === "Enter" && open && shown[active]) {
            e.preventDefault();
            pick(shown[active].value);
          } else if (e.key === "Escape" && open) {
            e.preventDefault();
            e.stopPropagation();
            setOpen(false);
          } else if (e.key === "Tab") {
            setOpen(false);
          }
        }}
      />
      <button
        type="button"
        tabIndex={-1}
        disabled={disabled}
        className="absolute right-0.5 flex size-4 items-center justify-center text-faint-foreground hover:text-foreground"
        onClick={() => {
          setFilter(null);
          setOpen((o) => !o);
          ref.current?.focus();
        }}
      >
        <ChevronDown className="size-3" />
      </button>
      {open &&
        rect &&
        shown.length > 0 &&
        createPortal(
          <div
            data-combo-list
            className="fixed z-[60] max-h-64 min-w-[160px] overflow-auto rounded-md border border-border-strong bg-popover py-1 text-[12.5px] shadow-popover"
            style={{
              left: rect.left,
              top: rect.bottom + 236 > window.innerHeight ? undefined : rect.bottom + 2,
              bottom: rect.bottom + 236 > window.innerHeight ? window.innerHeight - rect.top + 2 : undefined,
              width: Math.max(rect.width, 180),
            }}
          >
            {shown.map((o, i) => (
              <div
                key={o.value}
                ref={(el) => {
                  if (i === active && el) el.scrollIntoView({ block: "nearest" });
                }}
                className={cn(
                  "flex cursor-default items-center gap-2 px-2 py-[3px]",
                  i === active ? "bg-primary text-primary-foreground" : "hover:bg-hover",
                  mono && "font-mono text-[12px]",
                )}
                onPointerDown={(e) => {
                  e.preventDefault();
                  pick(o.value);
                }}
                onPointerEnter={() => setActive(i)}
              >
                <span className="truncate">{o.value}</span>
                {o.hint && (
                  <span className={cn("ml-auto shrink-0 font-sans text-[10.5px]", i === active ? "text-primary-foreground/80" : "text-faint-foreground")}>
                    {o.hint}
                  </span>
                )}
              </div>
            ))}
          </div>,
          document.body,
        )}
    </div>
  );
}

/** Columns in order, as chips; `+` adds one of the others. */
export function ColumnPicker({
  columns,
  value,
  onChange,
  placeholder = tr("design.chooseColumns"),
}: {
  columns: Column[];
  value: string[];
  onChange: (ids: string[]) => void;
  placeholder?: string;
}) {
  const rest = columns.filter((c) => !value.includes(c.id));
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1">
      {value.map((id) => {
        const c = columns.find((x) => x.id === id);
        return (
          <span key={id} className="inline-flex h-[20px] items-center gap-0.5 rounded-[4px] bg-muted pr-0.5 pl-1.5 text-[11.5px]">
            <span className={cn(!c && "text-destructive line-through")}>{c?.name || tr("design.deleted")}</span>
            <button type="button" className="rounded p-px text-faint-foreground hover:text-foreground" onClick={() => onChange(value.filter((v) => v !== id))}>
              <X className="size-3" />
            </button>
          </span>
        );
      })}
      {rest.length > 0 && (
        <select
          value=""
          className="h-[20px] max-w-[110px] rounded-[4px] border border-dashed border-border bg-transparent px-1 text-[11.5px] text-muted-foreground outline-none hover:border-border-strong"
          onChange={(e) => e.target.value && onChange([...value, e.target.value])}
        >
          <option value="">{value.length ? tr("design.column") : placeholder}</option>
          {rest.map((c) => (
            <option key={c.id} value={c.id}>
              {c.name || tr("design.unnamed")}
            </option>
          ))}
        </select>
      )}
    </div>
  );
}

export function Check({
  checked,
  onChange,
  disabled,
  title,
  label,
}: {
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  title?: string;
  label?: ReactNode;
}) {
  return (
    <label className={cn("inline-flex items-center gap-1.5 text-[12.5px]", disabled ? "opacity-45" : "cursor-default")} title={title}>
      <input type="checkbox" className="size-3.5 accent-primary" checked={checked} disabled={disabled} onChange={(e) => onChange(e.target.checked)} />
      {label}
    </label>
  );
}

export function Select({
  value,
  onChange,
  options,
  className,
  disabled,
  title,
}: {
  value: string;
  onChange: (v: string) => void;
  options: { value: string; label: string }[];
  className?: string;
  disabled?: boolean;
  title?: string;
}) {
  return (
    <select
      value={value}
      disabled={disabled}
      title={title}
      onChange={(e) => onChange(e.target.value)}
      className={cn(
        "h-[24px] min-w-0 rounded-[4px] border border-transparent bg-transparent px-1 text-[12.5px] outline-none hover:border-border focus:border-primary/60 disabled:opacity-50",
        className,
      )}
    >
      {options.map((o) => (
        <option key={o.value} value={o.value}>
          {o.label}
        </option>
      ))}
    </select>
  );
}

/** Label + control row of the detail panels. */
export function Field({ label, children, hint, wide }: { label: string; children: ReactNode; hint?: ReactNode; wide?: boolean }) {
  return (
    <div className={cn("flex min-w-0 flex-col gap-1", wide && "col-span-2")}>
      <span className="text-[11px] text-muted-foreground">{label}</span>
      {children}
      {hint && <span className="text-[11px] leading-snug text-faint-foreground">{hint}</span>}
    </div>
  );
}

export function AddButton({ label, onClick, shortcut, disabled }: { label: string; onClick: () => void; shortcut?: string; disabled?: boolean }) {
  return (
    <button
      type="button"
      disabled={disabled}
      onClick={onClick}
      title={shortcut ? `${label} (${shortcut})` : label}
      className="inline-flex h-6 items-center gap-1 rounded-md px-2 text-xs text-foreground/80 hover:bg-hover hover:text-foreground disabled:opacity-45"
    >
      <Plus className="size-3.5" />
      {label}
    </button>
  );
}

/** Empty state of a list section. */
export function Empty({ children }: { children: ReactNode }) {
  return <div className="px-4 py-6 text-center text-[12.5px] text-faint-foreground">{children}</div>;
}
