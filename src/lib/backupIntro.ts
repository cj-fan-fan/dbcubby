// The 1.12.0 one-time question about daily snapshots for connections made before 1.12.0.
// Loaded on demand (a few seconds after start, and by the banner that asks).
import { api } from "@/lib/api";
import { backupApi } from "@/lib/backup";
import { useDrift } from "@/stores/backupAsk";

/**
 * 1.12.0, once: when connections made before 1.12.0 exist and the question wasn't answered,
 * asks (a line under the tab bar) whether they get daily snapshots. Run a few seconds after
 * start, in the background.
 */
export async function checkIntro(connIds: string[]) {
  const info = await api.settingsGet();
  if (info.settings.backup?.introSeen) return;
  const ids: string[] = [];
  for (const id of connIds) {
    const v = await backupApi.policyGet(id).catch(() => null);
    if (v?.legacy && !v.policy.snapshot) ids.push(id);
  }
  if (ids.length > 0) useDrift.setState({ intro: ids });
}

/** The answer: `on` turns daily snapshots on for them. Either way it isn't asked again. */
export async function answerIntro(on: boolean) {
  const ids = useDrift.getState().intro ?? [];
  useDrift.setState({ intro: null });
  let done = 0;
  if (on) {
    for (const id of ids) {
      const v = await backupApi.policyGet(id).catch(() => null);
      if (!v) continue;
      const ok = await backupApi.policySet(id, { ...v.policy, snapshot: true, every: "day" }).then(
        () => true,
        () => false,
      );
      if (ok) done++;
    }
    useDrift.setState({ introDone: done });
  }
  const info = await api.settingsGet();
  const b = info.settings.backup ?? { maxTotalMb: 2048, maxBeforeMb: 200, maxSnapshotMb: 200, introSeen: false };
  await api.settingsSave({ ...info.settings, backup: { ...b, introSeen: true } });
}
