import { lanService } from "@/rust-host/lan-address";
import { lanClientConfig } from "@/rust-host/lan";
import {
  DaemonClient,
  createHelloRejectedError,
  getDaemonAuthFailureReason,
  getDaemonHelloRejection,
  normalizeHelloRejection,
  type DaemonAuthFailureReason,
  type DaemonHelloRejection,
} from "@getpaseo/client/internal/daemon-client";
import type { DaemonClientConfig, DeviceKeyStore } from "@getpaseo/client/internal/daemon-client";
import {
  isRemoteHostConnection,
  type HostConnection,
  type RemoteHostConnection,
  type RemoteEtHostConnection,
} from "@/types/host-connection";
import { rustDesktopClientConfig } from "@/rust-host/initial-connection";
import { appFrameCodecConfig } from "@/runtime/frame-codecs";
import { createAppWebSocketFactory } from "@/runtime/websocket-factory";
import { createHostLogger } from "@/runtime/host-logger";
// FORK(paseo-et)
import { createNativeEtTransportFactory, NATIVE_ET_WEBSOCKET_URL } from "@/hosts/native-et";
import { isLocalIpcConnection } from "@/utils/connection-selection";
import { getAppDeviceKeyStore } from "@/devices/device-key-store";
import { getOrCreateClientId } from "./client-id";
import { resolveAppVersion } from "./app-version";
import { resolveAppClientIdentity } from "@/devices/client-info";
import {
  buildDaemonWebSocketUrl,
  buildRelayWebSocketUrl,
  shouldUseTlsForDefaultHostedRelay,
} from "./daemon-endpoints";
import {
  buildDesktopDaemonTransportUrl,
  createDesktopDaemonTransportFactory,
  desktopTargetForRemoteHost,
} from "@/desktop/daemon/desktop-daemon-transport";
import type { DesktopDaemonTransportTarget } from "@/desktop/daemon/desktop-daemon";
import {
  ET_CONNECT_TIMEOUT_MS,
  createEtClientTransportFactory,
  etConnectionUrl,
} from "@/rust-host/et/et-runtime";

export interface DaemonProbeClient {
  readonly lastError: string | null;
  readonly helloRejection?: DaemonHelloRejection | null;
  readonly authFailureReason?: DaemonAuthFailureReason | null;
  connect(): Promise<void>;
  close(): Promise<void>;
  getLastServerInfoMessage(): { serverId: string; hostname: string | null } | null;
}

export interface DaemonConnectionDependencies<TClient extends DaemonProbeClient> {
  createLogger: typeof createHostLogger;
  getClientId(): Promise<string>;
  getDeviceKeyStore?: () => DeviceKeyStore;
  resolveAppVersion(): string | null;
  resolveClientIdentity?: typeof resolveAppClientIdentity;
  createDesktopTransportFactory(): DaemonClientConfig["transportFactory"] | null;
  createNativeEtTransportFactory?: (
    connection: RemoteEtHostConnection,
  ) => DaemonClientConfig["transportFactory"];
  buildDesktopTransportUrl(input: DesktopDaemonTransportTarget): string;
  createClient(config: DaemonClientConfig): TClient;
}

const defaultDaemonConnectionDependencies: DaemonConnectionDependencies<DaemonClient> = {
  createLogger: createHostLogger,
  getClientId: getOrCreateClientId,
  getDeviceKeyStore: getAppDeviceKeyStore,
  resolveAppVersion,
  resolveClientIdentity: resolveAppClientIdentity,
  createDesktopTransportFactory: createDesktopDaemonTransportFactory,
  buildDesktopTransportUrl: buildDesktopDaemonTransportUrl,
  createClient: (config) => new DaemonClient(config),
};

function buildRelayClientConfig(input: {
  connection: Extract<HostConnection, { type: "relay" }>;
  serverId: string | undefined;
  base: Omit<DaemonClientConfig, "url">;
}): DaemonClientConfig {
  if (!input.serverId) {
    throw new Error("serverId is required to probe a relay connection");
  }
  const { connection, serverId, base } = input;
  return {
    ...base,
    url: buildRelayWebSocketUrl({
      endpoint: connection.relayEndpoint,
      useTls: connection.useTls ?? shouldUseTlsForDefaultHostedRelay(connection.relayEndpoint),
      serverId,
      ...(connection.routeId ? { routeId: connection.routeId } : {}),
    }),
    e2ee: {
      enabled: true,
      daemonPublicKeyB64: connection.daemonPublicKeyB64,
      ...(connection.minimumSecurityMode ? { minimumMode: connection.minimumSecurityMode } : {}),
    },
  };
}

// FORK(paseo-et): SSH and ET remote hosts, native ET on iOS.
function buildRemoteHostClientConfig(input: {
  connection: RemoteHostConnection;
  base: Omit<DaemonClientConfig, "url">;
  desktopTransportFactory: DaemonClientConfig["transportFactory"] | null;
  createNativeEtTransportFactory?: DaemonConnectionDependencies<DaemonProbeClient>["createNativeEtTransportFactory"];
  buildDesktopTransportUrl: (target: DesktopDaemonTransportTarget) => string;
}): DaemonClientConfig {
  if (input.connection.type === "remoteEt" && input.connection.nativeIdentity) {
    const createTransport = input.createNativeEtTransportFactory ?? createNativeEtTransportFactory;
    return {
      ...input.base,
      url: NATIVE_ET_WEBSOCKET_URL,
      transportFactory: createTransport(input.connection),
    };
  }
  if (!input.desktopTransportFactory) {
    const transport = input.connection.type === "remoteEt" ? "Eternal Terminal" : "Remote SSH";
    throw new Error(`${transport} is only available in the desktop app.`);
  }
  return {
    ...input.base,
    transportFactory: input.desktopTransportFactory,
    url: input.buildDesktopTransportUrl(desktopTargetForRemoteHost(input.connection)),
  };
}

function normalizeNonEmptyString(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function pickBestReason(reason: string | null, lastError: string | null): string {
  const genericReason =
    reason &&
    (reason.toLowerCase() === "transport error" || reason.toLowerCase() === "transport closed");
  const genericLastError =
    lastError &&
    (lastError.toLowerCase() === "transport error" ||
      lastError.toLowerCase() === "transport closed" ||
      lastError.toLowerCase() === "unable to connect");

  if (genericReason && lastError && !genericLastError) {
    return lastError;
  }
  if (reason) return reason;
  if (lastError) return lastError;
  return "Unable to connect";
}

function deriveAuthFailureReason(
  rejection: DaemonHelloRejection | null,
): DaemonAuthFailureReason | null {
  if (!rejection) return null;
  if (rejection.reason === "password_required" || rejection.reason === "incorrect_password") {
    return rejection.reason;
  }
  return null;
}

export class DaemonConnectionTestError extends Error {
  reason: string | null;
  lastError: string | null;
  helloRejection: DaemonHelloRejection | null;
  authFailureReason: DaemonAuthFailureReason | null;

  constructor(
    message: string,
    details: {
      reason: string | null;
      lastError: string | null;
      helloRejection?: DaemonHelloRejection | null;
      authFailureReason?: DaemonAuthFailureReason | null;
    },
  ) {
    super(message);
    this.name = "DaemonConnectionTestError";
    this.reason = details.reason;
    this.lastError = details.lastError;
    this.helloRejection =
      details.helloRejection ??
      (details.authFailureReason
        ? normalizeHelloRejection({ reason: details.authFailureReason, accepts: ["password"] })
        : null);
    this.authFailureReason =
      details.authFailureReason ?? deriveAuthFailureReason(this.helloRejection);
  }
}

export function getConnectionHelloRejection(error: unknown): DaemonHelloRejection | null {
  if (error instanceof DaemonConnectionTestError) return error.helloRejection;
  return getDaemonHelloRejection(error);
}

export function getConnectionAuthFailureReason(error: unknown): DaemonAuthFailureReason | null {
  if (error instanceof DaemonConnectionTestError) return error.authFailureReason;
  return getDaemonAuthFailureReason(error);
}

// FORK(rs-lan-pairing): LAN-paired RS hosts dial through the LAN transport; the desktop app's RS
// daemon adds its own settings.
function directClientConfig(connection: Extract<HostConnection, { type: "directTcp" }>) {
  return (
    lanClientConfig(connection.endpoint) ?? {
      ...rustDesktopClientConfig(connection),
      url: buildDaemonWebSocketUrl(connection.endpoint, { useTls: connection.useTls ?? false }),
    }
  );
}

interface ClientConfigOptions {
  capabilities?: DaemonClientConfig["capabilities"];
  trace?: DaemonClientConfig["trace"];
  createPluginClientBundleStore?: DaemonClientConfig["createPluginClientBundleStore"];
  password?: string;
  invite?: string;
}

interface BaseClientConfigInput {
  clientId: string;
  deviceKeyStore: DeviceKeyStore | undefined;
  appIdentity: ReturnType<typeof resolveAppClientIdentity>;
  appVersion: string | null;
  connection: HostConnection;
  desktopTransportFactory: DaemonClientConfig["transportFactory"] | null;
  serverId?: string;
  options: ClientConfigOptions;
}

function buildBaseClientConfig(input: BaseClientConfigInput): Omit<DaemonClientConfig, "url"> {
  const { options, connection, desktopTransportFactory } = input;
  const usesDesktopBridge = connection.type === "directSocket" || connection.type === "directPipe";
  return {
    clientId: input.clientId,
    clientType: input.appIdentity.clientType,
    clientInfo: input.appIdentity.clientInfo,
    appVersion: input.appVersion ?? undefined,
    suppressSendErrors: true,
    webSocketFactory: createAppWebSocketFactory(),
    // FORK(rs-frame-codecs): Rust builds pick their own frame codecs.
    ...appFrameCodecConfig(),
    reconnect: { enabled: false },
    // FORK(paseo-et): a native ET identity authenticates the host, so it sends no password.
    password:
      connection.type === "remoteEt" && connection.nativeIdentity ? undefined : options.password,
    ...(input.deviceKeyStore ? { deviceKeyStore: input.deviceKeyStore } : {}),
    ...(options.invite ? { invite: options.invite } : {}),
    ...(input.serverId ? { serverId: input.serverId } : {}),
    ...(options.capabilities ? { capabilities: options.capabilities } : {}),
    ...(options.trace ? { trace: options.trace } : {}),
    createPluginClientBundleStore: options.createPluginClientBundleStore,
    ...(usesDesktopBridge && desktopTransportFactory
      ? { transportFactory: desktopTransportFactory }
      : {}),
  };
}
export async function buildClientConfig(
  connection: HostConnection,
  serverId?: string,
  options: ClientConfigOptions = {},
  deps: Pick<
    DaemonConnectionDependencies<DaemonProbeClient>,
    | "getClientId"
    | "getDeviceKeyStore"
    | "resolveAppVersion"
    | "resolveClientIdentity"
    | "createDesktopTransportFactory"
    | "createNativeEtTransportFactory"
    | "buildDesktopTransportUrl"
  > = defaultDaemonConnectionDependencies,
): Promise<DaemonClientConfig> {
  if (connection.type === "routed")
    throw new Error("Routed host connections are resolved by HostRuntime");
  const clientId = await deps.getClientId();
  const desktopTransportFactory = deps.createDesktopTransportFactory();
  const base = buildBaseClientConfig({
    clientId,
    deviceKeyStore: isLocalIpcConnection(connection) ? undefined : deps.getDeviceKeyStore?.(),
    appIdentity: (deps.resolveClientIdentity ?? resolveAppClientIdentity)(),
    appVersion: deps.resolveAppVersion(),
    connection,
    desktopTransportFactory,
    serverId,
    options,
  });

  if (connection.type === "directSocket" || connection.type === "directPipe") {
    return {
      ...base,
      url: deps.buildDesktopTransportUrl({
        transportType: connection.type === "directSocket" ? "socket" : "pipe",
        transportPath: connection.path,
        // FORK(rs-lan-pairing): the desktop bridge names the host it dials.
        ...(serverId ? { serverId } : {}),
      }),
    };
  }

  if (isRemoteHostConnection(connection)) {
    return buildRemoteHostClientConfig({
      connection,
      base,
      desktopTransportFactory,
      createNativeEtTransportFactory: deps.createNativeEtTransportFactory,
      buildDesktopTransportUrl: deps.buildDesktopTransportUrl,
    });
  }

  if (connection.type === "directTcp") {
    return { ...base, ...directClientConfig(connection) };
  }

  if (connection.type === "et") {
    return {
      ...base,
      url: etConnectionUrl(connection.address),
      transportFactory: createEtClientTransportFactory(connection.address),
      connectTimeoutMs: ET_CONNECT_TIMEOUT_MS,
    };
  }

  return buildRelayClientConfig({ connection, serverId, base });
}

export function connectAndProbe(
  config: DaemonClientConfig,
  timeoutMs: number,
): Promise<{ client: DaemonClient; serverId: string; hostname: string | null }>;
export function connectAndProbe<TClient extends DaemonProbeClient>(
  config: DaemonClientConfig,
  timeoutMs: number,
  deps: Pick<DaemonConnectionDependencies<TClient>, "createClient">,
): Promise<{ client: TClient; serverId: string; hostname: string | null }>;
export function connectAndProbe(
  config: DaemonClientConfig,
  timeoutMs: number,
  deps: Pick<
    DaemonConnectionDependencies<DaemonProbeClient>,
    "createClient"
  > = defaultDaemonConnectionDependencies,
): Promise<{ client: DaemonProbeClient; serverId: string; hostname: string | null }> {
  const client = deps.createClient(config);

  return new Promise<{ client: DaemonProbeClient; serverId: string; hostname: string | null }>(
    (resolve, reject) => {
      const timer = setTimeout(() => {
        void client.close().catch(() => undefined);
        reject(
          new DaemonConnectionTestError("Connection timed out", {
            reason: "Connection timed out",
            lastError: client.lastError ?? null,
          }),
        );
      }, timeoutMs);

      void client
        .connect()
        .then(() => {
          clearTimeout(timer);
          const serverInfo = client.getLastServerInfoMessage();
          if (!serverInfo) {
            void client.close().catch(() => undefined);
            reject(
              new DaemonConnectionTestError("Missing server info message", {
                reason: "Missing server info message",
                lastError: client.lastError ?? null,
              }),
            );
            return;
          }
          resolve({
            client,
            serverId: serverInfo.serverId,
            hostname: serverInfo.hostname,
          });
          return;
        })
        .catch((error) => {
          clearTimeout(timer);
          const reason = normalizeNonEmptyString(
            error instanceof Error ? error.message : String(error),
          );
          const lastError = normalizeNonEmptyString(client.lastError);
          const legacyAuthFailure =
            getDaemonAuthFailureReason(error) ?? client.authFailureReason ?? null;
          const helloRejection =
            getDaemonHelloRejection(error) ??
            client.helloRejection ??
            (legacyAuthFailure
              ? normalizeHelloRejection({ reason: legacyAuthFailure, accepts: ["password"] })
              : null);
          const authFailureReason = deriveAuthFailureReason(helloRejection);
          const message = helloRejection
            ? createHelloRejectedError(helloRejection).message
            : pickBestReason(reason, lastError);
          void client.close().catch(() => undefined);
          reject(
            new DaemonConnectionTestError(message, {
              reason,
              lastError,
              helloRejection,
              authFailureReason,
            }),
          );
        });
    },
  );
}

interface ProbeOptions {
  serverId?: string;
  timeoutMs?: number;
  password?: string;
  invite?: string;
  capabilities?: DaemonClientConfig["capabilities"];
  trace?: DaemonClientConfig["trace"];
  createPluginClientBundleStore?: DaemonClientConfig["createPluginClientBundleStore"];
}

function resolveTimeout(connection: HostConnection, options?: ProbeOptions): number {
  if (options?.timeoutMs) return options.timeoutMs;
  if (connection.type === "directTcp" && lanService(connection.endpoint)) return 15_000;
  if (connection.type === "relay") return 10_000;
  if (isRemoteHostConnection(connection)) return 15_000;
  // SSH bootstrap, ET session and, on first use, `paseo token issue` over SSH.
  if (connection.type === "et") return ET_CONNECT_TIMEOUT_MS;
  return 6_000;
}

export function connectToDaemon(
  connection: HostConnection,
  options?: ProbeOptions,
): Promise<{ client: DaemonClient; serverId: string; hostname: string | null }>;
export function connectToDaemon<TClient extends DaemonProbeClient>(
  connection: HostConnection,
  options: ProbeOptions | undefined,
  deps: DaemonConnectionDependencies<TClient>,
): Promise<{ client: TClient; serverId: string; hostname: string | null }>;
export async function connectToDaemon(
  connection: HostConnection,
  options?: ProbeOptions,
  deps: DaemonConnectionDependencies<DaemonProbeClient> = defaultDaemonConnectionDependencies,
): Promise<{ client: DaemonProbeClient; serverId: string; hostname: string | null }> {
  const config = await buildClientConfig(connection, options?.serverId, options, deps);
  let serverId = options?.serverId;
  config.logger = deps.createLogger(() => serverId);
  const result = await connectAndProbe(config, resolveTimeout(connection, options), deps);
  serverId = result.serverId;
  return result;
}
