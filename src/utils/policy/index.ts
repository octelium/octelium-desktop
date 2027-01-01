import {
  getDNSModeLabel,
  getL3ModeLabel,
  getTunnelModeLabel,
} from "@/utils/daemon";
import type { AppEngine, PolicyInfo } from "@/utils/native";

export const isDomainAllowed = (
  policy: PolicyInfo | undefined,
  domain: string,
): boolean => policy?.clusterDomains?.includes(domain) ?? true;

export const selectAllowedDomain = (
  policy: PolicyInfo | undefined,
  domain?: string,
): string | undefined =>
  domain && isDomainAllowed(policy, domain)
    ? domain
    : policy?.clusterDomains?.[0];

export const getConnectionPolicy = (
  policy?: PolicyInfo,
  engine?: AppEngine,
): PolicyInfo | undefined => (engine === "liboctelium" ? policy : undefined);

export const getManagedByLabel = (policy?: PolicyInfo): string =>
  `Managed by ${policy?.organizationName ?? "your organization"}`;

const getSwitchLabel = (arg: boolean) => (arg ? "Enabled" : "Disabled");

export const getPolicyItems = (
  policy?: PolicyInfo,
): { title: string; value: string }[] => {
  const ret: { title: string; value: string }[] = [];
  const add = <T>(
    title: string,
    value: T | null | undefined,
    getLabel: (arg: T) => string,
  ) => {
    if (value !== null && value !== undefined) {
      ret.push({ title, value: getLabel(value) });
    }
  };

  add("Organization", policy?.organizationName, String);
  add("Allowed Clusters", policy?.clusterDomains, (itm) =>
    itm.length > 0 ? itm.join(", ") : "None",
  );
  add("Browser sign in only", policy?.requireBrowserSignIn || null, getSwitchLabel);
  add("Auto connect", policy?.autoConnect, getSwitchLabel);
  add("Tunnel mode", policy?.tunnelMode, getTunnelModeLabel);
  add("IP mode", policy?.l3Mode, getL3ModeLabel);
  add("DNS mode", policy?.dnsMode, getDNSModeLabel);
  add("Launch at login", policy?.launchAtLogin, getSwitchLabel);
  add("Check for updates", policy?.checkForUpdates, getSwitchLabel);

  return ret;
};
