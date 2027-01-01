import {
  Authenticator_Status_Type,
  type Authenticator,
} from "@octelium/apis/main/authv1";
import { ObjectReference } from "@octelium/apis/main/metav1";
import type { ListAuthenticatorResponse } from "@/gen/client/daemonv1";

export const TOTP_CODE_LEN = 6;
export const MAX_DISPLAY_NAME_LEN = 120;

export const getAuthenticatorRef = (arg: Authenticator): ObjectReference =>
  ObjectReference.create({
    apiVersion: arg.apiVersion,
    kind: arg.kind,
    uid: arg.metadata?.uid,
    name: arg.metadata?.name,
  });

export const getAuthenticatorName = (arg: Authenticator): string =>
  arg.spec?.displayName || arg.metadata?.name || "Authenticator";

export const getAuthenticatorTypeLabel = (
  arg?: Authenticator_Status_Type,
): string => {
  switch (arg) {
    case Authenticator_Status_Type.FIDO:
      return "Security key";
    case Authenticator_Status_Type.TOTP:
      return "Authenticator app";
    case Authenticator_Status_Type.TPM:
      return "TPM";
    default:
      return "Unknown";
  }
};

export const isMainAuthenticator = (
  arg: Authenticator,
  list?: ListAuthenticatorResponse,
): boolean =>
  !!arg.metadata?.uid && arg.metadata.uid === list?.mainAuthenticatorRef?.uid;

export const canFinishRegistration = (
  arg: Authenticator,
  list?: ListAuthenticatorResponse,
): boolean =>
  !!arg.status &&
  !arg.status.isRegistered &&
  !!list?.supportedTypes.includes(arg.status.type);

export const canVerify = (
  arg: Authenticator,
  list?: ListAuthenticatorResponse,
): boolean => {
  if (!arg.status?.isRegistered) {
    return false;
  }

  switch (arg.status.type) {
    case Authenticator_Status_Type.TOTP:
      return true;
    case Authenticator_Status_Type.TPM:
      return isMainAuthenticator(arg, list);
    default:
      return false;
  }
};

export const getTOTPSecret = (url: string): string | undefined => {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "otpauth:") {
      return undefined;
    }

    return parsed.searchParams.get("secret") || undefined;
  } catch {
    return undefined;
  }
};

export const getDisplayNameError = (arg: string): string | undefined => {
  const name = arg.trim();
  if (name.length > MAX_DISPLAY_NAME_LEN) {
    return `Use at most ${MAX_DISPLAY_NAME_LEN} characters.`;
  }

  for (const c of name) {
    if (c.charCodeAt(0) > 127) {
      return "Use only letters, digits and symbols of the English keyboard.";
    }
  }

  return undefined;
};
