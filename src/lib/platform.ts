// Which system the app runs on. The Windows build says so before the page's scripts run
// (src-tauri/src/lib.rs); everything else is macOS. Nothing else in src/ asks the browser.
export const WINDOWS = (globalThis as { __DBC_PLATFORM__?: string }).__DBC_PLATFORM__ === "windows";
