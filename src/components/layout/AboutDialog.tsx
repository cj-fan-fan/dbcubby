// Windows: 关于 DBCubby (1.17.0). macOS shows its own About panel from the menu bar; Windows had
// muda's, whose labels are English whatever the interface language. This one says the same as
// the macOS panel (name, version, build), in the interface language. Loaded when first opened.
// 开源组件 (2.0.0) opens from here; on macOS it is in the 帮助 menu.
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { AppIcon } from "@/components/layout/AppIcon";
import { tr } from "@/i18n";
import { useConnections } from "@/stores/connections";
import { useUi } from "@/stores/ui";

export default function AboutDialog() {
  const open = useUi((s) => s.aboutOpen);
  const close = () => useUi.getState().setAboutOpen(false);
  const info = useConnections((s) => s.appInfo);
  const name = info?.name ?? "DBCubby";
  return (
    <Dialog open={open} onOpenChange={(o) => !o && close()}>
      <DialogContent className="max-w-[340px]" data-testid="about-dialog">
        <div className="flex flex-col items-center gap-1 px-5 pt-5 text-center">
          <AppIcon />
          <DialogTitle className="text-[15px]">{name}</DialogTitle>
          <DialogDescription className="selectable flex flex-col gap-0.5 text-[12.5px] text-muted-foreground">
            <span>{tr("win.aboutVersion", { version: info?.version ?? "" })}</span>
            <span>{tr("win.aboutBuild", { build: info?.build ?? "" })}</span>
          </DialogDescription>
        </div>
        <DialogFooter>
          <Button
            variant="secondary"
            onClick={() => {
              close();
              useUi.getState().setLicensesOpen(true);
            }}
          >
            {tr("licenses.title")}
          </Button>
          <Button autoFocus onClick={close}>
            {tr("common.close")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
