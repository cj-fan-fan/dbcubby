// 1.18.0: the ☰ button's own hint is beside it. A `title`
// shows under the button, on top of the open menu's first item, File.
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";

import { tr } from "@/i18n";
import { AppMenuButton } from "./AppMenuButton";

it("the ☰ button's hint is beside it, not under it over the open menu", () => {
  const html = renderToStaticMarkup(<AppMenuButton />);
  expect(html).not.toContain("title=");
  expect(html).toContain(`aria-label="${tr("win.menu")}"`);
  // The hint is inside the button's own box, from its right edge on, and takes no clicks.
  const hint = /<span[^>]*class="([^"]*)"[^>]*>([^<]*)<\/span>/.exec(html);
  expect(hint?.[2]).toBe(tr("win.menu"));
  expect(hint?.[1]).toMatch(/\bleft-full\b/);
  expect(hint?.[1]).toMatch(/\bpointer-events-none\b/);
});
