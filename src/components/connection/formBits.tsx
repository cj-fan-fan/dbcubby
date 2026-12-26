// Small form controls shared by the connection dialog's tabs.
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { AlertTriangle, Check, FolderOpen, Info, Loader2, X } from "lucide-react";
import { useEffect, useRef } from "react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { cn } from "@/lib/utils";
import { WINDOWS } from "@/lib/platform";
import { homeDir } from "@tauri-apps/api/path";
import { tr } from "@/i18n";

export function Segmented<T extends string>({
  value,
  onChange,
  options,
  danger,
  small,
}: {
  value: T;
  onChange: (v: T) => void;
  options: { value: T; label: string; title?: string }[];
  danger?: T;
  small?: boolean;
}) {
  return (
    <div className="inline-flex h-7 w-fit rounded-md border border-input-border bg-muted p-0.5">
      {options.map((o) => (
        <button
          type="button"
          key={o.value}
          title={o.title}
          onClick={() => onChange(o.value)}
          className={cn(
            "rounded-[5px] text-xs whitespace-nowrap text-muted-foreground",
            small ? "px-2 text-[11.5px]" : "px-3",
            value === o.value && "bg-input text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]",
            value === o.value && danger === o.value && "bg-prod text-white",
          )}
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

/** On/off switch. */
export function Toggle({
  checked,
  onChange,
  label,
  id,
}: {
  checked: boolean;
  onChange: (v: boolean) => void;
  label?: string;
  id?: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      id={id}
      aria-checked={checked}
      aria-label={label}
      onClick={() => onChange(!checked)}
      className={cn(
        "relative inline-flex h-[18px] w-[30px] shrink-0 items-center rounded-full border transition-colors",
        checked ? "border-primary bg-primary" : "border-input-border bg-muted",
      )}
    >
      <span
        className={cn(
          "absolute size-[14px] rounded-full bg-white shadow-[0_0.5px_2px_rgba(0,0,0,0.3)] transition-[left]",
          checked ? "left-[13px]" : "left-[1px]",
        )}
      />
    </button>
  );
}

/** A path field with a "choose…" button (system file picker). Only the path is kept. */
export function FileField({
  value,
  onChange,
  placeholder,
  title,
  filters,
  defaultPath,
}: {
  value: string | null | undefined;
  onChange: (path: string | null) => void;
  placeholder?: string;
  title: string;
  filters?: { name: string; extensions: string[] }[];
  defaultPath?: string;
}) {
  const ref = useRef<HTMLInputElement>(null);
  // Long paths: show the file name (the end) unless the field is being edited.
  useEffect(() => {
    const el = ref.current;
    if (el && document.activeElement !== el) el.scrollLeft = el.scrollWidth;
  }, [value]);
  const choose = async () => {
    // Windows' dialog knows no `~`.
    const from = WINDOWS && defaultPath?.startsWith("~/") ? `${await homeDir()}\\${defaultPath.slice(2)}` : defaultPath;
    const path = await openFileDialog({ multiple: false, directory: false, title, filters, defaultPath: from });
    if (typeof path === "string") onChange(path);
  };
  return (
    <div className="flex gap-1.5">
      <Input
        ref={ref}
        value={value ?? ""}
        placeholder={placeholder}
        title={value ?? undefined}
        onChange={(e) => onChange(e.target.value || null)}
        onBlur={(e) => {
          const el = e.currentTarget;
          requestAnimationFrame(() => (el.scrollLeft = el.scrollWidth));
        }}
        className="font-mono text-xs"
      />
      {value && (
        <button
          type="button"
          title={tr("sidebar.clear")}
          onClick={() => onChange(null)}
          className="shrink-0 rounded-md px-1 text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <X className="size-3.5" />
        </button>
      )}
      <Button type="button" variant="secondary" className="shrink-0" onClick={() => void choose()}>
        <FolderOpen />
        {tr("conn.choose")}</Button>
    </div>
  );
}

/** Password / passphrase field. `stored`: a value is saved; empty input keeps it. */
export function SecretField({
  value,
  touched,
  onChange,
  stored,
  placeholder,
}: {
  value: string;
  touched: boolean;
  onChange: (v: string) => void;
  stored: boolean;
  placeholder?: string;
}) {
  return (
    <Input
      type="password"
      value={value}
      placeholder={stored && !touched ? tr("conn.savedLeaveEmptyKeep") : placeholder}
      onChange={(e) => onChange(e.target.value)}
    />
  );
}

export function Row({ label, children, top }: { label: React.ReactNode; children: React.ReactNode; top?: boolean }) {
  return (
    <>
      <Label className={cn("text-right", top && "self-start pt-1.5")}>{label}</Label>
      <div className="min-w-0">{children}</div>
    </>
  );
}

export function Hint({ tone = "muted", children }: { tone?: "muted" | "warning" | "danger"; children: React.ReactNode }) {
  return (
    <span
      className={cn(
        "flex items-start gap-1 text-xs leading-snug",
        tone === "muted" && "text-muted-foreground",
        tone === "warning" && "text-warning",
        tone === "danger" && "font-medium text-destructive",
      )}
    >
      {tone === "danger" || tone === "warning" ? (
        <AlertTriangle className="mt-px size-3.5 shrink-0" />
      ) : (
        <Info className="mt-px size-3.5 shrink-0 opacity-70" />
      )}
      <span className="min-w-0">{children}</span>
    </span>
  );
}

export function Notice({ tone, text }: { tone: "ok" | "error" | "muted"; text: string }) {
  return (
    <div
      className={cn(
        "selectable flex items-start gap-1.5 rounded-md px-2.5 py-1.5 text-xs break-words",
        tone === "ok" && "bg-success/10 text-success",
        tone === "error" && "bg-destructive/10 text-destructive",
        tone === "muted" && "bg-muted text-muted-foreground",
      )}
    >
      {tone === "ok" ? (
        <Check className="mt-px size-3.5 shrink-0" />
      ) : tone === "error" ? (
        <AlertTriangle className="mt-px size-3.5 shrink-0" />
      ) : (
        <Loader2 className="mt-px size-3.5 shrink-0 animate-spin" />
      )}
      <span className="min-w-0">{text}</span>
    </div>
  );
}

export const PEM_FILTERS = [
  { get name() { return tr("conn.certificatesKeysPEM"); }, extensions: ["pem", "crt", "cer", "key", "ca"] },
  { get name() { return tr("conn.allFiles"); }, extensions: ["*"] },
];

/** `/Users/<me>/…` → `~/…` (Windows: `C:\\Users\\<me>` → `%USERPROFILE%`) for display (shorter, and the account name stays off screen). */
export function tildePath(path: string) {
  if (WINDOWS) return path.replace(/^[A-Za-z]:\\Users\\[^\\]+(?=\\|$)/i, "%USERPROFILE%");
  return path.replace(/^\/Users\/[^/]+(?=\/|$)/, "~");
}
