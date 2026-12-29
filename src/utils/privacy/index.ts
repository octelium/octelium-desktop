import type { AppInfo } from "@/utils/native";
import type { Prefs } from "@/utils/prefs";

export const PRIVACY_POLICY_URL = "https://octelium.com/legal/privacy";

export const DATA_DISCLOSURE_VERSION = 1;

export const needsDataDisclosure = (
  appInfo: Pick<AppInfo, "backend"> | undefined,
  prefs: Pick<Prefs, "dataDisclosure">,
): boolean =>
  appInfo?.backend === "extension" &&
  prefs.dataDisclosure < DATA_DISCLOSURE_VERSION;
