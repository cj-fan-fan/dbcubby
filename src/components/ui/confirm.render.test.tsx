// @vitest-environment node
// A confirmation is never taller than the window. What can give way scrolls: the statements and
// the backup lines, each keeping some height, and as a last resort everything between the title
// and the buttons. The title, the name to type, the options and the buttons don't give way. The
// heights themselves are measured in a browser at the smallest window; here, what keeps them.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) =>
      useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});

vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children, className }: { children: ReactNode; className?: string }) => <Content className={className}>{children}</Content> };
});

const tick = () => new Promise((r) => setTimeout(r, 0));
/** The opening tag of the first element matching `inside` (a pattern within the tag), and its classes. */
const tagWith = (html: string, inside: string) => new RegExp(`<[a-z0-9]+[^>]*${inside}[^>]*>`).exec(html)?.[0] ?? "";
const classesOf = (tag: string) => (/class="([^"]*)"/.exec(tag)?.[1] ?? "").split(" ");

async function shown(opts: Parameters<typeof import("./confirm").confirmAction>[0]): Promise<string> {
  const { ConfirmHost, confirmAction } = await import("./confirm");
  void confirmAction(opts);
  await tick();
  return renderToStaticMarkup(<ConfirmHost />);
}

describe("a confirmation fits in the window", () => {
  it("long lists scroll keeping some height; the title, the name to type, the options and the buttons don't give way", async () => {
    const html = await shown({
      title: "Drop",
      message: "m",
      items: [{ text: "DROP DATABASE big", notes: ["drops the whole database"] }],
      backup: [{ text: "not backed up: …", tone: "warn", lost: true }],
      typeToConfirm: "big",
      checkbox: { label: "one" },
      checkbox2: { label: "two" },
      confirmLabel: "Run",
      tone: "prod",
    });
    expect(classesOf(tagWith(html, 'role="dialog"'))).toEqual(expect.arrayContaining(["flex", "flex-col", "max-h-[calc(100vh-24px)]"]));
    // The title above what scrolls, the buttons below it.
    expect(classesOf(tagWith(html, 'class="[^"]*pt-4'))).toContain("shrink-0");
    const body = tagWith(html, 'data-testid="confirm-body"');
    expect(classesOf(body)).toEqual(expect.arrayContaining(["min-h-0", "overflow-y-auto"]));
    expect(html.indexOf("<h2")).toBeLessThan(html.indexOf(body));
    expect(html.indexOf(body)).toBeLessThan(html.indexOf("DROP DATABASE big"));
    expect(html.indexOf("two")).toBeLessThan(html.indexOf(tagWith(html, 'class="[^"]*border-t')));
    expect(classesOf(tagWith(html, 'class="[^"]*border-t'))).toContain("shrink-0");
    // The two lists scroll, each with a least height measured from what is in it.
    expect(classesOf(tagWith(html, 'data-testid="confirm-items"'))).toEqual(expect.arrayContaining(["min-h-0", "overflow-auto"]));
    expect(classesOf(tagWith(html, 'data-testid="confirm-backup"'))).toEqual(expect.arrayContaining(["min-h-0", "overflow-y-auto"]));
    // The name to type and both options keep their height.
    expect(classesOf(/<form[^>]*>/.exec(html)?.[0] ?? "")).toContain("shrink-0");
    const options = html.match(/<div class="[^"]*"><label class="flex items-center gap-2 text-xs"><input type="checkbox"/g) ?? [];
    expect(options).toHaveLength(2);
    for (const o of options) expect(classesOf(o)).toContain("shrink-0");
  });

  it("without backup lines, no box for them", async () => {
    for (const backup of [undefined, []]) {
      const html = await shown({ title: "t", message: "m", detail: "UPDATE t SET x = 1", backup, confirmLabel: "Run" });
      expect(html).not.toContain('data-testid="confirm-backup"');
      expect(html).toContain("UPDATE t SET x = 1");
    }
  });
});
