// Public entry of the adapter, mirroring the names the app imports from
// `@getpaseo/client`. The SDK delegates shared requests to the
// adapter and rejects operations requiring TS-only subscriptions and handles.

import { DaemonClient } from "./daemon-client";
import { failedOwned } from "./owned";
import { notSupported } from "./errors";
import type { PaseoApi as UpstreamApi } from "./old-client";

export {
  AgentProviderSwitchError,
  DaemonAuthenticationError,
  DaemonClient,
  DaemonConnectionError,
  DaemonRpcError,
  DictationStreamError,
  ProjectAddError,
  ProjectRemoveBlockedError,
  getDaemonAuthFailureReason,
  supportsUsageReports,
  type DaemonClientConfig,
} from "./daemon-client";
export { notSupported } from "./errors";

/**
 * Marks a bundle built with this adapter in place of `@getpaseo/client`. The app reads it by name
 * (the real client has no such export) to default a web page to the daemon that served it.
 */
export const RUST_DAEMON_ADAPTER = true;
export { createHostChannelTransport } from "./hosts";
export { registerZstdDecoder, type StreamDecoder, type StreamDecoderFactory } from "./inflate";
export type { OwnedSubscription, SubscriptionObserver, SubscriptionSnapshot } from "./owned";
export { defaultWebSocketFactory, nativeWebSocketFactory } from "./websocket-transport";

export type {
  CollectionState,
  DiffCompare,
  DiffEntry,
  DiffState,
  ResolvedShas,
  PaseoAgentBackgroundWorkItem,
  PaseoAgentQueueItem,
  PaseoAgentQueueState,
  PaseoHostActions,
  SyncCollectionDescriptor,
  SyncOptimisticHandle,
  SyncReducer,
  SyncSnapshot,
  SyncStatus,
  SyncStore,
  SyncStreamDescriptor,
} from "./old-client";
export type { HostDirectory, HostSummary } from "@getpaseo/protocol/hosts";
// Shared stores import descriptors before the host handshake. RS projects
// archive heads from the directory topics held by the app.
export {
  AgentQueueCollection,
  ARCHIVE_HEAD_LIMIT,
  ArchivedAgentHead,
  ArchivedWorkspaceHead,
  LiveHeartbeatCollection,
} from "@getpaseo/protocol/sync/resources";
// The app keys and folds every synced resource with these, also on a host without sync. They are
// pure and import only types, so they are shared instead of copied.
export { createCollectionReducer } from "../../../packages/client/src/sync/collection-reducer";
export {
  decodePersistedSyncState,
  encodePersistedSyncState,
  formatSyncPartitionKey,
  parseSyncPartitionKey,
} from "../../../packages/client/src/sync/partition-codec";

// Upstream exposes avatars only on DaemonClient.
export type PaseoApi = UpstreamApi & {
  access: {
    accounts: {
      getAvatar: DaemonClient["getAccessAccountAvatar"];
      setAvatar: DaemonClient["setAccessAccountAvatar"];
    };
  };
};

// This SDK is used by JS plugins and reverse host links, neither of which
// exist on RS. Preserve return shapes so a caller can report the failure
// synchronously for handles and through ready for owned subscriptions.
function rejected(path: string) {
  return () => Promise.reject(notSupported(`PaseoApi ${path}`));
}

function unavailable(path: string) {
  return (): never => {
    throw notSupported(`PaseoApi ${path}`);
  };
}

export function createPaseoApi(
  client: DaemonClient,
  scopeOptions?: { signal?: AbortSignal },
): PaseoApi {
  const subscriptions = new Set<ReturnType<DaemonClient["observeAccessAccounts"]>>();
  const dispose = async () => {
    scopeOptions?.signal?.removeEventListener("abort", dispose);
    const pending = [...subscriptions];
    subscriptions.clear();
    await Promise.all(pending.map((sub) => sub.release()));
  };
  scopeOptions?.signal?.addEventListener("abort", dispose, { once: true });
  return {
    dispose,
    observeEvents: () => failedOwned(notSupported("PaseoApi observeEvents")),
    hosts: {
      list: () => client.listHosts(),
      observe: () => failedOwned(notSupported("PaseoApi hosts.observe")),
      add: rejected("hosts.add"),
      update: rejected("hosts.update"),
      remove: rejected("hosts.remove"),
      client: rejected("hosts.client"),
    },
    authentication: client.authentication,
    access: {
      status: async () => {
        const result = await client.getAccessStatus();
        return { policy: result.policy, currentAccount: result.currentAccount };
      },
      setPolicy: async (input) => (await client.setAccessPolicy(input)).policy,
      accounts: {
        list: () => client.listAccessAccounts(),
        getAvatar: client.getAccessAccountAvatar.bind(client),
        setAvatar: client.setAccessAccountAvatar.bind(client),
        observe: (listener) => {
          const sub = client.observeAccessAccounts(listener);
          subscriptions.add(sub);
          return () => {
            subscriptions.delete(sub);
            void sub.release();
          };
        },
        upsertExternal: async (input) => (await client.upsertExternalAccessAccount(input)).account,
        update: async (accountId, { permissions, ...patch }) =>
          (
            await client.updateAccessAccount({
              accountId,
              ...patch,
              ...(permissions !== undefined ? { permissions: [...permissions] } : {}),
            })
          ).account,
        revoke: async (accountId) => ({
          revoked: (await client.revokeAccessAccount(accountId)).revoked,
        }),
      },
      credentials: {
        revoke: async (credentialId) => ({
          revoked: (await client.revokeAccessCredential(credentialId)).revoked,
        }),
      },
      invitations: {
        create: async (input) => {
          const created = await client.createAccessInvitation(input);
          return { invitation: created.invitation, token: created.token };
        },
        list: async () => (await client.listAccessInvitations()).invitations,
        revoke: async (invitationId) => ({
          revoked: (await client.revokeAccessInvitation(invitationId)).revoked,
        }),
      },
      sessions: {
        list: async (options) => (await client.listConnectedClients(options)).sessions,
        evict: async (target) => ({
          evicted: (await client.evictAccessSessions(target)).evicted,
        }),
        setScope: async (sessionId, scope) => {
          const result = await client.setAccessSessionScope(sessionId, scope);
          return { sessionId: result.sessionId, updated: result.updated, scope: result.scope };
        },
      },
    },
    agents: {
      list: rejected("agents.list"),
      ref: unavailable("agents.ref"),
      create: rejected("agents.create"),
      subscribe: unavailable("agents.subscribe"),
      subscribeAttention: unavailable("agents.subscribeAttention"),
      listRecentProviderSessions: rejected("agents.listRecentProviderSessions"),
      import: rejected("agents.import"),
    },
    terminals: {
      list: rejected("terminals.list"),
      ref: unavailable("terminals.ref"),
      create: rejected("terminals.create"),
    },
    projects: {
      list: rejected("projects.list"),
      subscribe: unavailable("projects.subscribe"),
      add: rejected("projects.add"),
      rename: rejected("projects.rename"),
      remove: rejected("projects.remove"),
    },
    workspaces: {
      list: rejected("workspaces.list"),
      listArchived: rejected("workspaces.listArchived"),
      labels: {
        list: rejected("workspaces.labels.list"),
        update: rejected("workspaces.labels.update"),
        inspectDelete: rejected("workspaces.labels.inspectDelete"),
        delete: rejected("workspaces.labels.delete"),
        subscribe: unavailable("workspaces.labels.subscribe"),
      },
      ref: unavailable("workspaces.ref"),
      open: rejected("workspaces.open"),
      create: rejected("workspaces.create"),
      archive: (
        workspace: string | { id: string },
        options?: string | { force?: boolean; requestId?: string },
      ) => {
        const resolved = typeof options === "string" ? { requestId: options } : options;
        return client.archiveWorkspace(
          typeof workspace === "string" ? workspace : workspace.id,
          resolved?.requestId,
          { force: resolved?.force },
        );
      },
      subscribe: unavailable("workspaces.subscribe"),
    },
    providers: {
      listModels: (...args) => client.listProviderModels(...args),
      listModes: (...args) => client.listProviderModes(...args),
      listControls: ({ provider: selection, ...draft }, options) => {
        const slash = selection.indexOf("/");
        if (slash <= 0 || slash === selection.length - 1)
          throw new Error('Expected config.provider in "provider/model" format');
        return client.listProviderControls(
          { ...draft, provider: selection.slice(0, slash), model: selection.slice(slash + 1) },
          options,
        );
      },
      listFeatures: rejected("providers.listFeatures"),
      listAvailable: (...args) => client.listAvailableProviders(...args),
      snapshot: (...args) => client.getProvidersSnapshot(...args),
      waitForReady: rejected("providers.waitForReady"),
      refresh: (...args) => client.refreshProvidersSnapshot(...args),
      diagnostic: (...args) => client.getProviderDiagnostic(...args),
      listUsage: rejected("providers.listUsage"),
      subscribe: unavailable("providers.subscribe"),
    },
    usage: { list: rejected("usage.list") },
    schedules: {
      list: rejected("schedules.list"),
      inspect: rejected("schedules.inspect"),
      logs: rejected("schedules.logs"),
      create: rejected("schedules.create"),
      update: rejected("schedules.update"),
      pause: rejected("schedules.pause"),
      resume: rejected("schedules.resume"),
      delete: rejected("schedules.delete"),
      runOnce: rejected("schedules.runOnce"),
    },
    config: {
      get: (...args) => client.getDaemonConfig(...args),
      patch: (...args) => client.patchDaemonConfig(...args),
    },
  };
}
