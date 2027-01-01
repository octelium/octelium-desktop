import PageHeader from "@/components/PageHeader";
import { AUTHENTICATOR_API_MINOR_VERSION } from "@/features/daemon/actions";
import { useAppSelector } from "@/utils/hooks";
import { SegmentedControl } from "@mantine/core";
import { useSearchParams } from "react-router-dom";
import Clusters from "../Clusters";
import AppSettings from "./App";
import Authenticators from "./Authenticators";
import Domain from "./Domain";

type Section = "application" | "cluster" | "authenticators" | "clusters";

const details: Record<Section, { description: string }> = {
  application: {
    description:
      "Preferences for this desktop application, independent of any Cluster.",
  },
  cluster: {
    description:
      "Connection policy for the selected Cluster. Changes apply on the next Connection.",
  },
  authenticators: {
    description:
      "Authenticators that verify your identity at the selected Cluster.",
  },
  clusters: {
    description:
      "Add, select, sign out of, or remove Cluster domains from this device.",
  },
};

const Settings = () => {
  const [searchParams, setSearchParams] = useSearchParams();
  const domain = useAppSelector((state) => state.daemon.selectedDomain);
  const daemonAvailable = useAppSelector(
    (state) => state.daemon.availability === "available",
  );
  const hasAuthenticators = useAppSelector(
    (state) =>
      (state.daemon.info?.apiMinorVersion ?? 0) >=
      AUTHENTICATOR_API_MINOR_VERSION,
  );
  const requested = searchParams.get("section");
  const section: Section =
    requested === "clusters" && daemonAvailable
      ? "clusters"
      : (requested === "cluster" ||
            (requested === "authenticators" && hasAuthenticators)) &&
          daemonAvailable &&
          domain
        ? requested
        : "application";

  const setSection = (value: string) => {
    setSearchParams(
      value === "application" ? {} : { section: value },
      { replace: true },
    );
  };

  return (
    <div className="w-full">
      <PageHeader title="Settings" description={details[section].description} />

      <SegmentedControl
        className="mb-5"
        value={section}
        onChange={setSection}
        data={[
          { label: "Application", value: "application" },
          {
            label: "Cluster",
            value: "cluster",
            disabled: !daemonAvailable || !domain,
          },
          ...(hasAuthenticators
            ? [
                {
                  label: "Authenticators",
                  value: "authenticators",
                  disabled: !daemonAvailable || !domain,
                },
              ]
            : []),
          { label: "Clusters", value: "clusters", disabled: !daemonAvailable },
        ]}
      />

      {section === "application" && <AppSettings />}
      {section === "cluster" && (
        <div className="max-w-3xl">
          <Domain />
        </div>
      )}
      {section === "authenticators" && domain && (
        <div className="max-w-3xl">
          <Authenticators key={domain} domain={domain} />
        </div>
      )}
      {section === "clusters" && (
        <div className="max-w-3xl">
          <Clusters embedded />
        </div>
      )}
    </div>
  );
};

export default Settings;
