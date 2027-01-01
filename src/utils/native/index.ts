import { invoke, isTauri } from "@tauri-apps/api/core";

export type AppEngine = "liboctelium" | "daemon";

export type AppBackend = "daemon" | "extension";

export type AppInfo = {
  version: string;
  platform: string;
  arch: string;
  engine: AppEngine;
  backend: AppBackend;
  daemonAddress?: string | null;
};

export type PolicyInfo = {
  isManaged: boolean;
  organizationName?: string | null;
  clusterDomains?: string[] | null;
  requireBrowserSignIn: boolean;
  autoConnect?: boolean | null;
  tunnelMode?: number | null;
  l3Mode?: number | null;
  dnsMode?: number | null;
  launchAtLogin?: boolean | null;
  checkForUpdates?: boolean | null;
  errors: string[];
};

export type TrayDomain = {
  domain: string;
  connected: boolean;
  busy: boolean;
  authenticated: boolean;
  authenticationRequired: boolean;
  state: string;
};

export type TraySummary = {
  available: boolean;
  domains: TrayDomain[];
  dark: boolean;
};

export const isNative = (): boolean => isTauri();

export const getAppInfo = async (): Promise<AppInfo> =>
  invoke<AppInfo>("get_app_info");

export const getPolicy = async (): Promise<PolicyInfo> =>
  invoke<PolicyInfo>("get_policy");

export const openExternal = async (url: string): Promise<void> =>
  invoke("open_external", { url });

export const openLoginURL = async (
  operationId: string,
  url: string,
): Promise<void> => invoke("open_login_url", { operationId, url });

export const getLaunchAtLogin = async (): Promise<boolean> =>
  invoke<boolean>("get_launch_at_login");

export const setLaunchAtLogin = async (enabled: boolean): Promise<void> =>
  invoke("set_launch_at_login", { enabled });

export const updateTray = async (summary: TraySummary): Promise<void> =>
  invoke("update_tray", { summary });

export const notify = async (title: string, body: string): Promise<void> =>
  invoke("notify", { title, body });

export const quitApp = async (): Promise<void> => invoke("quit_app");

export const showWindow = async (): Promise<void> => invoke("show_window");
