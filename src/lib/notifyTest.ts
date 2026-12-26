import { tr } from "@/i18n";
// 定时任务的「发送测试通知」(1.6.1): what the backend's `schedule_test_notification` found,
// in words for the settings page. Nothing is called "sent" that macOS refused.

export interface NotifyStatus {
  state: string;
  alerts: boolean;
  style: string;
  center: boolean;
  bundleId: string | null;
}

export interface NotifyTest {
  outcome: "delivered" | "sent" | "notListed" | "denied" | "unbundled" | "error";
  asked: boolean;
  error: string | null;
  status: NotifyStatus;
}

/** What the test found, in words; `settings`: offer System Settings › Notifications. */
export function describeNotifyTest(t: NotifyTest, notifyOn: boolean): { tone: "ok" | "warn" | "bad"; text: string; settings: boolean } {
  const off = notifyOn ? "" : tr("misc.noteNotifyWhenTaskFails");
  const quiet = !t.status.alerts || t.status.style === "none";
  switch (t.outcome) {
    case "delivered":
    case "sent": {
      const where = t.outcome === "delivered" ? tr("misc.alreadyNotificationCenter") : tr("misc.systemAccepted");
      if (quiet) {
        return {
          tone: "warn",
          text: tr("misc.notificationButAppsNotificationStyle", { where, off }),
          settings: true,
        };
      }
      return { tone: "ok", text: tr("misc.sentBannerShouldHaveAppeared", { where, off }), settings: false };
    }
    case "notListed":
      return {
        tone: "warn",
        text: tr("misc.systemAcceptedNotificationButIsnt", { off }),
        settings: true,
      };
    case "denied":
      return {
        tone: "bad",
        text: t.asked
          ? tr("misc.notSentChoseNotAllow")
          : tr("misc.notSentSystemSettingsDoesnt"),
        settings: true,
      };
    case "unbundled":
      return { tone: "bad", text: tr("misc.notSentDevBuildNpm"), settings: false };
    case "error":
      return { tone: "bad", text: tr("misc.notSentSystemRefusedSaying", { error: t.error ?? tr("misc.unknownError") }), settings: true };
  }
}
