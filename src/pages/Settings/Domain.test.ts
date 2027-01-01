import { useDomainState } from "@/features/daemon/hooks";
import {
  ConnectionOptions,
  ConnectionOptions_DNS_Mode,
  ConnectionOptions_ImplementationMode,
  ConnectionOptions_L3Mode,
  ConnectionOptions_TunnelMode,
  DomainState,
} from "@/gen/client/daemonv1";
import { useAppSelector } from "@/utils/hooks";
import { useAppInfo } from "@/utils/hooks/appInfo";
import { usePolicy } from "@/utils/hooks/policy";
import type { AppEngine } from "@/utils/native";
import { MantineProvider } from "@mantine/core";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement, type ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, test, vi } from "vitest";

import Domain from "./Domain";

vi.mock("@mantine/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@mantine/core")>()),
  Collapse: (props: { children: ReactNode }) => props.children,
}));
vi.mock("react-router-dom", () => ({
  useBeforeUnload: vi.fn(),
  useBlocker: vi.fn(() => ({ state: "unblocked" })),
}));
vi.mock("@/features/daemon/hooks", () => ({ useDomainState: vi.fn() }));
vi.mock("@/features/daemon/actions", () => ({
  getErrorMessage: vi.fn(),
  updateDomainSettings: vi.fn(),
}));
vi.mock("@/utils/hooks", () => ({ useAppSelector: vi.fn() }));
vi.mock("@/utils/hooks/appInfo", () => ({ useAppInfo: vi.fn() }));
vi.mock("@/utils/hooks/policy", () => ({ usePolicy: vi.fn() }));
vi.mock("@/utils/resources", () => ({ listAllServices: vi.fn() }));

const DAEMON_SETTINGS = [
  "Implementation mode",
  "Local DNS server",
  "Embedded SSH server",
  "Embedded SOCKS5 server",
  "Published Services",
];

const render = (engine: AppEngine, platform = "macos") => {
  vi.mocked(useAppInfo).mockReturnValue({
    version: "1.2.3",
    platform,
    arch: "aarch64",
    engine,
    backend: "daemon",
  });

  return renderToStaticMarkup(
    createElement(MantineProvider, null,
      createElement(QueryClientProvider, { client: new QueryClient() },
        createElement(Domain),
      ),
    ),
  );
};

beforeEach(() => {
  vi.mocked(usePolicy).mockReturnValue(undefined);
  vi.mocked(useAppSelector).mockReturnValue("example.com");
  vi.mocked(useDomainState).mockReturnValue(
    DomainState.create({ domain: "example.com" }),
  );
});

test("Domain settings show every option of the daemon", () => {
  const markup = render("daemon");

  for (const title of [...DAEMON_SETTINGS, "Auto connect"]) {
    expect(markup).toContain(title);
  }
  expect(markup).not.toContain("MTU");
});

test("Domain settings hide the options that liboctelium does not support", () => {
  const markup = render("liboctelium");

  for (const title of DAEMON_SETTINGS) {
    expect(markup).not.toContain(title);
  }
  for (const title of ["Auto connect", "Tunnel mode", "DNS", "IP mode"]) {
    expect(markup).toContain(title);
  }
  expect(markup).not.toContain("MTU");
});

test("Domain settings show the implementation modes of liboctelium on Linux", () => {
  const title = "Some saved settings are not supported";
  const setMode = (implementationMode: ConnectionOptions_ImplementationMode) =>
    vi.mocked(useDomainState).mockReturnValue(
      DomainState.create({
        domain: "example.com",
        settings: {
          domain: "example.com",
          connectionOptions: ConnectionOptions.create({ implementationMode }),
        },
      }),
    );

  setMode(ConnectionOptions_ImplementationMode.KERNEL);
  const markup = render("liboctelium", "linux");
  expect(markup).toContain("Implementation mode");
  expect(markup).not.toContain(title);
  for (const itm of DAEMON_SETTINGS.slice(1)) {
    expect(markup).not.toContain(itm);
  }
  expect(render("liboctelium", "windows")).toContain(title);

  setMode(ConnectionOptions_ImplementationMode.TUN);
  expect(render("liboctelium", "linux")).not.toContain(title);

  setMode(ConnectionOptions_ImplementationMode.GVISOR);
  expect(render("liboctelium", "linux")).toContain(title);
});

test("Domain settings only show the TUN mode for QUIC with liboctelium", () => {
  const getSelect = (
    engine: AppEngine,
    tunnelMode: ConnectionOptions_TunnelMode,
  ) => {
    vi.mocked(useDomainState).mockReturnValue(
      DomainState.create({
        domain: "example.com",
        settings: {
          domain: "example.com",
          connectionOptions: ConnectionOptions.create({
            tunnelMode,
            implementationMode: ConnectionOptions_ImplementationMode.KERNEL,
          }),
        },
      }),
    );

    return render(engine, "linux").match(
      /<input[^>]*aria-label="Implementation mode"[^>]*>/,
    )?.[0];
  };

  const quic = getSelect("liboctelium", ConnectionOptions_TunnelMode.QUICV0);
  expect(quic).toContain('value="TUN"');
  expect(quic).toContain("disabled");

  for (const ret of [
    getSelect("liboctelium", ConnectionOptions_TunnelMode.WIREGUARD),
    getSelect("daemon", ConnectionOptions_TunnelMode.QUICV0),
  ]) {
    expect(ret).toContain('value="Kernel"');
    expect(ret).not.toContain('disabled=""');
  }
});

test("Domain settings show the saved options that liboctelium does not support", () => {
  const title = "Some saved settings are not supported";
  expect(render("liboctelium")).not.toContain(title);

  vi.mocked(useDomainState).mockReturnValue(
    DomainState.create({
      domain: "example.com",
      settings: {
        domain: "example.com",
        connectionOptions: ConnectionOptions.create({
          implementationMode: ConnectionOptions_ImplementationMode.GVISOR,
          serviceOptions: { serveAll: true },
        }),
      },
    }),
  );

  const markup = render("liboctelium");
  expect(markup).toContain(title);
  expect(markup).toContain("Implementation mode, Hosted Services.");
  expect(render("daemon")).not.toContain(title);
});

test("Domain settings lock the managed settings", () => {
  vi.mocked(useDomainState).mockReturnValue(
    DomainState.create({
      domain: "example.com",
      settings: { domain: "example.com", autoConnect: true },
    }),
  );
  const getInput = (markup: string, label: string) =>
    markup.match(new RegExp(`<input[^>]*aria-label="${label}"[^>]*>`))?.[0];

  const unmanaged = render("liboctelium");
  expect(unmanaged).not.toContain("Managed by");
  expect(getInput(unmanaged, "Auto connect")).toContain('checked=""');

  vi.mocked(usePolicy).mockReturnValue({
    isManaged: true,
    organizationName: "Example",
    requireBrowserSignIn: false,
    autoConnect: false,
    tunnelMode: ConnectionOptions_TunnelMode.QUICV0,
    l3Mode: ConnectionOptions_L3Mode.BOTH,
    dnsMode: ConnectionOptions_DNS_Mode.FULL,
    errors: [],
  });

  const markup = render("liboctelium");
  expect(markup.match(/Managed by Example/g)).toHaveLength(4);
  expect(getInput(markup, "Auto connect")).not.toContain('checked=""');
  for (const [label, value] of [
    ["Tunnel mode", "QUIC"],
    ["IP mode", "Dual stack"],
    ["DNS mode", "Full DNS"],
  ]) {
    const input = getInput(markup, label);
    expect(input).toContain(`value="${value}"`);
    expect(input).toContain('disabled=""');
  }

  expect(render("daemon")).not.toContain("Managed by");
});
