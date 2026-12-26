import icon from "@/assets/dbcubby.png";

/** The app icon (made by scripts/icons.sh), on the empty page and the first-launch question. */
export function AppIcon() {
  // The picture has the margin macOS icons have; 72 px shows a tile of about 58.
  return <img src={icon} alt="" draggable={false} className="size-[72px]" />;
}
