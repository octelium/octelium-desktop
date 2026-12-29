import ActionButton from "@/components/ActionButton";
import ExternalLink from "@/components/ExternalLink";
import LogoMain from "@/components/LogoMain";
import { setDataDisclosure } from "@/features/prefs/slice";
import { useAppDispatch } from "@/utils/hooks";
import { DATA_DISCLOSURE_VERSION, PRIVACY_POLICY_URL } from "@/utils/privacy";
import { ArrowRight, Fingerprint, HardDrive, Network, ShieldCheck } from "lucide-react";

const ITEMS = [
  {
    title: "Traffic and DNS",
    Icon: Network,
    text: "The traffic and the DNS queries of the resources of your Cluster are sent to it through an encrypted tunnel. The rest of your traffic does not go through Octelium. Your other DNS queries are only sent to the Cluster if you choose Full DNS in the settings.",
  },
  {
    title: "Sign in",
    Icon: Fingerprint,
    text: "The Cluster receives your credentials, your IP address, the version of this app, the name of this Mac, the type of its operating system and an identifier that this app generates for it. They are used to authenticate you and to enforce the access policies of the Cluster.",
  },
  {
    title: "Stored on this Mac",
    Icon: HardDrive,
    text: "The domains of your Clusters, their settings and your Session tokens are stored encrypted. Signing out removes the Session tokens.",
  },
  {
    title: "No telemetry",
    Icon: ShieldCheck,
    text: "The developer of Octelium does not collect, sell or share any data. This app has no telemetry, analytics or ads. Whoever hosts your Cluster decides what it logs and how long the logs are kept.",
  },
];

const DataDisclosure = () => {
  const dispatch = useAppDispatch();

  return (
    <section className="m-auto flex w-full max-w-[34rem] flex-col px-6 py-8">
      <header className="mb-6 flex flex-col items-center text-center">
        <LogoMain />
        <h1 className="text-2xl font-bold tracking-[-0.01em] text-balance text-strong">
          How Octelium uses your data
        </h1>
        <p className="mt-2 text-ui leading-6 font-normal text-muted">
          Octelium uses a VPN to connect this Mac to an Octelium Cluster that is
          hosted by you or your organization. Your data is only sent to that
          Cluster.
        </p>
      </header>

      <ul className="m-0 mb-6 flex list-none flex-col gap-4 p-0">
        {ITEMS.map((item) => (
          <li key={item.title} className="flex items-start gap-3">
            <item.Icon size={16} className="mt-0.5 flex-none text-muted" aria-hidden />
            <div className="min-w-0">
              <div className="text-ui font-semibold text-strong">{item.title}</div>
              <p className="mt-0.5 text-xs leading-5 text-body">{item.text}</p>
            </div>
          </li>
        ))}
      </ul>

      <ActionButton
        label="Agree and continue"
        Icon={ArrowRight}
        onClick={() =>
          dispatch(setDataDisclosure({ version: DATA_DISCLOSURE_VERSION }))
        }
      />

      <p className="mt-4 text-center text-xs leading-5 font-normal text-muted">
        <ExternalLink
          href={PRIVACY_POLICY_URL}
          className="font-medium text-strong hover:underline"
        >
          Privacy Policy
        </ExternalLink>
      </p>
    </section>
  );
};

export default DataDisclosure;
