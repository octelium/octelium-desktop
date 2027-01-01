import {
  ConnectionOptions_DNS_Mode,
  ConnectionOptions_L3Mode,
  ConnectionOptions_TunnelMode,
} from "@/gen/client/daemonv1";
import type { PolicyInfo } from "@/utils/native";
import { expect, test } from "vitest";

import {
  getConnectionPolicy,
  getManagedByLabel,
  getPolicyItems,
  isDomainAllowed,
  selectAllowedDomain,
} from ".";

const getPolicy = (arg?: Partial<PolicyInfo>): PolicyInfo => ({
  isManaged: true,
  requireBrowserSignIn: false,
  errors: [],
  ...arg,
});

test("isDomainAllowed", () => {
  const policy = getPolicy({ clusterDomains: ["example.com"] });

  expect(isDomainAllowed(undefined, "example.org")).toBe(true);
  expect(isDomainAllowed(getPolicy({ clusterDomains: null }), "example.org")).toBe(
    true,
  );
  expect(isDomainAllowed(policy, "example.com")).toBe(true);
  expect(isDomainAllowed(policy, "example.org")).toBe(false);
  expect(isDomainAllowed(getPolicy({ clusterDomains: [] }), "example.com")).toBe(
    false,
  );
});

test("selectAllowedDomain", () => {
  const policy = getPolicy({ clusterDomains: ["example.com", "example.org"] });

  expect(selectAllowedDomain(undefined)).toBeUndefined();
  expect(selectAllowedDomain(undefined, "example.net")).toBe("example.net");
  expect(selectAllowedDomain(policy)).toBe("example.com");
  expect(selectAllowedDomain(policy, "example.org")).toBe("example.org");
  expect(selectAllowedDomain(policy, "example.net")).toBe("example.com");
  expect(
    selectAllowedDomain(getPolicy({ clusterDomains: [] }), "example.com"),
  ).toBeUndefined();
});

test("getConnectionPolicy", () => {
  const policy = getPolicy();

  expect(getConnectionPolicy(policy, "liboctelium")).toBe(policy);
  expect(getConnectionPolicy(policy, "daemon")).toBeUndefined();
  expect(getConnectionPolicy(policy)).toBeUndefined();
});

test("getManagedByLabel", () => {
  expect(getManagedByLabel(getPolicy())).toBe("Managed by your organization");
  expect(getManagedByLabel(getPolicy({ organizationName: "Example" }))).toBe(
    "Managed by Example",
  );
});

test("getPolicyItems", () => {
  expect(getPolicyItems()).toEqual([]);
  expect(getPolicyItems(getPolicy({ autoConnect: null }))).toEqual([]);
  expect(getPolicyItems(getPolicy({ clusterDomains: [] }))).toEqual([
    { title: "Allowed Clusters", value: "None" },
  ]);

  expect(
    getPolicyItems(
      getPolicy({
        organizationName: "Example",
        clusterDomains: ["example.com", "example.org"],
        requireBrowserSignIn: true,
        autoConnect: false,
        tunnelMode: ConnectionOptions_TunnelMode.QUICV0,
        l3Mode: ConnectionOptions_L3Mode.BOTH,
        dnsMode: ConnectionOptions_DNS_Mode.FULL,
        launchAtLogin: true,
        checkForUpdates: false,
      }),
    ).map((itm) => itm.value),
  ).toEqual([
    "Example",
    "example.com, example.org",
    "Enabled",
    "Disabled",
    "QUIC",
    "Dual stack",
    "Full",
    "Enabled",
    "Disabled",
  ]);
});
