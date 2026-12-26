// The page was loaded again while transactions were open: said once.
import { useEffect, useState } from "react";

import { Banner } from "@/components/schemaDiff/shared";
import { tr } from "@/i18n";
import { rolledBack } from "@/lib/pageStart";

/** A language switch draws everything again. */
let read = false;

export default function ReloadedBanner() {
  const [shown, setShown] = useState(false);
  useEffect(() => void rolledBack.then((n) => setShown(n > 0 && !read)), []);
  if (!shown) return null;
  const close = () => {
    read = true;
    setShown(false);
  };
  return (
    <Banner tone="warning" onClose={close}>
      {tr("layout.reloadedRolledBack")}
    </Banner>
  );
}
