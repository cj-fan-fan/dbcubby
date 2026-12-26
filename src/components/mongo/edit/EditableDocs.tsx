// Editing documents in place (loaded on demand): the table and JSON views with pending
// edits, the toolbar part (new document, add field, undo… save) and the banner of a save
// that failed or ran into someone else's change.
import { AlertTriangle, CopyPlus, Crosshair, ListPlus, Pencil, Plus, RefreshCw, Trash2, Undo2, Zap } from "lucide-react";
import { useCallback, useEffect, useMemo } from "react";
import { create } from "zustand";

import { Banner, DismissButton } from "@/components/tabs/TxControls";
import { EditActions } from "@/components/tabs/EditActions";
import { Button } from "@/components/ui/button";
import { promptText } from "@/components/ui/confirm";
import { api } from "@/lib/api";
import { SHORTCUT_LABELS, tabActions } from "@/lib/commands";
import {
  addDocs,
  deleteDocs,
  docEditCount,
  type DocEdits,
  editedDoc,
  idKey,
  NO_DOC_EDITS,
  replaceDoc,
  replaceInsert,
  revertDocs,
  undeleteDocs,
} from "@/lib/docEdit";
import { compact, type JVal, parseJson, prettyJson, preview } from "@/lib/ejson";
import type { DbError, DocSource, SortSpec } from "@/lib/types";
import {
  type DocHost,
  registerDocHost,
  discardDocs,
  dismissDocError,
  editDocs,
  ensureList,
  forceSaveDoc,
  listMoved,
  previewDocs,
  redoDocs,
  refreshConflictDoc,
  saveDocs,
  undoDocs,
  useDocEdits,
} from "@/stores/docEdits";
import { useTabs } from "@/stores/tabs";
import { useConnections } from "@/stores/connections";
import { useUi } from "@/stores/ui";

import { DocEditorDialog, type DocEditorTarget } from "../DocEditorDialog";
import { type DocMark, DocsJson } from "../DocsView";
import { DocEditGrid, type JsonTarget } from "./DocEditGrid";
import { tr } from "@/i18n";

// The JSON editor and the fields added with 增加字段, per list (the toolbar and the body
// are in different parts of the view).
const useLocal = create<{ dialog: DocEditorTarget | null; extra: Record<string, string[]> }>(() => ({
  dialog: null,
  extra: {},
}));
const NO_FIELDS: string[] = [];


function invalid(message: string): DbError {
  return { kind: "query", message };
}

/** Shell / Extended JSON text → a value; errors keep their position for the editor. */
async function normalize(text: string, document: boolean): Promise<JVal> {
  return parseJson(await api.mongoNormalize(text, document));
}

/** The list's documents were read elsewhere than where the connection leads now: says so. */
function moved(listKey: string): boolean {
  const why = listMoved(listKey);
  if (why) useUi.getState().showHint(why);
  return !!why;
}

function openNewDoc(listKey: string) {
  if (moved(listKey)) return;
  useLocal.setState({
    dialog: {
      title: tr("mongo.newDocumentTitle"),
      text: "{\n  \n}",
      confirmLabel: tr("mongo.addAction"),
      description: tr("mongo.applyNote", { action: tr("mongo.addAction") }) + tr("mongo.serverGeneratesId"),
      save: async (text) => {
        const doc = await normalize(text, true);
        if (doc.t !== "obj") throw invalid(tr("mongo.documentMustObject"));
        editDocs(listKey, (e) => addDocs(e, [doc]).edits);
      },
    },
  });
}

/** The whole document `i` (loaded, or new after the loaded ones) in the JSON editor. */
function openDocEditor(listKey: string, docs: string[], shown: JVal[], loaded: number, edits: DocEdits, i: number) {
  const doc = shown[i];
  if (!doc || moved(listKey)) return;
  const isNew = i >= loaded;
  useLocal.setState({
    dialog: {
      title: isNew ? tr("mongo.editNewDocument") : tr("mongo.editDocument", { preview: preview(doc.t === "obj" ? (doc.entries.find(([k]) => k === "_id")?.[1] ?? doc) : doc, 60) }),
      text: prettyJson(compact(doc)),
      confirmLabel: tr("mongo.applyAction"),
      description: tr("mongo.applyNote", { action: tr("mongo.applyAction") }),
      save: async (text) => {
        const next = await normalize(text, true);
        try {
          if (isNew) editDocs(listKey, (e) => replaceInsert(e, edits.inserts[i - loaded].id, next));
          else editDocs(listKey, (e) => replaceDoc(e, docs[i], next));
        } catch (err) {
          throw invalid((err as Error).message);
        }
      },
    },
  });
}

function shownOf(parsed: JVal[], edits: DocEdits): JVal[] {
  return [
    ...parsed.map((d) => {
      const id = idKey(d);
      return id !== null ? editedDoc(d, edits.updates[id]) : d;
    }),
    ...edits.inserts.map((x) => x.doc),
  ];
}

/** Loaded documents with their pending edits applied, then the new ones. */
function useShown(parsed: JVal[], edits: DocEdits) {
  const ids = useMemo(() => parsed.map((d) => idKey(d)), [parsed]);
  const shown = useMemo(
    () => [
      ...parsed.map((d, i) => (ids[i] !== null ? editedDoc(d, edits.updates[ids[i]!]) : d)),
      ...edits.inserts.map((x) => x.doc),
    ],
    [parsed, ids, edits],
  );
  return { ids, shown };
}

export interface EditableDocsProps {
  listKey: string;
  tabId: string;
  source: DocSource;
  /** Documents as loaded, and parsed. */
  docs: string[];
  parsed: JVal[];
  mode: "table" | "json";
  rowOffset?: number;
  sort?: SortSpec | null;
  onSort?: (column: string) => void;
  /** Where the documents live, when not in a query tab's result (collection page). */
  host?: DocHost;
}

/** The documents with their pending edits, editable. */
export function EditableDocs({ listKey, tabId, source, docs, parsed, mode, rowOffset = 0, sort, onSort, host }: EditableDocsProps) {
  useEffect(() => ensureList(listKey, tabId, source), [listKey, tabId, source]);
  useEffect(() => (host ? registerDocHost(listKey, host) : undefined), [listKey, host]);
  const list = useDocEdits((s) => s.lists[listKey]);
  const edits = list?.edits ?? NO_DOC_EDITS;
  const extra = useLocal((s) => s.extra[listKey] ?? NO_FIELDS);
  const dialog = useLocal((s) => s.dialog);
  const onEdit = useCallback((fn: (e: DocEdits) => DocEdits) => editDocs(listKey, fn), [listKey]);

  // Re-reads when the connection's place (or the tab's) changes.
  const connId = useTabs((s) => s.tabs.find((t) => t.id === tabId)?.connId);
  const now = useConnections((s) => (connId ? s.places[connId] : undefined));
  const frozen = useTabs(() => listMoved(listKey, now));

  const onOpenJson = useCallback((t: JsonTarget) => {
    useLocal.setState({
      dialog: {
        title: t.title,
        text: t.text ?? (t.value ? prettyJson(compact(t.value)) : ""),
        confirmLabel: tr("mongo.applyAction"),
        description: tr("mongo.applyNote", { action: tr("mongo.applyAction") }),
        readOnly: t.readOnly ?? null,
        save: async (text) => t.apply(await normalize(text, false)),
      },
    });
  }, []);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <DocSaveBanner listKey={listKey} />
      <div className="relative min-h-0 flex-1">
        {mode === "table" ? (
          <DocEditGrid
            tabId={tabId}
            docs={docs}
            parsed={parsed}
            edits={edits}
            saving={!!list?.saving}
            failed={list?.saveError?.ref ?? null}
            onEdit={onEdit}
            extraFields={extra}
            rowOffset={rowOffset}
            sort={sort}
            onSort={onSort}
            onOpenJson={onOpenJson}
            frozen={frozen}
            onEditDoc={(row) => openDocEditor(listKey, docs, shownOf(parsed, edits), parsed.length, edits, row)}
          />
        ) : (
          <JsonCards listKey={listKey} docs={docs} parsed={parsed} edits={edits} saving={!!list?.saving} rowOffset={rowOffset} />
        )}
      </div>
      <DocEditorDialog target={dialog} onClose={() => useLocal.setState({ dialog: null })} />
    </div>
  );
}

/** JSON view: one card per document (edited version), whole-document editing. */
function JsonCards({
  listKey,
  docs,
  parsed,
  edits,
  saving,
  rowOffset,
}: {
  listKey: string;
  docs: string[];
  parsed: JVal[];
  edits: DocEdits;
  saving: boolean;
  rowOffset: number;
}) {
  const { ids, shown } = useShown(parsed, edits);
  const loaded = parsed.length;
  const mark = (i: number): DocMark | null => {
    if (i >= loaded) return "added";
    const id = ids[i];
    if (id === null) return null;
    if (id in edits.deletes) return "deleted";
    return id in edits.updates ? "modified" : null;
  };

  const edit = (i: number) => openDocEditor(listKey, docs, shown, loaded, edits, i);

  const duplicate = (i: number) => {
    const doc = shown[i];
    if (doc.t !== "obj") return;
    editDocs(listKey, (e) => addDocs(e, [{ t: "obj", entries: doc.entries.filter(([k]) => k !== "_id") }]).edits);
  };

  const toggleDelete = (i: number) => {
    if (i >= loaded) return editDocs(listKey, (e) => revertDocs(e, [edits.inserts[i - loaded].id]));
    const id = ids[i];
    if (id === null) return;
    editDocs(listKey, (e) => (id in e.deletes ? undeleteDocs(e, [id]) : deleteDocs(e, [docs[i]])));
  };

  const revert = (i: number) => {
    const id = i >= loaded ? edits.inserts[i - loaded].id : ids[i];
    if (id) editDocs(listKey, (e) => revertDocs(e, [id]));
  };

  return (
    <DocsJson
      docs={shown}
      rowOffset={rowOffset}
      marks={mark}
      actions={(i) => {
        const m = mark(i);
        const editable = !saving && (i >= loaded || ids[i] !== null);
        if (!editable) return null;
        return (
          <>
            {m !== "deleted" && (
              <Button variant="ghost" size="icon-sm" title={tr("mongo.editKeptPending")} onClick={() => edit(i)}>
                <Pencil />
              </Button>
            )}
            <Button variant="ghost" size="icon-sm" title={tr("mongo.duplicateNewDocumentWithoutId")} onClick={() => duplicate(i)}>
              <CopyPlus />
            </Button>
            <Button
              variant="ghost"
              size="icon-sm"
              title={m === "deleted" ? tr("mongo.restore") : tr("mongo.deleteKeptPending")}
              onClick={() => toggleDelete(i)}
            >
              {m === "deleted" ? <Undo2 /> : <Trash2 />}
            </Button>
            {m === "modified" && (
              <Button variant="ghost" size="icon-sm" title={tr("mongo.revertChangesTitle")} onClick={() => revert(i)}>
                <Undo2 />
              </Button>
            )}
          </>
        );
      }}
    />
  );
}

/** Toolbar part: new document, add field (table), undo / redo, count, preview, discard, save. */
export function DocEditToolbar({ listKey, tabId, mode, busy }: { listKey: string; tabId: string; mode: "table" | "json"; busy: boolean }) {
  const list = useDocEdits((s) => s.lists[listKey]);
  const count = list ? docEditCount(list.edits) : 0;
  const saving = !!list?.saving;
  const connId = useTabs((s) => s.tabs.find((t) => t.id === tabId)?.connId);
  const now = useConnections((s) => (connId ? s.places[connId] : undefined));
  const blocked = useTabs(() => listMoved(listKey, now));
  const addField = async () => {
    const name = await promptText({
      title: tr("mongo.addField"),
      confirmLabel: tr("mongo.addField"),
      message: tr("mongo.addsColumnFillValueChoose"),
      label: tr("mongo.fieldName"),
      placeholder: tr("mongo.eGStatus"),
      mono: true,
      validate: (v) =>
        !v.trim()
          ? tr("mongo.enterFieldName")
          : v.includes(".") || v.startsWith("$")
            ? tr("mongo.fieldNamesCantContainStart")
            : null,
    });
    if (!name) return;
    const key = name.trim();
    useLocal.setState((s) => ({ extra: { ...s.extra, [listKey]: [...(s.extra[listKey] ?? []).filter((f) => f !== key), key] } }));
  };
  return (
    <>
      <Button
        variant="ghost"
        size="icon-sm"
        blocked={blocked}
        disabled={busy || saving}
        onClick={() => (mode === "table" ? tabActions(tabId)?.table?.command("add_row") : openNewDoc(listKey))}
        title={tr("mongo.newDocumentAdd", { add_row: SHORTCUT_LABELS.add_row })}
      >
        <Plus />
      </Button>
      {mode === "table" && (
        <Button variant="ghost" size="icon-sm" blocked={blocked} disabled={busy || saving} onClick={() => void addField()} title={tr("mongo.addFieldColumn")}>
          <ListPlus />
        </Button>
      )}
      <EditActions
        mongo
        busy={busy || saving}
        saving={saving}
        count={count}
        canUndo={(list?.undo.length ?? 0) > 0}
        canRedo={(list?.redo.length ?? 0) > 0}
        manual={false}
        onUndo={() => undoDocs(listKey)}
        onRedo={() => redoDocs(listKey)}
        onPreview={() => void previewDocs(listKey)}
        onDiscard={() => discardDocs(listKey)}
        onSave={() => void saveDocs(listKey)}
        blocked={blocked}
      />
    </>
  );
}

/** A save that failed: what took effect, and for a conflict 刷新 / 强制覆盖. */
function DocSaveBanner({ listKey }: { listKey: string }) {
  const err = useDocEdits((s) => s.lists[listKey]?.saveError ?? null);
  const tabId = useDocEdits((s) => s.lists[listKey]?.tabId);
  if (!err) return null;
  const ref = err.ref;
  const conflict = err.code === "DOC_CONFLICT";
  return (
    <Banner tone={conflict ? "warning" : "error"} icon={<AlertTriangle />}>
      <span className="min-w-0 py-0.5 leading-relaxed">
        <b className="font-semibold">{conflict ? tr("mongo.documentWasChangedSomeoneElse") : tr("mongo.saveFailed")}</b>
        {err.appliedCount > 0
          ? tr("mongo.firstWereSavedTheresNo", { appliedCount: err.appliedCount })
          : tr("mongo.noChangesWereWrittenAll")}
        <br />
        {err.row && <span className="font-medium">{tr("mongo.rowLabel", { row: err.row })}</span>}
        <span className="selectable">
          {err.code && !err.code.startsWith("DOC_") ? `[${err.code}] ` : ""}
          {err.message}
        </span>
        {err.hint && <span className="text-muted-foreground"> {err.hint}</span>}
      </span>
      <span className="ml-auto flex shrink-0 items-center gap-1.5">
        {conflict && ref && (
          <>
            <Button size="sm" variant="secondary" onClick={() => refreshConflictDoc(listKey, ref)} title={tr("mongo.discardDocumentsChangesZBrings")}>
              <RefreshCw />
              {tr("sidebar.refresh")}</Button>
            <Button size="sm" variant="destructive" onClick={() => void forceSaveDoc(listKey, ref)} title={tr("mongo.ignoreOtherChangesWriteOnly")}>
              <Zap />
              {tr("mongo.forceOverwrite")}</Button>
          </>
        )}
        {ref && tabId && (
          <Button size="sm" variant="ghost" onClick={() => tabActions(tabId)?.table?.locate(ref as never)} title={tr("mongo.scrollFailedDocument")}>
            <Crosshair />
            {tr("mongo.locate")}</Button>
        )}
      </span>
      <DismissButton onClick={() => dismissDocError(listKey)} />
    </Banner>
  );
}
