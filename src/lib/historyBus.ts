// "Something was executed": the history panel reloads (the backend writes entries in the
// background, so listeners wait a moment).
const listeners = new Set<() => void>();

export function notifyHistory() {
  for (const fn of listeners) fn();
}

export function onHistory(fn: () => void) {
  listeners.add(fn);
  return () => void listeners.delete(fn);
}
