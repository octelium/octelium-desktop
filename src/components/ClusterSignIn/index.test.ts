import { usePolicy } from "@/utils/hooks/policy";
import type { PolicyInfo } from "@/utils/native";
import { MantineProvider } from "@mantine/core";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, test, vi } from "vitest";

import ClusterSignIn from ".";

vi.mock("@/components/LogoMain", () => ({ default: () => null }));
vi.mock("@/features/daemon/hooks", () => ({
  useDomainState: vi.fn(),
  useSelectDomain: vi.fn(),
}));
vi.mock("@/features/daemon/actions", () => ({
  authenticateBrowser: vi.fn(),
  authenticateToken: vi.fn(),
  getErrorMessage: vi.fn(),
}));
vi.mock("@/utils/hooks/policy", () => ({ usePolicy: vi.fn() }));

const render = (
  policy?: Partial<PolicyInfo>,
  props?: { domain?: string; domains?: string[] },
) => {
  vi.mocked(usePolicy).mockReturnValue(
    policy && {
      isManaged: true,
      requireBrowserSignIn: false,
      errors: [],
      ...policy,
    },
  );

  return renderToStaticMarkup(
    createElement(MantineProvider, null,
      createElement(QueryClientProvider, { client: new QueryClient() },
        createElement(ClusterSignIn, props),
      ),
    ),
  );
};

beforeEach(() => {
  vi.mocked(usePolicy).mockReset();
});

test("ClusterSignIn without a policy", () => {
  const markup = render();
  expect(markup).toContain('placeholder="example.com"');
  expect(markup).toContain("Use an authentication Token");
  expect(markup).not.toContain("Managed by");
});

test("ClusterSignIn with managed Cluster domains", () => {
  const markup = render({
    organizationName: "Example",
    clusterDomains: ["example.org", "example.net"],
  });
  expect(markup).toContain('value="example.org"');
  expect(markup).not.toContain('placeholder="example.com"');
  expect(markup).toContain("Use an authentication Token");
  expect(markup).toContain("Managed by Example");

  const remaining = render(
    { clusterDomains: ["example.org", "example.net"] },
    { domains: ["example.net"] },
  );
  expect(remaining).toContain('value="example.net"');

  const denied = render({ clusterDomains: [] });
  expect(denied).toContain("No Cluster is allowed on this device");
  expect(denied).not.toContain("Use an authentication Token");
  expect(denied).toContain('disabled=""');
});

test("ClusterSignIn that requires the browser", () => {
  const markup = render(
    { requireBrowserSignIn: true },
    { domain: "example.com" },
  );
  expect(markup).toContain("Sign in to example.com");
  expect(markup).not.toContain("Use an authentication Token");
});
