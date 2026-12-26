// Typing over a selected cell of an editable Glide grid, input methods included (shared by
// the SQL grid and the MongoDB document grid).
//
// An input method (Pinyin…) only composes in a text field that has the focus when the key
// arrives, and nothing can compose on Glide's canvas. So while an editable grid has the
// focus, a hidden text field holds it: printable keys type into it (shown over the cell),
// the rest go on to the grid as if it had the focus. Once the text is complete (no
// composition going on), the cell's editor opens with it (`typed()` / `typedTaken()`).
import type { DataEditorRef, Rectangle } from "@glideapps/glide-data-grid";
import { type RefObject, useEffect, useRef, useState } from "react";

import { cn } from "@/lib/utils";
import { onlyCmd } from "@/lib/keys";
import { WINDOWS } from "@/lib/platform";

import { inCellEditor, isIdleTypingField, TYPING_ATTR } from "./cellEditors";
import { tr } from "@/i18n";

const CANVAS = 'canvas[data-testid="data-grid-canvas"]';

export interface GridTypingOptions {
  wrapper: RefObject<HTMLDivElement | null>;
  grid: RefObject<DataEditorRef | null>;
  editable: boolean;
  /** Where typed text shows (relative to `wrapper`); `null` when the selected cell does not take text. */
  target: () => Rectangle | null;
  /** ⌘C / ⌘V while the grid has the focus. */
  onCopy: () => void;
  onPaste: () => void;
}

export function useGridTyping({ wrapper, grid, editable, target, onCopy, onPaste }: GridTypingOptions) {
  const typing = useRef<HTMLTextAreaElement>(null);
  const [typingBox, setTypingBox] = useState<Rectangle | null>(null);
  const forwarding = useRef(false);
  // What opened the editor, until the editor has it.
  const typed = useRef<string | undefined>(undefined);

  const canvasEl = () => wrapper.current?.querySelector<HTMLCanvasElement>(CANVAS) ?? null;

  /**
   * A printable key (or one an input method takes) on a selected cell that takes text: the
   * typing field shows over the cell and the key lands in it. Glide alone would only start
   * editing for ASCII keys, and nothing can compose on its canvas.
   */
  const startTyping = (e: React.KeyboardEvent): boolean => {
    // Windows: AltGr says Ctrl and Alt, and types a character ("@", "€").
    if (e.metaKey || ((e.ctrlKey || e.altKey) && !(WINDOWS && e.ctrlKey && e.altKey))) return false;
    if (e.key.length !== 1 && e.key !== "Process" && e.keyCode !== 229) return false;
    const el = typing.current;
    const box = editable ? target() : null;
    if (!el || !box) return false;
    setTypingBox(box);
    if (document.activeElement !== el) {
      el.value = "";
      el.focus({ preventScroll: true });
    }
    return true;
  };

  /** What was typed is complete (no composition going on): open the cell's editor with it. */
  const openTyped = () => {
    const el = typing.current;
    if (!el) return;
    const canvas = canvasEl();
    if (!el.value || !canvas || !editable || !target()) {
      el.value = "";
      typed.current = undefined;
      setTypingBox(null);
      grid.current?.focus();
      return;
    }
    // Glide opens its editor for a typed ASCII key; the editor then takes the real text.
    typed.current = el.value;
    forwarding.current = true;
    try {
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "a", code: "KeyA", bubbles: true, cancelable: true }));
    } finally {
      forwarding.current = false;
    }
  };

  /** A key the typing field does not keep goes to the grid, as if the grid had the focus. */
  const forwardKey = (e: React.KeyboardEvent) => {
    const canvas = canvasEl();
    if (!canvas) return;
    const n = e.nativeEvent;
    const handled = !canvas.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: n.key,
        code: n.code,
        location: n.location,
        repeat: n.repeat,
        shiftKey: n.shiftKey,
        metaKey: n.metaKey,
        ctrlKey: n.ctrlKey,
        altKey: n.altKey,
        bubbles: true,
        cancelable: true,
      }),
    );
    e.stopPropagation();
    // A key the grid has no use for keeps its meaning (Tab moves on, menu keys reach the
    // menu); the rest must not type into the field.
    if (handled || (!n.metaKey && !n.ctrlKey && !n.altKey && n.key !== "Tab")) e.preventDefault();
  };

  const onKeyDownCapture = (e: React.KeyboardEvent) => {
    if (forwarding.current || e.nativeEvent.isComposing) return;
    const t = e.target as HTMLElement;
    const idle = isIdleTypingField(t);
    if (!idle && (inCellEditor(t) || t.closest("input, textarea, select"))) return;
    if (startTyping(e)) {
      // Not prevented: the browser puts the character (or the composition) in the field.
      e.stopPropagation();
      return;
    }
    if (onlyCmd(e) && (e.code === "KeyC" || e.code === "KeyV")) {
      e.preventDefault();
      e.stopPropagation();
      if (e.code === "KeyC") onCopy();
      else onPaste();
      return;
    }
    if (idle) forwardKey(e);
  };

  // An editable grid keeps the focus in the typing field; Glide focuses its canvas.
  const onFocusCapture = (e: React.FocusEvent) => {
    if (editable && (e.target as Element).closest(CANVAS)) {
      typing.current?.focus({ preventScroll: true });
    }
  };
  useEffect(() => {
    const canvas = wrapper.current?.querySelector(CANVAS);
    if (editable && canvas?.contains(document.activeElement)) typing.current?.focus({ preventScroll: true });
  }, [editable, wrapper]);

  const typingField = (
    <textarea
      ref={typing}
      {...{ [TYPING_ATTR]: "" }}
      aria-label={tr("grid.typeCell")}
      tabIndex={-1}
      spellCheck={false}
      autoComplete="off"
      autoCorrect="off"
      autoCapitalize="off"
      rows={1}
      onInput={(e) => {
        if (!(e.nativeEvent as InputEvent).isComposing) openTyped();
      }}
      onCompositionStart={() => {
        // WebKit starts composing before the key's keydown (which then says isComposing).
        const box = editable ? target() : null;
        if (box) setTypingBox(box);
      }}
      onCompositionEnd={() => openTyped()}
      onKeyDown={(e) => {
        if (e.nativeEvent.isComposing || e.keyCode === 229) return;
        if (e.key === "Escape") {
          e.preventDefault();
          e.currentTarget.value = "";
          openTyped();
        }
      }}
      onBlur={(e) => {
        if (e.currentTarget.value === "") setTypingBox(null);
      }}
      style={
        typingBox
          ? { left: typingBox.x, top: typingBox.y, width: Math.max(typingBox.width, 120), height: typingBox.height }
          : { left: -9999, top: 0, width: 1, height: 1 }
      }
      className={cn(
        "absolute z-10 resize-none overflow-hidden rounded-[3px] border border-primary bg-background px-1.5 text-[12px] leading-[22px] text-foreground outline-none",
        !typingBox && "pointer-events-none opacity-0",
      )}
    />
  );

  return {
    onKeyDownCapture,
    onFocusCapture,
    typingField,
    /** Text typed over the cell that opened its editor (reading has no effect). */
    typed: () => typed.current,
    /** The editor is up with the typed text: clear the field. */
    typedTaken: () => {
      if (typed.current === undefined) return;
      typed.current = undefined;
      if (typing.current) typing.current.value = "";
      setTypingBox(null);
    },
  };
}
