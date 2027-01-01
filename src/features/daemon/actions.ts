import {
  AuthenticateRequest,
  AuthenticateWithAuthenticatorRequest,
  CancelOperationRequest,
  ConnectRequest,
  CreateAuthenticatorRequest,
  DeleteAuthenticatorRequest,
  DeleteDomainRequest,
  DisconnectRequest,
  ListAuthenticatorRequest,
  LogoutRequest,
  RegisterAuthenticatorBeginRequest,
  RegisterAuthenticatorFinishRequest,
  UpdateAuthenticatorRequest,
  UpdateDomainSettingsRequest,
  type ConnectionOptions,
  type DomainSettings,
  type ListAuthenticatorResponse,
  type Operation,
} from "@/gen/client/daemonv1";
import { getAuthenticatorRef } from "@/utils/authenticator";
import { getClientDaemon } from "@/utils/client";
import { clearDomainSession } from "@/utils/session";
import { getRpcError } from "@/utils/transport";
import type {
  Authenticator,
  Authenticator_Status_Type,
} from "@octelium/apis/main/authv1";

export const API_MAJOR_VERSION = 1;
export const AUTHENTICATOR_API_MINOR_VERSION = 2;

export const authenticateBrowser = async (
  domain: string,
  scopes?: string[],
): Promise<Operation> => {
  const { response } = await getClientDaemon().authenticate(
    AuthenticateRequest.create({
      domain,
      scopes: scopes ?? [],
      type: { oneofKind: "browser", browser: {} },
    }),
  );

  await clearDomainSession(response.domain || domain);
  return response;
};

export const authenticateToken = async (
  domain: string,
  authenticationToken: string,
  scopes?: string[],
): Promise<Operation> => {
  const { response } = await getClientDaemon().authenticate(
    AuthenticateRequest.create({
      domain,
      scopes: scopes ?? [],
      type: {
        oneofKind: "authenticationToken",
        authenticationToken: { authenticationToken },
      },
    }),
  );

  await clearDomainSession(response.domain || domain);
  return response;
};

export const connect = async (
  domain: string,
  options?: ConnectionOptions,
): Promise<Operation> => {
  const { response } = await getClientDaemon().connect(
    ConnectRequest.create({ domain, options }),
  );

  return response;
};

export const disconnect = async (domain: string): Promise<Operation> => {
  const { response } = await getClientDaemon().disconnect(
    DisconnectRequest.create({ domain }),
  );

  return response;
};

export const logout = async (domain: string): Promise<Operation> => {
  const { response } = await getClientDaemon().logout(
    LogoutRequest.create({ domain }),
  );

  await clearDomainSession(domain);
  return response;
};

export const deleteDomain = async (domain: string): Promise<Operation> => {
  const { response } = await getClientDaemon().deleteDomain(
    DeleteDomainRequest.create({ domain }),
  );

  await clearDomainSession(domain);
  return response;
};

export const cancelOperation = async (id: string): Promise<Operation> => {
  const { response } = await getClientDaemon().cancelOperation(
    CancelOperationRequest.create({ id }),
  );

  return response;
};

export const updateDomainSettings = async (
  domain: string,
  settings: DomainSettings,
): Promise<DomainSettings> => {
  const { response } = await getClientDaemon().updateDomainSettings(
    UpdateDomainSettingsRequest.create({ domain, settings }),
  );

  return response;
};

export const listAuthenticator = async (
  domain: string,
): Promise<ListAuthenticatorResponse> => {
  const { response } = await getClientDaemon().listAuthenticator(
    ListAuthenticatorRequest.create({ domain }),
  );

  return response;
};

export const createAuthenticator = async (
  domain: string,
  type: Authenticator_Status_Type,
  displayName: string,
): Promise<Authenticator> => {
  const { response } = await getClientDaemon().createAuthenticator(
    CreateAuthenticatorRequest.create({ domain, type, displayName }),
  );

  return response;
};

export const updateAuthenticator = async (
  domain: string,
  authenticator: Authenticator,
  displayName: string,
): Promise<Authenticator> => {
  const { response } = await getClientDaemon().updateAuthenticator(
    UpdateAuthenticatorRequest.create({
      domain,
      authenticatorRef: getAuthenticatorRef(authenticator),
      displayName,
    }),
  );

  return response;
};

export const deleteAuthenticator = async (
  domain: string,
  authenticator: Authenticator,
): Promise<void> => {
  await getClientDaemon().deleteAuthenticator(
    DeleteAuthenticatorRequest.create({
      domain,
      authenticatorRef: getAuthenticatorRef(authenticator),
    }),
  );
};

export const registerAuthenticatorBegin = async (
  domain: string,
  authenticator: Authenticator,
): Promise<string | undefined> => {
  const { response } = await getClientDaemon().registerAuthenticatorBegin(
    RegisterAuthenticatorBeginRequest.create({
      domain,
      authenticatorRef: getAuthenticatorRef(authenticator),
    }),
  );

  return response.type.oneofKind === "totp"
    ? response.type.totp.url
    : undefined;
};

export const registerAuthenticatorFinish = async (
  domain: string,
  authenticator: Authenticator,
  code: string,
): Promise<Authenticator> => {
  const { response } = await getClientDaemon().registerAuthenticatorFinish(
    RegisterAuthenticatorFinishRequest.create({
      domain,
      authenticatorRef: getAuthenticatorRef(authenticator),
      type: { oneofKind: "totp", totp: { code } },
    }),
  );

  return response;
};

export const authenticateWithAuthenticator = async (
  domain: string,
  authenticator: Authenticator,
  code?: string,
): Promise<void> => {
  await getClientDaemon().authenticateWithAuthenticator(
    AuthenticateWithAuthenticatorRequest.create({
      domain,
      authenticatorRef: getAuthenticatorRef(authenticator),
      type: code
        ? { oneofKind: "totp", totp: { code } }
        : { oneofKind: undefined },
    }),
  );
};

export const getErrorMessage = (arg: unknown): string => {
  const err = getRpcError(arg);
  return err.message !== "" ? err.message : err.code;
};
