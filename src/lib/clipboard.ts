// Plain-text clipboard through the app's own commands (1.12.0; replaces
// @tauri-apps/plugin-clipboard-manager, whose Rust side pulled in image decoders).
import { invoke } from "@/lib/invoke";
import { WINDOWS } from "./platform";

export function writeText(text: string): Promise<void> {
  return invoke<void>("clipboard_write_text", { text });
}

/**
 * A password. On Windows it stays out of the clipboard history and isn't synchronized to other
 * devices, so never through `navigator.clipboard` there, not even when this fails.
 */
export function writeSecret(text: string): Promise<void> {
  if (!WINDOWS) return writeText(text).catch(() => navigator.clipboard?.writeText(text));
  return invoke<void>("clipboard_write_secret", { text });
}

/** The clipboard's text ("" when it holds none). */
export function readText(): Promise<string> {
  return invoke<string>("clipboard_read_text");
}
