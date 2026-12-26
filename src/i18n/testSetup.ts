// Vitest: the Chinese dictionary is loaded before every test file (tests assert on the texts;
// switch with setDict("en", en) where English is tested).
import zh from "./zh";
import { setDict } from "./index";

setDict("zh", zh);
