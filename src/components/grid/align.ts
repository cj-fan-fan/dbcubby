// How grid cells line up. Numbers to the right; everything else is left to the grid, which
// puts left-to-right text on the left and Arabic or Hebrew on the right. Saying "left" for
// those cut them off: the grid draws right-to-left text with `direction = "rtl"`, where the
// default alignment "start" is the right edge, from the left edge, so most of it fell outside
// the cell.
export function cellAlign(number: boolean): "right" | undefined {
  return number ? "right" : undefined;
}

// The grid's own test of right-to-left text (glide-data-grid common/utils.ts `direction`):
// the first strong letter is Hebrew or Arabic.
const RTL_RANGE = "֑-߿יִ-﷽ﹰ-ﻼ";
const LTR_RANGE =
  "A-Za-zÀ-ÖØ-öø-ʸ̀-֐ࠀ-῿‎Ⰰ-﬜︀-﹯﻽-￿";
// eslint-disable-next-line no-misleading-character-class
const RTL = new RegExp(`^[^${LTR_RANGE}]*[${RTL_RANGE}]`);

/** The text of a cell aligned `align` sits at the right edge (for marks drawn next to it). */
export function drawnRight(align: string | undefined, text: string): boolean {
  return align === "right" || (align === undefined && RTL.test(text));
}
