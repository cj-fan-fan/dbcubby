import { Star } from "lucide-react";
import { useEffect, useState } from "react";

import { Segmented } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { toDbError } from "@/lib/api";
import { chartForStatement } from "@/lib/chartState";
import { KIND_INFO } from "@/lib/colors";
import { useConnections } from "@/stores/connections";
import { favoriteFolders, useFavorites } from "@/stores/favorites";
import { type FavoriteDraft, useUi } from "@/stores/ui";
import { tr } from "@/i18n";

/** Save the current statement as a favorite, or edit one (name, folder, scope, text). */
export function FavoriteDialog() {
  const draft = useUi((s) => s.favoriteDraft);
  const close = () => useUi.getState().setFavoriteDraft(null);
  return (
    <Dialog open={!!draft} onOpenChange={(o) => !o && close()}>
      {draft && <Body key={draft.id || "new"} draft={draft} onClose={close} />}
    </Dialog>
  );
}

function Body({ draft, onClose }: { draft: FavoriteDraft; onClose: () => void }) {
  const { list, loaded, load, save } = useFavorites();
  const conn = useConnections((s) => (draft.connId ? s.configs.find((c) => c.id === draft.connId) : undefined));
  const [name, setName] = useState(draft.name);
  const [folder, setFolder] = useState(draft.folder ?? "");
  const [scope, setScope] = useState<"conn" | "global">(draft.connId ? "conn" : "global");
  const [statement, setStatement] = useState(draft.statement);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const editing = !!draft.id;

  useEffect(() => {
    if (!loaded) void load();
  }, [loaded, load]);

  const connName = conn?.name ?? draft.connName ?? "";
  const kindName = KIND_INFO[draft.kind]?.name ?? draft.kind;
  const empty = !statement.trim();

  const submit = async () => {
    if (!name.trim()) {
      setError(tr("library.giveFavoriteName"));
      return;
    }
    if (empty) return;
    setSaving(true);
    try {
      const existing = list.find((f) => f.id === draft.id);
      await save({
        id: draft.id,
        name: name.trim(),
        folder: folder.trim() || null,
        connId: scope === "conn" ? (draft.connId ?? null) : null,
        connName: scope === "conn" ? connName || null : null,
        kind: draft.kind,
        statement,
        // Editing keeps the saved chart; a new favorite takes the chart shown for this statement.
        chart: existing ? (existing.chart ?? null) : (draft.chart ?? chartForStatement(statement)),
        createdAt: existing?.createdAt ?? 0,
        updatedAt: 0,
      });
      onClose();
      // Show where it went.
      if (!editing) useUi.getState().setLibrary("favorites");
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setSaving(false);
    }
  };

  return (
    <DialogContent className="max-w-[520px]">
      <DialogHeader>
        <DialogTitle className="flex items-center gap-2">
          <Star className="size-4 fill-warning text-warning" />
          {editing ? tr("library.editFavorite") : tr("library.saveFavorites")}
        </DialogTitle>
        <DialogDescription>
          {editing ? tr("library.changeNameFolderConnectionsApplies") : tr("library.findLaterFavoritesPanelB")}
        </DialogDescription>
      </DialogHeader>
      <form
        className="grid grid-cols-[64px_1fr] items-center gap-x-3 gap-y-2.5 px-5 pb-4"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <Label className="text-right">{tr("library.name")}</Label>
        <Input
          autoFocus
          value={name}
          onChange={(e) => {
            setName(e.target.value);
            setError(null);
          }}
          onFocus={(e) => e.currentTarget.select()}
        />
        <Label className="text-right">{tr("library.folder")}</Label>
        <Input
          value={folder}
          list="favorite-folders"
          placeholder={tr("library.optionalEGDailyChecks")}
          onChange={(e) => setFolder(e.target.value)}
        />
        <datalist id="favorite-folders">
          {favoriteFolders(list).map((f) => (
            <option key={f} value={f} />
          ))}
        </datalist>
        <Label className="text-right">{tr("library.applies")}</Label>
        <div className="flex min-w-0 items-center gap-2">
          {draft.connId ? (
            <Segmented<"conn" | "global">
              value={scope}
              onChange={setScope}
              small
              options={[
                { value: "conn", label: tr("library.only", { connName }), title: tr("library.showsOnlyConnectionsFavorites") },
                { value: "global", label: tr("library.allConnections", { kindName }), title: tr("library.usableAnyConnectionSameKind") },
              ]}
            />
          ) : (
            <span className="text-xs text-muted-foreground">{tr("library.allConnections", { kindName })}</span>
          )}
        </div>
        <Label className="self-start pt-1.5 text-right">{tr("tabs.statement")}</Label>
        <textarea
          value={statement}
          onChange={(e) => setStatement(e.target.value)}
          spellCheck={false}
          rows={Math.min(10, Math.max(3, statement.split("\n").length))}
          className="selectable w-full resize-y rounded-md border border-input-border bg-input px-2 py-1.5 font-mono text-[11.5px] leading-[1.5] focus:border-primary focus:ring-[3px] focus:ring-primary/20"
          placeholder={tr("library.noStatementEditorPutCursor")}
        />
        {error && <span className="col-start-2 text-xs text-destructive">{error}</span>}
        <button type="submit" hidden />
      </form>
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={() => void submit()} disabled={saving || empty}>
          {editing ? tr("tabs.save") : tr("library.saveFavoritesTitle")}
        </Button>
      </DialogFooter>
    </DialogContent>
  );
}
