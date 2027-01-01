import {
  getLaunchAtLogin,
  getPolicy,
  isNative,
  setLaunchAtLogin,
  type PolicyInfo,
} from "@/utils/native";
import { useQuery } from "@tanstack/react-query";
import { useEffect } from "react";

const REFETCH_INTERVAL_MS = 30 * 1000;

export const usePolicy = (): PolicyInfo | undefined => {
  const { data } = useQuery({
    queryKey: ["native", "policy"],
    enabled: isNative(),
    staleTime: REFETCH_INTERVAL_MS,
    refetchInterval: REFETCH_INTERVAL_MS,
    refetchIntervalInBackground: true,
    networkMode: "always",
    queryFn: getPolicy,
  });

  return data;
};

export const useManagedLaunchAtLogin = () => {
  const launchAtLogin = usePolicy()?.launchAtLogin;

  useEffect(() => {
    if (typeof launchAtLogin !== "boolean") {
      return;
    }

    void getLaunchAtLogin()
      .then(async (ret) => {
        if (ret !== launchAtLogin) {
          await setLaunchAtLogin(launchAtLogin);
        }
      })
      .catch(() => {});
  }, [launchAtLogin]);
};
