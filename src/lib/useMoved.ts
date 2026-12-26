import { useEffect, useState } from "react";

import { useConnections } from "@/stores/connections";

/**
 * Whether a connection of comparison `id` was pointed elsewhere since it was made: asked again
 * whenever a connection is saved. The backend refuses to apply such a result whatever this says.
 */
export function useMoved(id: string | null | undefined, ask: (id: string) => Promise<boolean>): boolean {
  const configs = useConnections((s) => s.configs);
  const [moved, setMoved] = useState<{ id: string; moved: boolean } | null>(null);
  useEffect(() => {
    if (!id) return;
    let cancelled = false;
    ask(id).then(
      (m) => !cancelled && setMoved({ id, moved: m }),
      () => {},
    );
    return () => {
      cancelled = true;
    };
  }, [id, configs, ask]);
  return moved?.id === id && moved?.moved === true;
}
