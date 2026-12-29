import { expect, test } from "vitest";

import { DATA_DISCLOSURE_VERSION, needsDataDisclosure } from ".";

test("needsDataDisclosure", () => {
  const accepted = { dataDisclosure: DATA_DISCLOSURE_VERSION };

  expect(needsDataDisclosure(undefined, { dataDisclosure: 0 })).toBe(false);
  expect(
    needsDataDisclosure({ backend: "daemon" }, { dataDisclosure: 0 }),
  ).toBe(false);
  expect(
    needsDataDisclosure({ backend: "extension" }, { dataDisclosure: 0 }),
  ).toBe(true);
  expect(needsDataDisclosure({ backend: "extension" }, accepted)).toBe(false);
});
