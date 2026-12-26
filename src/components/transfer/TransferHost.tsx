// Everything import / export: event listeners, the job panel and the dialogs.
import { lazy, Suspense, useEffect, useState } from "react";

import { useTransfers } from "@/stores/transfers";

// The panel and dialogs load the first time they are needed (keeps the startup bundle small).
const TransferPanel = lazy(() => import("./TransferPanel").then((m) => ({ default: m.TransferPanel })));
const SqlErrorQuestion = lazy(() => import("./TransferPanel").then((m) => ({ default: m.SqlErrorQuestion })));
const ExportDialog = lazy(() => import("./ExportDialog").then((m) => ({ default: m.ExportDialog })));
const DumpDialog = lazy(() => import("./DumpDialog").then((m) => ({ default: m.DumpDialog })));
const ImportWizard = lazy(() => import("./ImportWizard").then((m) => ({ default: m.ImportWizard })));
const SqlFileDialog = lazy(() => import("./SqlFileDialog").then((m) => ({ default: m.SqlFileDialog })));
const RedisExportDialog = lazy(() =>
  import("@/components/redis/RedisTransferDialogs").then((m) => ({ default: m.RedisExportDialog })),
);
const DatagenDialog = lazy(() => import("@/components/datagen/DatagenDialog").then((m) => ({ default: m.DatagenDialog })));
const RedisImportDialog = lazy(() =>
  import("@/components/redis/RedisTransferDialogs").then((m) => ({ default: m.RedisImportDialog })),
);

/** True from the first time `on` is true (the dialog then stays mounted for its animations). */
function useOnce(on: boolean) {
  const [seen, setSeen] = useState(on);
  if (on && !seen) setSeen(true);
  return seen || on;
}

export function TransferHost() {
  useEffect(() => useTransfers.getState().init(), []);
  const exportOn = useOnce(useTransfers((s) => !!s.exportTarget));
  const dumpOn = useOnce(useTransfers((s) => !!s.dumpTarget));
  const importOn = useOnce(useTransfers((s) => !!s.importTarget));
  const sqlFileOn = useOnce(useTransfers((s) => !!s.sqlFileTarget));
  const redisExportOn = useOnce(useTransfers((s) => !!s.redisExportTarget));
  const redisImportOn = useOnce(useTransfers((s) => !!s.redisImportTarget));
  const datagenOn = useOnce(useTransfers((s) => !!s.datagenTarget));
  const jobsOn = useOnce(useTransfers((s) => s.jobs.length > 0 || s.questions.length > 0));
  return (
    <>
      <Suspense fallback={null}>
        {jobsOn && (
          <>
            <TransferPanel />
            <SqlErrorQuestion />
          </>
        )}
        {exportOn && <ExportDialog />}
        {dumpOn && <DumpDialog />}
        {importOn && <ImportWizard />}
        {sqlFileOn && <SqlFileDialog />}
        {redisExportOn && <RedisExportDialog />}
        {redisImportOn && <RedisImportDialog />}
        {datagenOn && <DatagenDialog />}
      </Suspense>
    </>
  );
}
