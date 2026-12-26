// The fonts of what is drawn outside the style sheet (grids, charts, diagrams and their
// exports). src/index.css has the same for everything else.
import { WINDOWS } from "@/lib/platform";

const WINDOWS_SANS = '"Segoe UI", "Microsoft YaHei UI", "Microsoft YaHei", sans-serif';
const WINDOWS_MONO = '"Cascadia Mono", Consolas, "Microsoft YaHei UI", monospace';

export const sans = (mac: string): string => (WINDOWS ? WINDOWS_SANS : mac);
export const mono = (mac: string): string => (WINDOWS ? WINDOWS_MONO : mac);
