import { getAppInfo, isNative, type AppInfo } from "@/utils/native";
import { useQuery } from "@tanstack/react-query";

export const useAppInfo = (): AppInfo | undefined => {
  const { data } = useQuery({
    queryKey: ["native", "app-info"],
    enabled: isNative(),
    staleTime: Infinity,
    queryFn: getAppInfo,
  });

  return data;
};
