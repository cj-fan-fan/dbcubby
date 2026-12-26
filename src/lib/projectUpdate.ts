// 「从项目更新连接」: what is asked before a connection gets the settings found in a project.
// The update drops the connection, with its sessions and their transactions, so it asks what
// the connection dialog asks first: the unsaved changes, then the open transactions.
import { confirmWithOption } from "@/components/ui/confirm";
import { tr } from "@/i18n";
import { confirmDropSessions, useConnections } from "@/stores/connections";
import type { Environment } from "@/lib/types";

import { type FoundView, projectApi } from "./project";

export function envName(e: Environment) {
  return e === "prod" ? tr("project.envProd") : e === "test" ? tr("project.envTest") : tr("project.envDev");
}

/** `false`: the user kept the connection as it is; nothing was changed. */
export async function updateFromProject(scanId: string, f: Pick<FoundView, "id" | "change">): Promise<boolean> {
  const c = f.change;
  if (!c) return false;
  const to = c.environmentTo;
  // A stricter judgment is named and applied by default; keeping the old one is an
  // explicit tick (1.11.0). A looser one is never applied.
  const lines = [to ? tr("project.updateConfirmUpgrade", { from: envName(c.environmentFrom), to: envName(to) }) : tr("project.updateConfirmMessage")];
  if (to && c.manualEnvironment) lines.push(tr("project.updateConfirmManual", { env: envName(c.environmentFrom) }));
  lines.push(tr("project.updateDisconnects"));
  const { ok, checked } = await confirmWithOption({
    title: tr("project.updateConfirmTitle", { name: c.connName }),
    message: lines.join("\n\n"),
    confirmLabel: tr("project.update"),
    tone: to === "prod" ? "prod" : "default",
    checkbox: to
      ? { label: tr("project.updateKeepEnv", { env: envName(c.environmentFrom) }), warning: tr("project.updateKeepEnvWarning") }
      : undefined,
  });
  if (!ok) return false;
  if (!(await confirmDropSessions(c.connId, tr("project.updatingConnection")))) return false;
  await projectApi.update(scanId, [f.id], [c.connId], to && checked ? [c.connId] : []);
  await useConnections.getState().reloadConfigs();
  return true;
}
