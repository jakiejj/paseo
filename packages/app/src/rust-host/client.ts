import { z } from "zod";
import {
  PluginListItemSchema,
  PluginLogEntrySchema,
  type PluginListItem,
  type PluginLogEntry,
} from "@getpaseo/protocol/messages";
import type { DaemonServerInfo } from "@/stores/session-store";
import { useSessionStore } from "@/stores/session-store";

// Surfaces that only the Rust daemon has. The app reaches them through the Rust adapter
// (rust/app-adapter), which stands in for @getpaseo/client in the `rust` app variant or when the
// bundle is built with PASEO_RS_ADAPTER=1. The real client does not have these methods, so the
// app finds them by name and parses what they return.

export { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";

export type RustHostFeature =
  | "agentHolderRestart"
  | "providerCliUpdate"
  | "ntfyNotifications"
  | "projectTrust"
  | "groqTextToSpeech"
  | "groqSpeechToText"
  | "nativePluginManagement";

export function hostHasRustFeature(
  serverInfo: DaemonServerInfo | null | undefined,
  feature: RustHostFeature,
): boolean {
  const features: Record<string, unknown> | undefined = serverInfo?.features;
  return features?.[feature] === true;
}

export function useRustHostFeature(serverId: string | null | undefined, feature: RustHostFeature) {
  const normalizedServerId = serverId?.trim() ?? "";
  return useSessionStore((state) =>
    hostHasRustFeature(state.sessions[normalizedServerId]?.serverInfo, feature),
  );
}

const NotifyConfigSchema = z.object({
  enabled: z.boolean(),
  topic: z.string(),
  server: z.string(),
  subscribe_url: z.string(),
  unreached: z.array(z.string()).optional(),
});
export type NotifyConfig = z.infer<typeof NotifyConfigSchema>;

/** `notify.config.set`: an absent `topic`/`server` stays unchanged, `""` clears the override. */
export interface NotifyConfigInput {
  enabled: boolean;
  topic?: string;
  server?: string;
}

export function rustDaemonStatusQueryKey(serverId: string) {
  return ["rust-host-daemon-status", serverId] as const;
}

const DaemonStatusSchema = z.object({
  host_id: z.string(),
  host_name: z.string(),
  version: z.string(),
  revision: z.string().optional(),
  uptime_secs: z.number(),
  home: z.string(),
  listen: z.string(),
  log_file: z.string(),
});
export type RustDaemonStatus = z.infer<typeof DaemonStatusSchema>;

// The adapter's `listHosts` maps cluster members (`host.list`) onto the old host directory.
const ClusterHostsSchema = z.object({
  hosts: z.array(
    z.object({
      serverId: z.string(),
      label: z.string(),
      status: z.string(),
      version: z.string().nullish(),
      revision: z.string().nullish(),
      versionLabel: z.string().nullish(),
    }),
  ),
});
export type ClusterHost = z.infer<typeof ClusterHostsSchema>["hosts"][number];

// `groq.key.status` / `groq.key.set`: never carries the key itself.
const GroqKeyStatusSchema = z.object({
  set: z.boolean(),
  source: z.enum(["config", "stored", "none"]),
});
export type GroqKeyStatus = z.infer<typeof GroqKeyStatusSchema>;

const NotifySubscribeUrlSchema = z.object({
  url: z.string(),
  app_url: z.string(),
  topic: z.string(),
  server: z.string(),
});
export type NotifySubscribeUrl = z.infer<typeof NotifySubscribeUrlSchema>;

const ProjectTrustSchema = z.object({
  trusted: z.boolean(),
  hash: z.string().nullable(),
  sections: z.array(z.string()),
});
export type ProjectTrust = z.infer<typeof ProjectTrustSchema>;

export interface RustHostClient {
  listPlugins(): Promise<PluginListItem[]>;
  enablePlugin(pluginId: string): Promise<PluginListItem>;
  disablePlugin(pluginId: string): Promise<PluginListItem>;
  reloadPlugin(pluginId: string): Promise<PluginListItem>;
  getPluginLogs(pluginId: string): Promise<PluginLogEntry[]>;
  getNotifyConfig(): Promise<NotifyConfig>;
  setNotifyConfig(input: NotifyConfigInput): Promise<NotifyConfig>;
  getNotifySubscribeUrl(): Promise<NotifySubscribeUrl>;
  getDaemonStatus(): Promise<RustDaemonStatus>;
  listClusterHosts(): Promise<ClusterHost[]>;
  getGroqKeyStatus(): Promise<GroqKeyStatus>;
  /**
   * Store this host's Groq key; `""` clears it. Rejects with code `conflict` when config.toml sets
   * the key. The adapter re-sends server_info afterwards, so the dictation capability follows.
   */
  setGroqKey(key: string): Promise<GroqKeyStatus>;
  getProjectTrustStatus(path: string): Promise<ProjectTrust>;
  trustProject(path: string, hash: string): Promise<ProjectTrust>;
}

interface RustHostMethods {
  listPlugins(): Promise<unknown>;
  enablePlugin(pluginId: string): Promise<unknown>;
  disablePlugin(pluginId: string): Promise<unknown>;
  reloadPlugin(pluginId: string): Promise<unknown>;
  getPluginLogs(pluginId: string): Promise<unknown>;
  getNotifyConfig(): Promise<unknown>;
  setNotifyConfig(input: NotifyConfigInput): Promise<unknown>;
  getNotifySubscribeUrl(): Promise<unknown>;
  getDaemonStatus(): Promise<unknown>;
  listHosts(): Promise<unknown>;
  getGroqKeyStatus(): Promise<unknown>;
  setGroqKey(key: string): Promise<unknown>;
  getProjectTrustStatus(path: string): Promise<unknown>;
  trustProject(path: string, options: { hash: string }): Promise<unknown>;
}

const RUST_HOST_METHODS = [
  "listPlugins",
  "enablePlugin",
  "disablePlugin",
  "reloadPlugin",
  "getPluginLogs",
  "getNotifyConfig",
  "setNotifyConfig",
  "getNotifySubscribeUrl",
  "getDaemonStatus",
  "listHosts",
  "getGroqKeyStatus",
  "setGroqKey",
  "getProjectTrustStatus",
  "trustProject",
] as const satisfies readonly (keyof RustHostMethods)[];

function hasRustHostMethods(client: object): client is RustHostMethods {
  return RUST_HOST_METHODS.every((name) => typeof Reflect.get(client, name) === "function");
}

/** The Rust-only calls on `client`, or null when it is not the Rust adapter's client. */
export function getRustHostClient(client: object | null): RustHostClient | null {
  if (!client || !hasRustHostMethods(client)) {
    return null;
  }
  return {
    listPlugins: async () => z.array(PluginListItemSchema).parse(await client.listPlugins()),
    enablePlugin: async (id) => PluginListItemSchema.parse(await client.enablePlugin(id)),
    disablePlugin: async (id) => PluginListItemSchema.parse(await client.disablePlugin(id)),
    reloadPlugin: async (id) => PluginListItemSchema.parse(await client.reloadPlugin(id)),
    getPluginLogs: async (id) =>
      z.array(PluginLogEntrySchema).parse(await client.getPluginLogs(id)),
    getNotifyConfig: async () => NotifyConfigSchema.parse(await client.getNotifyConfig()),
    setNotifyConfig: async (input) => NotifyConfigSchema.parse(await client.setNotifyConfig(input)),
    getNotifySubscribeUrl: async () =>
      NotifySubscribeUrlSchema.parse(await client.getNotifySubscribeUrl()),
    getDaemonStatus: async () => DaemonStatusSchema.parse(await client.getDaemonStatus()),
    listClusterHosts: async () => ClusterHostsSchema.parse(await client.listHosts()).hosts,
    getGroqKeyStatus: async () => GroqKeyStatusSchema.parse(await client.getGroqKeyStatus()),
    setGroqKey: async (key) => GroqKeyStatusSchema.parse(await client.setGroqKey(key)),
    getProjectTrustStatus: async (path) =>
      ProjectTrustSchema.parse(await client.getProjectTrustStatus(path)),
    trustProject: async (path, hash) =>
      ProjectTrustSchema.parse(await client.trustProject(path, { hash })),
  };
}
