import { KeyRound } from "lucide-react";
import { useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { useConnections } from "@/stores/connections";
import { tr } from "@/i18n";

/** Asks for the password of a profile that does not keep it in the keychain. */
export function PasswordPrompt() {
  const prompt = useConnections((s) => s.passwordPrompt);
  const cfg = useConnections((s) => s.configs.find((c) => c.id === prompt?.id));
  const [value, setValue] = useState("");

  const finish = (pw: string | null) => {
    prompt?.resolve(pw);
    setValue("");
  };

  return (
    <Dialog open={!!prompt} onOpenChange={(o) => !o && finish(null)}>
      <DialogContent className="max-w-sm" hideClose>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <KeyRound className="size-4 text-muted-foreground" />
            {tr("conn.enterPassword")}</DialogTitle>
          <DialogDescription>
            {tr("conn.connectingPasswordOnlyKeptMemory", { name: cfg?.name, user: cfg?.user ?? "", host: cfg?.host ?? "" })}</DialogDescription>
        </DialogHeader>
        <form
          className="px-5 pb-4"
          onSubmit={(e) => {
            e.preventDefault();
            finish(value);
          }}
        >
          <Input type="password" autoFocus value={value} onChange={(e) => setValue(e.target.value)} />
        </form>
        <DialogFooter>
          <Button variant="secondary" onClick={() => finish(null)}>
            {tr("tabs.cancel")}</Button>
          <Button onClick={() => finish(value)}>{tr("sidebar.connect")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
