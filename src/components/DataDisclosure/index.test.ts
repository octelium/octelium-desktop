import { PRIVACY_POLICY_URL } from "@/utils/privacy";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, test, vi } from "vitest";

import DataDisclosure from ".";

vi.mock("@/utils/hooks", () => ({ useAppDispatch: vi.fn() }));
vi.mock("@/components/LogoMain", () => ({ default: () => null }));

test("DataDisclosure explains the data use and links to the Privacy Policy", () => {
  const markup = renderToStaticMarkup(createElement(DataDisclosure));

  for (const itm of [
    "Traffic and DNS",
    "Sign in",
    "Stored on this Mac",
    "No telemetry",
    "Agree and continue",
    PRIVACY_POLICY_URL,
  ]) {
    expect(markup).toContain(itm);
  }
});
