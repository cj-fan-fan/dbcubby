// Updating a connection from a project drops its sessions: unsaved changes and transactions are
// asked about before, as when the connection dialog saves. (The dialog used to call the
// backend right away, which rolled the transaction back without a word.)
import { beforeEach, expect, it, vi } from "vitest";

const steps: string[] = [];
let confirmed = { ok: true, checked: false };
let tx: "commit" | "rollback" | "cancel" = "rollback";
let unsaved: "save" | "discard" | "cancel" = "discard";
let message = "";

vi.mock("@/components/ui/confirm", () => ({
  confirmAction: async () => true,
  confirmWithOption: async (o: { message: string }) => {
    message = o.message;
    return confirmed;
  },
}));
vi.mock("@/components/tabs/TxChoiceDialog", () => ({ chooseTxEnd: async (action: string) => (steps.push(`tx? ${action}`), tx) }));
vi.mock("@/components/tabs/UnsavedDialog", () => ({ chooseUnsaved: async (action: string) => (steps.push(`unsaved? ${action}`), unsaved) }));
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string, args: { commit?: boolean; connIds?: string[] }) => {
    if (cmd === "project_update") steps.push(`update ${args.connIds}`);
    if (cmd === "tx_end") {
      steps.push(args.commit ? "commit" : "rollback");
      return { tx: { status: "idle", statements: 0, startedAt: null }, rolledBack: false };
    }
    return cmd === "list_connections" ? [{ id: "c1", name: "shop", kind: "postgres", environment: "dev", host: "h" }] : null;
  },
}));

const change = { connId: "c1", connName: "shop", addressChanged: true, passwordChanged: false, environmentFrom: "dev", environmentTo: null, manualEnvironment: false } as const;

beforeEach(async () => {
  const { useTabs } = await import("@/stores/tabs");
  const base = { connId: "c1", sessionId: "s1", error: null, title: "t", commitMode: "manual", resultEdits: [], results: [], running: false, saving: false, txBusy: false };
  useTabs.setState({
    tabs: [
      { ...base, id: "q", kind: "query", database: "d", tx: { status: "active", statements: 2, startedAt: 1 } },
      { ...base, id: "t", kind: "table", table: { database: "d", schema: null, name: "t" }, tx: null, undo: [], redo: [], edits: { updates: {}, inserts: [], deletes: { a: [] } } },
      { ...base, id: "o", kind: "query", connId: "other", database: "d", tx: { status: "active", statements: 1, startedAt: 1 } },
    ] as never,
  });
  steps.length = 0;
  confirmed = { ok: true, checked: false };
  tx = "rollback";
  unsaved = "discard";
});

const update = async () => (await import("./projectUpdate")).updateFromProject("scan", { id: "f", change });

it("asks about unsaved changes and the transaction, then updates", async () => {
  expect(await update()).toBe(true);
  expect(steps).toEqual(["unsaved? 从项目更新连接", "tx? 从项目更新连接", "rollback", "update c1"]);
  expect(message).toMatch(/断开.*没提交的事务会回滚/);
});

it.each(["confirm", "unsaved", "tx"])("nothing is updated when the user cancels (%s)", async (at) => {
  if (at === "confirm") confirmed = { ok: false, checked: false };
  if (at === "unsaved") unsaved = "cancel";
  if (at === "tx") tx = "cancel";
  expect(await update()).toBe(false);
  expect(steps.filter((s) => s.startsWith("update") || s === "rollback")).toEqual([]);
});
