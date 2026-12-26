// Kept apart from datagen.ts so the sidebar and ⌘K (main bundle) do not pull in the dialog's
// helpers, which load with the dialog.
import type { ConnectionConfig } from "./types";
import { tr } from "@/i18n";

/** Why generating test data is not allowed on this connection (null: allowed). Mirrors the backend. */
export function datagenBlocked(cfg: Pick<ConnectionConfig, "environment"> | null | undefined): string | null {
  return cfg?.environment === "prod" ? tr("datagen.testDataCantGeneratedProduction") : null;
}
