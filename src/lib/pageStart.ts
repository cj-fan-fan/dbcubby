// The page was loaded: the backend stops and closes what an earlier one (it crashed, or was
// reloaded) left open. `rolledBack`: how many tabs had changes that weren't committed.
import { invoke } from "@/lib/invoke";

export const rolledBack: Promise<number> = invoke<number>("page_started").catch(() => 0);
