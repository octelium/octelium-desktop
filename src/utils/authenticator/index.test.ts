import {
  Authenticator,
  Authenticator_Status_Type,
} from "@octelium/apis/main/authv1";
import { ListAuthenticatorResponse } from "@/gen/client/daemonv1";
import { expect, test } from "vitest";

import {
  canFinishRegistration,
  canVerify,
  getAuthenticatorName,
  getAuthenticatorRef,
  getAuthenticatorTypeLabel,
  getDisplayNameError,
  getTOTPSecret,
  isMainAuthenticator,
} from ".";

const getAuthenticator = (
  name: string,
  type: Authenticator_Status_Type,
  isRegistered: boolean,
) =>
  Authenticator.create({
    apiVersion: "auth/v1",
    kind: "Authenticator",
    metadata: { uid: `${name}-uid`, name },
    spec: {},
    status: { type, isRegistered },
  });

test("names", () => {
  const itm = getAuthenticator("authn", Authenticator_Status_Type.TOTP, true);
  expect(getAuthenticatorName(itm)).toBe("authn");
  itm.spec!.displayName = "Phone";
  expect(getAuthenticatorName(itm)).toBe("Phone");
  expect(getAuthenticatorName(Authenticator.create())).toBe("Authenticator");
  expect(getAuthenticatorRef(itm)).toMatchObject({
    uid: "authn-uid",
    name: "authn",
  });

  expect(getAuthenticatorTypeLabel(Authenticator_Status_Type.TPM)).toBe("TPM");
  expect(getAuthenticatorTypeLabel()).toBe("Unknown");
});

test("actions", () => {
  const { FIDO, TOTP, TPM } = Authenticator_Status_Type;
  const main = getAuthenticator("main", TPM, true);
  const list = ListAuthenticatorResponse.create({
    mainAuthenticatorRef: { uid: "main-uid" },
    supportedTypes: [TOTP],
  });

  expect(isMainAuthenticator(main, list)).toBe(true);
  expect(isMainAuthenticator(main)).toBe(false);
  expect(isMainAuthenticator(Authenticator.create(), list)).toBe(false);

  expect(canVerify(main, list)).toBe(true);
  expect(canVerify(getAuthenticator("tpm", TPM, true), list)).toBe(false);
  expect(canVerify(getAuthenticator("totp", TOTP, true), list)).toBe(true);
  expect(canVerify(getAuthenticator("totp", TOTP, false), list)).toBe(false);
  expect(canVerify(getAuthenticator("fido", FIDO, true), list)).toBe(false);

  expect(
    canFinishRegistration(getAuthenticator("totp", TOTP, false), list),
  ).toBe(true);
  expect(
    canFinishRegistration(getAuthenticator("totp", TOTP, true), list),
  ).toBe(false);
  expect(
    canFinishRegistration(getAuthenticator("tpm", TPM, false), list),
  ).toBe(false);
});

test("getTOTPSecret", () => {
  expect(
    getTOTPSecret("otpauth://totp/Octelium:user?secret=ABC&issuer=Octelium"),
  ).toBe("ABC");

  for (const itm of ["", "invalid", "https://example.com?secret=ABC", "otpauth://totp/a"]) {
    expect(getTOTPSecret(itm)).toBeUndefined();
  }
});

test("getDisplayNameError", () => {
  expect(getDisplayNameError("")).toBeUndefined();
  expect(getDisplayNameError(" Work phone #1 ")).toBeUndefined();
  expect(getDisplayNameError("a".repeat(120))).toBeUndefined();
  expect(getDisplayNameError("a".repeat(121))).toBeDefined();
  expect(getDisplayNameError("téléphone")).toBeDefined();
});
