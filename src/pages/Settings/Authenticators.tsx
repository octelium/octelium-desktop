import { EmptyState, ErrorState, LoadingState } from "@/components/AsyncState";
import { IconTile, SectionCard } from "@/components/Card";
import ConfirmModal from "@/components/ConfirmModal";
import CopyText from "@/components/CopyText";
import Label from "@/components/Label";
import Notice from "@/components/Notice";
import TimeAgo from "@/components/TimeAgo";
import {
  authenticateWithAuthenticator,
  createAuthenticator,
  deleteAuthenticator,
  getErrorMessage,
  listAuthenticator,
  registerAuthenticatorBegin,
  registerAuthenticatorFinish,
  updateAuthenticator,
} from "@/features/daemon/actions";
import { useDomainState } from "@/features/daemon/hooks";
import type { ListAuthenticatorResponse } from "@/gen/client/daemonv1";
import { toRFC3339 } from "@/utils";
import {
  MAX_DISPLAY_NAME_LEN,
  TOTP_CODE_LEN,
  canFinishRegistration,
  canVerify,
  getAuthenticatorName,
  getAuthenticatorTypeLabel,
  getDisplayNameError,
  getTOTPSecret,
  isMainAuthenticator,
} from "@/utils/authenticator";
import { isAuthenticated } from "@/utils/daemon";
import { ActionIcon, Button, PinInput, TextInput, Tooltip } from "@mantine/core";
import {
  Authenticator_Status_Type,
  type Authenticator,
} from "@octelium/apis/main/authv1";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Cpu,
  Info,
  KeyRound,
  Pencil,
  ShieldCheck,
  Smartphone,
  Trash2,
  type LucideIcon,
} from "lucide-react";
import { QRCodeSVG } from "qrcode.react";
import { useState } from "react";

const ICONS: Partial<Record<Authenticator_Status_Type, LucideIcon>> = {
  [Authenticator_Status_Type.FIDO]: KeyRound,
  [Authenticator_Status_Type.TOTP]: Smartphone,
  [Authenticator_Status_Type.TPM]: Cpu,
};

const ADD_TITLES: Partial<Record<Authenticator_Status_Type, string>> = {
  [Authenticator_Status_Type.TOTP]: "Add an authenticator app",
  [Authenticator_Status_Type.TPM]: "Add the TPM of this device",
};

type Action =
  | { type: "setup"; kind: Authenticator_Status_Type; item?: Authenticator }
  | { type: "verify" | "rename" | "delete"; item: Authenticator };

const getQueryKey = (domain: string) => ["daemon/listAuthenticator", domain];

const AuthenticatorIcon = (props: {
  type?: Authenticator_Status_Type;
  size: number;
}) => {
  const Icon = ICONS[props.type ?? Authenticator_Status_Type.TYPE_UNKNOWN];
  return Icon ? (
    <Icon size={props.size} strokeWidth={2} aria-hidden />
  ) : (
    <ShieldCheck size={props.size} strokeWidth={2} aria-hidden />
  );
};

const CodeInput = (props: {
  value: string;
  disabled: boolean;
  onChange: (value: string) => void;
  onComplete: (value: string) => void;
}) => (
  <PinInput
    length={TOTP_CODE_LEN}
    type="number"
    oneTimeCode
    autoFocus
    aria-label="Code"
    placeholder=""
    value={props.value}
    disabled={props.disabled}
    onChange={props.onChange}
    onComplete={props.onComplete}
  />
);

const NameInput = (props: {
  value: string;
  placeholder: string;
  disabled: boolean;
  onChange: (value: string) => void;
}) => (
  <TextInput
    label="Name"
    description="Optional. It helps you recognize this Authenticator."
    placeholder={props.placeholder}
    maxLength={MAX_DISPLAY_NAME_LEN}
    data-autofocus
    value={props.value}
    disabled={props.disabled}
    error={getDisplayNameError(props.value)}
    onChange={(event) => props.onChange(event.currentTarget.value)}
  />
);

const SetupModal = (props: {
  domain: string;
  type: Authenticator_Status_Type;
  item?: Authenticator;
  onClose: () => void;
}) => {
  const { domain, type, onClose } = props;
  const queryClient = useQueryClient();
  const [item, setItem] = useState(props.item);
  const [name, setName] = useState("");
  const [url, setURL] = useState<string | undefined>(undefined);
  const [code, setCode] = useState("");
  const isTOTP = type === Authenticator_Status_Type.TOTP;

  const onSettled = () =>
    queryClient.invalidateQueries({ queryKey: getQueryKey(domain) });

  const mutationBegin = useMutation({
    mutationFn: async () => {
      let itm = item;
      if (!itm) {
        itm = await createAuthenticator(domain, type, name.trim());
        setItem(itm);
      }

      return await registerAuthenticatorBegin(domain, itm);
    },
    onMutate: () => mutationFinish.reset(),
    onSuccess: (ret) => {
      if (!isTOTP) {
        onClose();
        return;
      }
      setURL(ret);
    },
    onSettled,
  });

  const mutationFinish = useMutation({
    mutationFn: async (arg: string) => {
      if (!item) {
        return;
      }
      await registerAuthenticatorFinish(domain, item, arg);
    },
    onSuccess: onClose,
    onError: () => {
      setCode("");
      setURL(undefined);
    },
    onSettled,
  });

  const isRestart = mutationFinish.isError;
  const mutation = url || isRestart ? mutationFinish : mutationBegin;
  const secret = url ? getTOTPSecret(url) : undefined;

  return (
    <ConfirmModal
      opened
      onClose={onClose}
      onConfirm={() => {
        if (!url) {
          if (!getDisplayNameError(name)) {
            mutationBegin.mutate();
          }
        } else if (code.length === TOTP_CODE_LEN) {
          mutationFinish.mutate(code);
        }
      }}
      title={
        item
          ? `Set up ${getAuthenticatorName(item)}`
          : (ADD_TITLES[type] ?? "Add an Authenticator")
      }
      confirmLabel={url ? "Verify" : mutation.isError ? "Try again" : "Continue"}
      icon={<AuthenticatorIcon type={type} size={14} />}
      isPending={mutation.isPending}
      error={mutation.isError ? getErrorMessage(mutation.error) : undefined}
    >
      {url ? (
        <div className="flex flex-col items-center gap-4">
          <p className="m-0">
            Scan the QR code with an app such as Google Authenticator, then
            enter the {TOTP_CODE_LEN}-digit code it shows.
          </p>
          <div className="rounded-xl bg-white p-3">
            <QRCodeSVG value={url} size={176} title="Setup QR code" />
          </div>
          {secret && (
            <div className="flex max-w-full flex-col items-center text-xs text-muted">
              Cannot scan it? Enter this key in the app:
              <CopyText value={secret} label="Copy the key" />
            </div>
          )}
          <CodeInput
            value={code}
            disabled={mutationFinish.isPending}
            onChange={setCode}
            onComplete={(value) => mutationFinish.mutate(value)}
          />
        </div>
      ) : (
        <div className="flex flex-col gap-4">
          <p className="m-0">
            {isRestart
              ? "The QR code can no longer be used. Delete the entry you just added in the app, then try again to get a new one."
              : isTOTP
                ? "Use an app on your phone to generate codes that verify your identity."
                : "Use the security chip of this device to renew your Session. It can only be used from this device and it can take a minute to set up."}
          </p>
          {!item && (
            <NameInput
              value={name}
              placeholder={isTOTP ? "My phone" : "My laptop"}
              disabled={mutationBegin.isPending}
              onChange={setName}
            />
          )}
        </div>
      )}
    </ConfirmModal>
  );
};

const VerifyModal = (props: {
  domain: string;
  item: Authenticator;
  onClose: () => void;
}) => {
  const { domain, item, onClose } = props;
  const [code, setCode] = useState("");
  const isTOTP = item.status?.type === Authenticator_Status_Type.TOTP;

  const mutation = useMutation({
    mutationFn: async (arg?: string) => {
      await authenticateWithAuthenticator(domain, item, arg);
    },
    onSuccess: onClose,
    onError: () => setCode(""),
  });

  return (
    <ConfirmModal
      opened
      onClose={onClose}
      onConfirm={() => {
        if (!isTOTP) {
          mutation.mutate(undefined);
        } else if (code.length === TOTP_CODE_LEN) {
          mutation.mutate(code);
        }
      }}
      title={`Verify with ${getAuthenticatorName(item)}`}
      confirmLabel="Verify"
      icon={<ShieldCheck size={14} strokeWidth={2.25} aria-hidden />}
      isPending={mutation.isPending}
      error={mutation.isError ? getErrorMessage(mutation.error) : undefined}
    >
      {isTOTP ? (
        <div className="flex flex-col items-center gap-4">
          <p className="m-0">
            Enter the {TOTP_CODE_LEN}-digit code shown by your authenticator
            app.
          </p>
          <CodeInput
            value={code}
            disabled={mutation.isPending}
            onChange={setCode}
            onComplete={(value) => mutation.mutate(value)}
          />
        </div>
      ) : (
        "Renew your Session with the TPM of this device now."
      )}
    </ConfirmModal>
  );
};

const RenameModal = (props: {
  domain: string;
  item: Authenticator;
  onClose: () => void;
}) => {
  const { domain, item, onClose } = props;
  const queryClient = useQueryClient();
  const [name, setName] = useState(item.spec?.displayName ?? "");

  const mutation = useMutation({
    mutationFn: async () => {
      await updateAuthenticator(domain, item, name.trim());
    },
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: getQueryKey(domain) });
      onClose();
    },
  });

  return (
    <ConfirmModal
      opened
      onClose={onClose}
      onConfirm={() => {
        if (!getDisplayNameError(name)) {
          mutation.mutate();
        }
      }}
      title="Rename the Authenticator"
      confirmLabel="Save"
      icon={<Pencil size={14} strokeWidth={2.25} aria-hidden />}
      isPending={mutation.isPending}
      error={mutation.isError ? getErrorMessage(mutation.error) : undefined}
    >
      <NameInput
        value={name}
        placeholder={item.metadata?.name ?? ""}
        disabled={mutation.isPending}
        onChange={setName}
      />
    </ConfirmModal>
  );
};

const DeleteModal = (props: {
  domain: string;
  item: Authenticator;
  onClose: () => void;
}) => {
  const { domain, item, onClose } = props;
  const queryClient = useQueryClient();

  const mutation = useMutation({
    mutationFn: async () => {
      await deleteAuthenticator(domain, item);
    },
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: getQueryKey(domain) });
      onClose();
    },
  });

  return (
    <ConfirmModal
      opened
      onClose={onClose}
      onConfirm={() => mutation.mutate()}
      title="Delete the Authenticator"
      confirmLabel="Delete"
      color="red"
      icon={<Trash2 size={14} strokeWidth={2.25} aria-hidden />}
      isPending={mutation.isPending}
      error={mutation.isError ? getErrorMessage(mutation.error) : undefined}
    >
      You can no longer verify your identity with{" "}
      <strong className="font-medium text-strong">
        {getAuthenticatorName(item)}
      </strong>{" "}
      at {domain} once it is deleted.
    </ConfirmModal>
  );
};

const AuthenticatorItem = (props: {
  item: Authenticator;
  list?: ListAuthenticatorResponse;
  onAction: (action: Action) => void;
}) => {
  const { item, list, onAction } = props;
  const name = getAuthenticatorName(item);
  const type = item.status?.type ?? Authenticator_Status_Type.TYPE_UNKNOWN;
  const createdAt = toRFC3339(item.metadata?.createdAt);

  return (
    <li className="flex flex-wrap items-center gap-3 border-b border-line-subtle py-3.5 first:pt-0 last:border-b-0 last:pb-0">
      <IconTile>
        <AuthenticatorIcon type={type} size={16} />
      </IconTile>
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-center gap-2">
          <span className="min-w-0 truncate text-ui font-semibold text-strong">
            {name}
          </span>
          {isMainAuthenticator(item, list) && (
            <Label tone="emerald">Used by this Session</Label>
          )}
          {!item.status?.isRegistered && (
            <Label tone="amber">Setup not finished</Label>
          )}
        </div>
        <div className="mt-0.5 text-xs leading-5 text-muted">
          {getAuthenticatorTypeLabel(type)}
          {createdAt && (
            <>
              {" · Added "}
              <TimeAgo rfc3339={createdAt} />
            </>
          )}
        </div>
      </div>
      <div className="flex flex-none items-center gap-1.5">
        {canFinishRegistration(item, list) && (
          <Button
            size="xs"
            onClick={() => onAction({ type: "setup", kind: type, item })}
          >
            Finish setup
          </Button>
        )}
        {canVerify(item, list) && (
          <Button
            size="xs"
            variant="default"
            onClick={() => onAction({ type: "verify", item })}
          >
            Verify
          </Button>
        )}
        <Tooltip label="Rename" withArrow>
          <ActionIcon
            size={28}
            aria-label={`Rename ${name}`}
            onClick={() => onAction({ type: "rename", item })}
          >
            <Pencil size={14} aria-hidden />
          </ActionIcon>
        </Tooltip>
        <Tooltip label="Delete" withArrow>
          <ActionIcon
            size={28}
            color="red"
            aria-label={`Delete ${name}`}
            onClick={() => onAction({ type: "delete", item })}
          >
            <Trash2 size={14} aria-hidden />
          </ActionIcon>
        </Tooltip>
      </div>
    </li>
  );
};

const Authenticators = (props: { domain: string }) => {
  const { domain } = props;
  const signedIn = isAuthenticated(useDomainState(domain));
  const [action, setAction] = useState<Action | undefined>(undefined);
  const onClose = () => setAction(undefined);

  const query = useQuery({
    queryKey: getQueryKey(domain),
    enabled: signedIn,
    queryFn: () => listAuthenticator(domain),
  });

  if (!signedIn) {
    return (
      <Notice
        icon={<Info size={15} aria-hidden />}
        title="Sign in to manage your Authenticators"
      >
        Your Authenticators at {domain} are shown here once you are signed in.
      </Notice>
    );
  }

  if (query.isPending) {
    return <LoadingState label="Loading Authenticators…" />;
  }

  if (query.isError) {
    return (
      <ErrorState
        title="Could not load your Authenticators"
        message={getErrorMessage(query.error)}
        onRetry={() => void query.refetch()}
      />
    );
  }

  const list = query.data;
  const addButtons = list.supportedTypes
    .filter((type) => ADD_TITLES[type])
    .map((type) => (
      <Button
        key={type}
        size="xs"
        variant="default"
        leftSection={<AuthenticatorIcon type={type} size={13} />}
        onClick={() => setAction({ type: "setup", kind: type })}
      >
        {type === Authenticator_Status_Type.TPM ? "Add TPM" : "Add app"}
      </Button>
    ));

  return (
    <div className="flex flex-col gap-4">
      {list.items.length === 0 ? (
        <EmptyState
          title="No Authenticators"
          message="Add an app or the TPM of this device to verify your identity."
          icon={<ShieldCheck size={18} strokeWidth={2} />}
          action={<div className="flex items-center gap-2">{addButtons}</div>}
        />
      ) : (
        <SectionCard
          title="Your Authenticators"
          description={domain}
          icon={<ShieldCheck size={14} strokeWidth={2} />}
          actions={addButtons}
        >
          <ul className="m-0 list-none p-0">
            {list.items.map((item) => (
              <AuthenticatorItem
                key={item.metadata?.uid}
                item={item}
                list={list}
                onAction={setAction}
              />
            ))}
          </ul>
        </SectionCard>
      )}

      {action?.type === "setup" && (
        <SetupModal
          domain={domain}
          type={action.kind}
          item={action.item}
          onClose={onClose}
        />
      )}
      {action?.type === "verify" && (
        <VerifyModal domain={domain} item={action.item} onClose={onClose} />
      )}
      {action?.type === "rename" && (
        <RenameModal domain={domain} item={action.item} onClose={onClose} />
      )}
      {action?.type === "delete" && (
        <DeleteModal domain={domain} item={action.item} onClose={onClose} />
      )}
    </div>
  );
};

export default Authenticators;
