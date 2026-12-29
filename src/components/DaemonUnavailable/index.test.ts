import type { Availability } from "@/features/daemon/slice";
import { useAppSelector } from "@/utils/hooks";
import { useAppInfo } from "@/utils/hooks/appInfo";
import type { AppInfo } from "@/utils/native";
import { MantineProvider } from "@mantine/core";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, test, vi } from "vitest";

import DaemonUnavailable from ".";

vi.mock("@/utils/hooks", () => ({ useAppSelector: vi.fn() }));
vi.mock("@/utils/hooks/appInfo", () => ({ useAppInfo: vi.fn() }));

const appInfo: AppInfo = {
  version: "1.2.3",
  platform: "macos",
  arch: "aarch64",
  engine: "liboctelium",
  backend: "daemon",
  daemonAddress: "/var/run/octelium/daemon.sock",
};

const render = (availability: Availability, info?: AppInfo) => {
  vi.mocked(useAppInfo).mockReturnValue(info);
  vi.mocked(useAppSelector).mockImplementation((selector) =>
    selector({ daemon: { availability, error: "failure" } } as never),
  );

  return renderToStaticMarkup(
    createElement(MantineProvider, null, createElement(DaemonUnavailable)),
  );
};

beforeEach(() => {
  vi.resetAllMocks();
});

test("DaemonUnavailable shows how to start the daemon", () => {
  const markup = render("unavailable", appInfo);

  expect(markup).toContain("The Octelium daemon is not running");
  expect(markup).toContain("com.octelium.desktop.daemon");
  expect(markup).toContain("failure");
});

test("DaemonUnavailable does not mention a daemon with the network extension", () => {
  for (const availability of ["unknown", "unavailable"] as const) {
    const markup = render(availability, {
      ...appInfo,
      backend: "extension",
      daemonAddress: null,
    });

    expect(markup).not.toContain("daemon");
  }
});

test("DaemonUnavailable has no command until the application information is loaded", () => {
  expect(render("unavailable")).not.toContain("Start it manually");
  expect(render("incompatible", appInfo)).toContain("incompatible");
});
