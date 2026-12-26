import { Slot } from "@radix-ui/react-slot";
import { cva, type VariantProps } from "class-variance-authority";
import * as React from "react";

import { type ClickHold, heldClick, heldFocus, heldPress } from "@/hooks/useClickHold";
import { cn } from "@/lib/utils";

const buttonVariants = cva(
  "inline-flex shrink-0 items-center justify-center gap-1.5 whitespace-nowrap rounded-md font-medium transition-colors disabled:pointer-events-none disabled:opacity-45 focus-visible:ring-2 focus-visible:ring-primary/40 [&_svg]:pointer-events-none [&_svg]:shrink-0",
  {
    variants: {
      variant: {
        default: "bg-primary text-primary-foreground hover:bg-primary/90 active:bg-primary/80",
        secondary:
          "border border-input-border bg-input text-foreground shadow-[0_0.5px_1px_rgba(0,0,0,0.06)] hover:bg-hover active:bg-active",
        ghost: "text-foreground/80 hover:bg-hover hover:text-foreground active:bg-active",
        destructive: "bg-destructive text-white hover:bg-destructive/90",
        link: "text-primary underline-offset-2 hover:underline",
      },
      size: {
        default: "h-7 px-3 text-[13px] [&_svg]:size-3.5",
        sm: "h-6 px-2 text-xs [&_svg]:size-3.5",
        icon: "size-7 [&_svg]:size-4",
        "icon-sm": "size-6 [&_svg]:size-3.5",
      },
    },
    defaultVariants: { variant: "default", size: "default" },
  },
);

export interface ButtonProps
  extends React.ButtonHTMLAttributes<HTMLButtonElement>,
    VariantProps<typeof buttonVariants> {
  asChild?: boolean;
  /** Why it can't be used now: disabled, with this as the tooltip (a disabled button has none). */
  blocked?: string | null;
  /** Mouse presses and clicks that come while it holds do nothing, and don't move the focus: a
   *  button that has just taken the place of another, or of an earlier question (hooks/useClickHold.ts). */
  hold?: ClickHold;
}

export const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(
  ({ className, variant, size, asChild = false, type, blocked, hold, onClick, onMouseDown, onFocus, ...props }, ref) => {
    const Comp = asChild ? Slot : "button";
    // Held, the press keeps the focus where it is, and the click is cancelled: no handler runs,
    // and a submit button doesn't send its form.
    const press: typeof onMouseDown = hold
      ? (e) => {
          heldPress(hold, e);
          onMouseDown?.(e);
        }
      : onMouseDown;
    const click: typeof onClick = hold
      ? (e) => {
          if (heldClick(hold, e)) e.preventDefault();
          else onClick?.(e);
        }
      : onClick;
    // The focus left on it when a run ends goes back to the editor (useHoldAfterRun's refocus).
    const focus: typeof onFocus = hold
      ? (e) => {
          heldFocus(hold, e.currentTarget);
          onFocus?.(e);
        }
      : onFocus;
    if (blocked)
      return (
        <span className={cn("inline-flex shrink-0", /\bml-auto\b/.test(className ?? "") && "ml-auto")} title={blocked}>
          <button
            ref={ref}
            type="button"
            className={cn(buttonVariants({ variant, size, className }))}
            {...props}
            onMouseDown={press}
            onFocus={focus}
            onClick={click}
            disabled
            title={undefined}
            aria-label={props["aria-label"] ?? (size?.startsWith("icon") ? props.title : undefined)}
            aria-description={blocked}
          />
        </span>
      );
    return (
      <Comp
        ref={ref}
        type={asChild ? undefined : (type ?? "button")}
        className={cn(buttonVariants({ variant, size, className }))}
        {...props}
        onMouseDown={press}
        onFocus={focus}
        onClick={click}
      />
    );
  },
);
Button.displayName = "Button";

export { buttonVariants };
