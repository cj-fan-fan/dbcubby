import * as React from "react";

import { cn } from "@/lib/utils";

export const Input = React.forwardRef<HTMLInputElement, React.InputHTMLAttributes<HTMLInputElement>>(
  ({ className, type, ...props }, ref) => (
    <input
      ref={ref}
      type={type}
      spellCheck={false}
      autoCorrect="off"
      autoCapitalize="off"
      autoComplete="off"
      className={cn(
        "h-7 w-full min-w-0 rounded-md border border-input-border bg-input px-2 text-[13px] text-foreground placeholder:text-faint-foreground",
        "transition-[box-shadow,border-color] focus:border-primary focus:ring-[3px] focus:ring-primary/20 disabled:opacity-50",
        className,
      )}
      {...props}
    />
  ),
);
Input.displayName = "Input";
