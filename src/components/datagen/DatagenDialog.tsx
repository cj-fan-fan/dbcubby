// 生成测试数据: the dialog for tables (MySQL / PostgreSQL / SQLite), a MongoDB collection or a
// Redis database. Loaded the first time it opens (TransferHost).
import { Dialog } from "@/components/ui/dialog";
import { useTransfers } from "@/stores/transfers";

import { MongoDatagen, RedisDatagen } from "./DocKeyDatagen";
import { SqlDatagen } from "./SqlDatagen";

export function DatagenDialog() {
  const target = useTransfers((s) => s.datagenTarget);
  const close = () => useTransfers.getState().openDatagen(null);
  const key = JSON.stringify(target);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target?.kind === "sql" && <SqlDatagen key={key} target={target} onClose={close} />}
      {target?.kind === "mongo" && <MongoDatagen key={key} target={target} onClose={close} />}
      {target?.kind === "redis" && <RedisDatagen key={key} target={target} onClose={close} />}
    </Dialog>
  );
}
