import type { DbKind, Environment } from "./types";
import { tr } from "@/i18n";

/** Connection color labels. Keys are stored in the profile; hex values are display only. */
export const LABEL_COLORS: { key: string; name: string; hex: string }[] = [
  { key: "red", get name() { return tr("misc.red"); }, hex: "#e5484d" },
  { key: "orange", get name() { return tr("misc.orange"); }, hex: "#f76b15" },
  { key: "yellow", get name() { return tr("misc.yellow"); }, hex: "#e2a336" },
  { key: "green", get name() { return tr("misc.green"); }, hex: "#30a46c" },
  { key: "teal", get name() { return tr("misc.teal"); }, hex: "#12a594" },
  { key: "blue", get name() { return tr("misc.blue"); }, hex: "#0090ff" },
  { key: "purple", get name() { return tr("misc.purple"); }, hex: "#8e4ec6" },
  { key: "gray", get name() { return tr("misc.gray"); }, hex: "#8b8d98" },
];

export function labelHex(key?: string | null): string | null {
  return LABEL_COLORS.find((c) => c.key === key)?.hex ?? null;
}

export const ENVIRONMENTS: { key: Environment; name: string; short: string }[] = [
  { key: "dev", get name() { return tr("misc.development"); }, short: "DEV" },
  { key: "test", get name() { return tr("misc.test"); }, short: "TEST" },
  { key: "prod", get name() { return tr("schemaDiff.productionLabel"); }, short: "PROD" },
];

export const KIND_INFO: Record<DbKind, { name: string; tint: string; dialect: string }> = {
  mysql: { name: "MySQL", tint: "#e48e00", dialect: "mysql" },
  postgres: { name: "PostgreSQL", tint: "#336791", dialect: "postgres" },
  sqlite: { name: "SQLite", tint: "#0f80cc", dialect: "sqlite" },
  mongodb: { name: "MongoDB", tint: "#13aa52", dialect: "mongodb" },
  redis: { name: "Redis", tint: "#d82c20", dialect: "redis" },
};
