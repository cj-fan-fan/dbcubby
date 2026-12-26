// Which connections have a table designer. Kept apart from ./design so the main bundle does
// not carry the designer's tables and helpers (they load with the designer tab).
import type { DbKind } from "./types";

export type DesignDialect = Extract<DbKind, "mysql" | "postgres" | "sqlite">;

export function isDesignable(kind: DbKind | undefined): kind is DesignDialect {
  return kind === "mysql" || kind === "postgres" || kind === "sqlite";
}
