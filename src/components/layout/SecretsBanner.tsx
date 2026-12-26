// Windows: the saved passwords can't be opened (the master key in Credential Manager is gone,
// or the file is damaged). Says why, and offers to start over once the user has read what that
// costs. Nothing is drawn while they open normally.
import { invoke } from "@/lib/invoke";
import { useEffect, useState } from "react";

import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { toDbError } from "@/lib/api";
import { joinSentences, tr } from "@/i18n";

interface Trouble {
  message: string;
  canStartOver: boolean;
}

export default function SecretsBanner() {
  const [trouble, setTrouble] = useState<Trouble | null>(null);
  const [note, setNote] = useState<{ bad: boolean; text: string } | null>(null);
  const check = () => invoke<Trouble | null>("secrets_trouble").then(setTrouble, () => {});
  useEffect(() => void check(), []);

  const startOver = async () => {
    const ok = await confirmAction({
      title: tr("win.startOverTitle"),
      message: joinSentences([tr("win.startOverMessage"), tr("win.startOverDetail")]),
      confirmLabel: tr("win.startOverConfirm"),
      tone: "danger",
    });
    if (!ok) return;
    try {
      const path = await invoke<string>("secrets_start_over");
      setNote({ bad: false, text: tr("win.startedOver", { path }) });
    } catch (e) {
      setNote({ bad: true, text: toDbError(e).message });
    }
    await check();
  };

  return (
    <>
      {trouble && (
        <Banner tone="error">
          <div className="flex flex-col gap-1.5">
            <div>
              <span className="mr-2 font-medium">{tr("win.troubleTitle")}</span>
              {trouble.message}
            </div>
            <div className="flex gap-1.5">
              <Button size="sm" variant="secondary" onClick={() => void check()}>
                {tr("win.retry")}
              </Button>
              {trouble.canStartOver && (
                <Button size="sm" variant="secondary" onClick={() => void startOver()}>
                  {tr("win.startOver")}
                </Button>
              )}
            </div>
          </div>
        </Banner>
      )}
      {note && (
        <Banner tone={note.bad ? "error" : "muted"} onClose={() => setNote(null)}>
          {note.text}
        </Banner>
      )}
    </>
  );
}
