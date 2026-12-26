// Truncated text shows the whole text on hover (1.10.0: English is longer than Chinese, so more
// labels hit their width). One listener for the whole page: when the pointer enters an element
// that is cut off (`truncate`, `line-clamp-*`, or any overflow with an ellipsis) and has no
// tooltip of its own, its text becomes its `title`. A `title` set this way is refreshed or
// dropped on the next hover, so it follows the text and the width.

const MARK = "data-trunc-title";

function clipped(el: HTMLElement): boolean {
  return el.scrollWidth > el.clientWidth + 1 || el.scrollHeight > el.clientHeight + 1;
}

function cutOff(el: HTMLElement): boolean {
  if (el.classList.contains("truncate") || [...el.classList].some((c) => c.startsWith("line-clamp-"))) return true;
  return getComputedStyle(el).textOverflow === "ellipsis";
}

export function update(el: HTMLElement) {
  const own = el.hasAttribute("title") && !el.hasAttribute(MARK);
  if (own) return;
  const text = el.innerText?.trim() || el.textContent?.trim() || "";
  if (text && clipped(el)) {
    el.setAttribute("title", text);
    el.setAttribute(MARK, "");
  } else if (el.hasAttribute(MARK)) {
    el.removeAttribute("title");
    el.removeAttribute(MARK);
  }
}

export function installTruncTitles(doc: Document = document) {
  doc.addEventListener(
    "mouseover",
    (e) => {
      // The nearest cut-off element under the pointer (a few levels: a label inside a button).
      let el = e.target instanceof HTMLElement ? e.target : null;
      for (let depth = 0; el && depth < 4; depth++, el = el.parentElement) {
        if (cutOff(el)) {
          update(el);
          return;
        }
      }
    },
    { passive: true, capture: true },
  );
}
