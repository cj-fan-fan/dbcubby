import React from "react";
import ReactDOM from "react-dom/client";

import App from "./App";
import { initialLang, loadLang, useLang } from "./i18n";
import "./index.css";
import { openAppMenu } from "./components/layout/AppMenuButton";
import { installImeGuard } from "./lib/ime";
import { WINDOWS } from "./lib/platform";
import "./lib/pageStart";
import { markNavigation, startFrameProbe, traceMark } from "./lib/trace";
import { installTruncTitles } from "./lib/truncTitle";
import { installWebMenu } from "./lib/webMenu";
import { installWindowsKeys } from "./lib/windowsKeys";

installImeGuard();
installWebMenu();
if (WINDOWS) {
  document.documentElement.classList.add("windows");
  installWindowsKeys(openAppMenu);
}
markNavigation();
traceMark("scripts evaluated");
startFrameProbe();
installTruncTitles();
// Debug builds only: see src/dev/hoverProbe.ts (the import is dropped from release bundles).
if (import.meta.env.DEV) void import("./dev/hoverProbe").then((m) => m.installHoverProbe());
// Debug builds only: see src/dev/importProbe.ts (likewise dropped from release bundles).
if (import.meta.env.DEV) void import("./dev/importProbe").then((m) => m.installImportProbe());
// Debug builds only: see src/dev/motionProbe.ts (likewise dropped from release bundles).
if (import.meta.env.DEV) void import("./dev/motionProbe").then((m) => m.installMotionProbe());

/** A language switch re-mounts the UI: every text is drawn again in the new language. The
 * state lives in the stores (tabs, results, edits), so nothing is lost; the few edits kept
 * inside a view (see lib/localDrafts) make the switch wait until they are saved. */
function Root() {
  const lang = useLang();
  return <App key={lang} />;
}

// Only the current language's dictionary is loaded (the app tells which before scripts run).
void loadLang(initialLang()).then(() => {
  traceMark("dictionary loaded");
  ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
    <React.StrictMode>
      <Root />
    </React.StrictMode>,
  );
});
