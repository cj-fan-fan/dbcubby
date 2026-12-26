import { AlertTriangle, Loader2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { MongoEditor, type MongoEditorHandle } from "@/components/editor/MongoEditor";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { toDbError } from "@/lib/api";
import { registerModalRunHandler, runCommand } from "@/lib/commands";
import type { DbError } from "@/lib/types";
import { tr } from "@/i18n";

export interface DocEditorTarget {
  title: string;
  /** Pretty Extended JSON to start from. */
  text: string;
  /** Saves the edited text; throw a DbError to keep the dialog open with the message. */
  save: (text: string) => Promise<void>;
  /** Text under the title (default: what can be written, ⌘↵ saves). */
  description?: string;
  /** The button that saves (default 保存). */
  confirmLabel?: string;
  /** Only looking: no save button, and why. */
  readOnly?: string | null;
}

/** Edits one document as Extended JSON (shell helpers like ObjectId("…") work too). */
export function DocEditorDialog({ target, onClose }: { target: DocEditorTarget | null; onClose: () => void }) {
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && onClose()}>
      {target && <EditorBody key={target.title + target.text} target={target} onClose={onClose} />}
    </Dialog>
  );
}

function EditorBody({ target, onClose }: { target: DocEditorTarget; onClose: () => void }) {
  const editor = useRef<MongoEditorHandle>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<DbError | null>(null);
  const [errorAt, setErrorAt] = useState<string | null>(null);
  const errorShown = useRef(false);

  const busy = useRef(false);

  const save = async () => {
    if (busy.current || target.readOnly) return;
    busy.current = true;
    const text = editor.current?.getText() ?? target.text;
    setSaving(true);
    setError(null);
    try {
      await target.save(text);
      onClose();
    } catch (e) {
      const err = toDbError(e);
      setError(err);
      setErrorAt(err.position ? lineCol(text, err.position - 1) : null);
      errorShown.current = true;
      if (err.position) editor.current?.revealError(err.position - 1, true);
    } finally {
      busy.current = false;
      setSaving(false);
    }
  };

  // ⌘↵ may reach the editor or the native menu first; both end up here once.
  const saveRef = useRef(save);
  saveRef.current = save;
  useEffect(() => registerModalRunHandler(() => void saveRef.current()), []);

  return (
    <DialogContent className="flex h-[min(640px,82vh)] max-w-[720px] flex-col" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{target.title}</DialogTitle>
        <DialogDescription>
          {target.readOnly
            ? tr("tabs.readOnly", { readOnly: target.readOnly })
            : (target.description ??
              tr("mongo.extendedJSONRelaxedAlsoWrite", { confirmLabel: target.confirmLabel ?? tr("tabs.save") }))}
        </DialogDescription>
      </DialogHeader>
      <div className="mx-5 min-h-0 flex-1 overflow-hidden rounded-md border border-border">
        <MongoEditor
          ref={editor}
          value={target.text}
          mode="document"
          onRun={() => runCommand("run")}
          onChange={() => {
            // An error is about the text it was raised for: editing clears it.
            if (!errorShown.current) return;
            errorShown.current = false;
            setError(null);
            setErrorAt(null);
            editor.current?.revealError(null);
          }}
          autoFocus
        />
      </div>
      <div className="min-h-[34px] px-5 py-2">
        {error && (
          <div className="selectable flex items-start gap-1.5 rounded-md bg-destructive/10 px-2.5 py-1.5 text-xs break-words text-destructive">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            <span className="min-w-0">
              {errorAt && <span className="font-medium">{tr("mongo.errorAtLabel", { errorAt })}</span>}
              {error.code ? `[${error.code}] ` : ""}
              {error.message}
              {error.hint ? tr("mongo.hintInParens", { hint: error.hint }) : ""}
            </span>
          </div>
        )}
      </div>
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {target.readOnly ? tr("common.close") : tr("tabs.cancel")}
        </Button>
        {!target.readOnly && (
          <Button onClick={() => void save()} disabled={saving}>
            {saving && <Loader2 className="animate-spin" />}
            {target.confirmLabel ?? tr("tabs.save")}
          </Button>
        )}
      </DialogFooter>
    </DialogContent>
  );
}

/** "第 3 行第 5 列" for an offset into `text`. */
function lineCol(text: string, offset: number): string {
  const before = text.slice(0, Math.max(0, offset));
  const line = before.split("\n").length;
  const col = offset - (before.lastIndexOf("\n") + 1) + 1;
  return tr("mongo.lineColumn", { line, col });
}
