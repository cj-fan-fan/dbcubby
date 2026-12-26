import { invoke } from "@/lib/invoke";

/**
 * Measuring (docs/performance.md): with DB_CLIENT_TRACE set, marks go to the Rust side with the
 * time they happened here. Otherwise one cheap check, then nothing.
 */
let enabled: Promise<boolean> | null = null;

export function traceMark(label: string, at = performance.timeOrigin + performance.now()) {
  enabled ??= invoke<boolean>("trace_on").catch(() => false);
  void enabled.then((on) => on && invoke("trace_mark", { label, atMs: at }).catch(() => {}));
}

/** Navigation timings of the page itself (document fetched, parsed). */
export function markNavigation() {
  const nav = performance.getEntriesByType("navigation")[0] as PerformanceNavigationTiming | undefined;
  const o = performance.timeOrigin;
  traceMark("navigation start", o);
  if (nav) {
    traceMark("document received", o + nav.responseEnd);
    traceMark("dom interactive", o + nav.domInteractive);
  }
}

/** A mark once what was just set in a store is on screen (the frame after the next one). */
export function traceAfterPaint(label: string) {
  void (enabled ??= invoke<boolean>("trace_on").catch(() => false)).then((on) => {
    if (on) requestAnimationFrame(() => setTimeout(() => traceMark(label), 0));
  });
}

/**
 * Frame times while the user scrolls or drags: every second with input, the number of frames
 * and the median / 95th percentile / longest gap between them. Runs only when tracing.
 */
export function startFrameProbe() {
  void (enabled ??= invoke<boolean>("trace_on").catch(() => false)).then((on) => {
    if (!on) return;
    let lastInput = 0;
    const onInput = () => (lastInput = performance.now());
    window.addEventListener("wheel", onInput, { capture: true, passive: true });
    window.addEventListener("pointermove", (e) => e.buttons && onInput(), { capture: true, passive: true });
    window.addEventListener("keydown", onInput, { capture: true });
    let prev = 0;
    let gaps: number[] = [];
    let windowStart = 0;
    const frame = (t: number) => {
      if (prev && t - lastInput < 200) {
        if (!windowStart) windowStart = t;
        gaps.push(t - prev);
      }
      if (windowStart && (t - windowStart >= 1000 || t - lastInput >= 200)) {
        if (gaps.length > 0) {
          const s = [...gaps].sort((a, b) => a - b);
          const q = (p: number) => s[Math.min(s.length - 1, Math.floor(p * s.length))].toFixed(1);
          traceMark(`frames: ${gaps.length} in ${(t - windowStart).toFixed(0)} ms, p50 ${q(0.5)} ms, p95 ${q(0.95)} ms, max ${s[s.length - 1].toFixed(1)} ms`);
        }
        gaps = [];
        windowStart = 0;
      }
      prev = t;
      requestAnimationFrame(frame);
    };
    requestAnimationFrame(frame);
  });
}
