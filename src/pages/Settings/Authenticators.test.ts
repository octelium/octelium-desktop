import { useDomainState } from "@/features/daemon/hooks";
import {
  AuthenticationStatus_State,
  DomainState,
  ListAuthenticatorResponse,
} from "@/gen/client/daemonv1";
import { MantineProvider } from "@mantine/core";
import { Authenticator_Status_Type } from "@octelium/apis/main/authv1";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, test, vi } from "vitest";

import Authenticators from "./Authenticators";

vi.mock("@/features/daemon/hooks", () => ({ useDomainState: vi.fn() }));
vi.mock("@/features/daemon/actions", () => ({}));

const DOMAIN = "example.com";

const setState = (state: AuthenticationStatus_State) => {
  vi.mocked(useDomainState).mockReturnValue(
    DomainState.create({ domain: DOMAIN, authentication: { state } }),
  );
};

const render = (list?: ListAuthenticatorResponse) => {
  const client = new QueryClient();
  if (list) {
    client.setQueryData(["daemon/listAuthenticator", DOMAIN], list);
  }

  return renderToStaticMarkup(
    createElement(
      MantineProvider,
      null,
      createElement(
        QueryClientProvider,
        { client },
        createElement(Authenticators, { domain: DOMAIN }),
      ),
    ),
  );
};

beforeEach(() => {
  setState(AuthenticationStatus_State.AUTHENTICATED);
});

test("signed out", () => {
  setState(AuthenticationStatus_State.LOGGED_OUT);
  const ret = render(ListAuthenticatorResponse.create());
  expect(ret).toContain("Sign in to manage your Authenticators");
  expect(ret).not.toContain("No Authenticators");
});

test("empty", () => {
  const { TOTP, TPM } = Authenticator_Status_Type;
  expect(render()).toContain("Loading Authenticators");

  const ret = render(
    ListAuthenticatorResponse.create({ supportedTypes: [TOTP] }),
  );
  expect(ret).toContain("No Authenticators");
  expect(ret).toContain("Add app");
  expect(ret).not.toContain("Add TPM");

  expect(
    render(ListAuthenticatorResponse.create({ supportedTypes: [TOTP, TPM] })),
  ).toContain("Add TPM");
});

test("list", () => {
  const { FIDO, TOTP, TPM } = Authenticator_Status_Type;
  const ret = render(
    ListAuthenticatorResponse.create({
      supportedTypes: [TOTP, TPM],
      mainAuthenticatorRef: { uid: "tpm-uid" },
      items: [
        {
          metadata: { uid: "tpm-uid", name: "tpm-1" },
          spec: { displayName: "Laptop" },
          status: { type: TPM, isRegistered: true },
        },
        {
          metadata: { uid: "totp-uid", name: "totp-1" },
          spec: {},
          status: { type: TOTP, isRegistered: false },
        },
        {
          metadata: { uid: "fido-uid", name: "fido-1" },
          spec: {},
          status: { type: FIDO, isRegistered: true },
        },
      ],
    }),
  );

  for (const itm of ["Laptop", "totp-1", "fido-1", "Security key"]) {
    expect(ret).toContain(itm);
  }
  for (const itm of [
    "Used by this Session",
    "Setup not finished",
    "Finish setup",
    ">Verify<",
    'aria-label="Delete Laptop"',
  ]) {
    expect(ret.split(itm)).toHaveLength(2);
  }
});
