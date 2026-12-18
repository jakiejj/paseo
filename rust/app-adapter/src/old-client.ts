// Types of the old TypeScript client (packages/client). The adapter is a
// drop-in for it, so the app must see the same signatures. Members the adapter
// implements are typed by the adapter; every other member keeps the old
// signature and fails at runtime with "not supported by this host"
// (./unsupported). Type-only: nothing from packages/client is bundled.

export type {
  AgentForkContextOptions,
  AgentTimelinePromptIndexPayload,
  AgentTimelineSearchOptions,
  AgentTimelineSearchPayload,
  ConditionalFileReadResult,
  CreateAgentRequestOptions,
  CreatePaseoWorktreeInput,
  CreateScheduleOptions,
  CreateWorkspaceRequestOptions,
  DaemonClient as OldDaemonClient,
  DaemonClientConfig as OldDaemonClientConfig,
  FetchAgentOptions,
  FetchAgentResult,
  FetchAgentHistoryEntry,
  FetchAgentHistoryOptions,
  FetchAgentHistoryPageInfo,
  FetchAgentsEntry,
  FetchAgentsOptions,
  FetchRecentProviderSessionEntry,
  FileReadResult,
  UpdateScheduleOptions,
  WorkspaceLabelListPayload,
} from "../old-client-types/out/packages/client/src/daemon-client";
export type {
  CollectionState,
  PaseoAgentBackgroundWorkItem,
  PaseoAgentQueueItem,
  PaseoAgentQueueState,
  PaseoApi,
  PaseoHostActions,
  SyncCollectionDescriptor,
  SyncOptimisticHandle,
  SyncReducer,
  SyncSnapshot,
  SyncStatus,
  SyncStore,
  SyncStreamDescriptor,
} from "../old-client-types/out/packages/client/src/index";
export type {
  DiffCompare,
  DiffEntry,
  DiffState,
  ResolvedShas,
} from "../old-client-types/out/packages/client/src/diff/index";
export type {
  OwnedSubscription,
  SubscriptionObserver,
  SubscriptionSnapshot,
} from "../old-client-types/out/packages/client/src/connection/owned";
export type {
  DaemonTransport,
  DaemonTransportFactory,
  TransportLogger,
  WebSocketFactory,
  WebSocketLike,
} from "../old-client-types/out/packages/client/src/daemon-client-transport-types";
