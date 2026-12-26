import * as ContextMenuPrimitive from "@radix-ui/react-context-menu";
import * as React from "react";

import { cn } from "@/lib/utils";
import { keys } from "@/lib/keys";

export const ContextMenu = ContextMenuPrimitive.Root;
export const ContextMenuTrigger = ContextMenuPrimitive.Trigger;

/** When the open menu appeared; see ContextMenuItem. */
let openedAt = 0;

export function ContextMenuContent({
  className,
  ...props
}: React.ComponentProps<typeof ContextMenuPrimitive.Content>) {
  React.useLayoutEffect(() => {
    openedAt = performance.now();
  }, []);
  return (
    <ContextMenuPrimitive.Portal>
      <ContextMenuPrimitive.Content
        className={cn(
          "z-50 min-w-44 overflow-hidden rounded-lg border border-border-strong bg-popover p-1 text-popover-foreground shadow-popover",
          className,
        )}
        {...props}
      />
    </ContextMenuPrimitive.Portal>
  );
}

export function ContextMenuItem({
  className,
  shortcut,
  destructive,
  children,
  onPointerUp,
  ...props
}: React.ComponentProps<typeof ContextMenuPrimitive.Item> & {
  /** The macOS way ("⌘C"); Windows shows its own. */
  shortcut?: string;
  destructive?: boolean;
}) {
  return (
    <ContextMenuPrimitive.Item
      // Radix picks the item under a pointer release. The release of the right-click that just
      // opened the menu must not: when the menu lands under the pointer (an inactive window,
      // little room) it would run whatever is there, "删除表…" included.
      onPointerUp={(e) => {
        if (e.button === 2 && performance.now() - openedAt < 500) e.preventDefault();
        onPointerUp?.(e);
      }}
      className={cn(
        "relative flex h-6 items-center gap-2 rounded-[5px] px-2 text-[13px] outline-none select-none",
        "data-[highlighted]:bg-primary data-[highlighted]:text-primary-foreground data-[disabled]:opacity-40",
        "[&_svg]:size-3.5 [&_svg]:opacity-80",
        destructive && "text-destructive",
        className,
      )}
      {...props}
    >
      {children}
      {shortcut && <span className="ml-auto pl-4 text-xs opacity-60">{keys(shortcut)}</span>}
    </ContextMenuPrimitive.Item>
  );
}

export function ContextMenuSeparator({
  className,
  ...props
}: React.ComponentProps<typeof ContextMenuPrimitive.Separator>) {
  return <ContextMenuPrimitive.Separator className={cn("mx-1 my-1 h-px bg-border", className)} {...props} />;
}

export const ContextMenuSub = ContextMenuPrimitive.Sub;

export function ContextMenuSubTrigger({
  className,
  children,
  ...props
}: React.ComponentProps<typeof ContextMenuPrimitive.SubTrigger>) {
  return (
    <ContextMenuPrimitive.SubTrigger
      className={cn(
        "relative flex h-6 items-center gap-2 rounded-[5px] px-2 text-[13px] outline-none select-none",
        "data-[highlighted]:bg-primary data-[highlighted]:text-primary-foreground data-[state=open]:bg-hover data-[highlighted]:data-[state=open]:bg-primary data-[disabled]:opacity-40",
        "[&_svg]:size-3.5 [&_svg]:opacity-80",
        className,
      )}
      {...props}
    >
      {children}
      <span className="ml-auto pl-4 text-xs opacity-60">▸</span>
    </ContextMenuPrimitive.SubTrigger>
  );
}

export function ContextMenuSubContent({
  className,
  ...props
}: React.ComponentProps<typeof ContextMenuPrimitive.SubContent>) {
  return (
    <ContextMenuPrimitive.Portal>
      <ContextMenuPrimitive.SubContent
        className={cn(
          "z-50 min-w-40 overflow-hidden rounded-lg border border-border-strong bg-popover p-1 text-popover-foreground shadow-popover",
          className,
        )}
        {...props}
      />
    </ContextMenuPrimitive.Portal>
  );
}
