import { Database, Feather, Layers, Leaf } from "lucide-react";

import { KIND_INFO } from "@/lib/colors";
import type { DbKind } from "@/lib/types";
import { cn } from "@/lib/utils";

const ICONS = {
  sqlite: Feather,
  postgres: Database,
  mysql: Database,
  mongodb: Leaf,
  redis: Layers,
} as const;

/** Generic, tinted icon per database type (no vendor logos). */
export function DbIcon({ kind, className, muted }: { kind: DbKind; className?: string; muted?: boolean }) {
  const Icon = ICONS[kind];
  return (
    <Icon
      className={cn("size-4 shrink-0", className)}
      style={{ color: muted ? undefined : KIND_INFO[kind].tint }}
      strokeWidth={1.75}
    />
  );
}
