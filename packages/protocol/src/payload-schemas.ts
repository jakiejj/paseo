import { AgentMessageSchema } from "./agent-message.js";
import { DaemonPermissionSchema } from "./daemon-permissions.js";
import { PluginIdSchema } from "./plugin-config.js";
import { z } from "zod";
import { AGENT_LIFECYCLE_STATUSES } from "./agent-lifecycle.js";
import { AgentProviderSchema } from "./provider-manifest.js";
import { TOOL_CALL_ICON_NAMES } from "./agent-types.js";
import { AuthenticationLinkSchema } from "./authentication.js";
import { ProviderInstanceSettingsSnapshotSchema } from "./provider-config.js";
import type {
  AgentRuntimeInfo,
  AgentMetric,
  AgentModelDefinition,
  AgentMode,
  ProviderStatus,
  AgentTimelineItem,
  ToolCallDetail,
  ToolCallTimelineItem,
  JsonValue,
} from "./agent-types.js";
import type { ServerInfoStatusPayload } from "./messages.js";

// Schemas a client also parses away from the socket: cached replicas, drafts, provider and usage
// snapshots, server info. They live outside messages.ts so that reading one does not build every
// session message schema (about 11,800 zod schemas, tens of megabytes of heap). messages.ts
// re-exports them; import from here when the caller does not need a session message.

export const HexColorSchema = z
  .string()
  .regex(/^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/, "Must be a hex color");

// WebSocket payloads have already crossed JSON serialization. Keeping this as
// unknown avoids zod-aot's recursive z.json() object-codegen regression.
export const JsonWireValueSchema = z.unknown() as z.ZodType<JsonValue>;

export const AgentStatusSchema = z.enum(AGENT_LIFECYCLE_STATUSES);

export const AgentModeSchema: z.ZodType<AgentMode> = z.object({
  id: z.string(),
  label: z.string(),
  description: z.string().optional(),
  icon: z.string().optional(),
  colorTier: z.string().optional(),
  isUnattended: z.boolean().optional(),
});

export const ProviderStatusSchema: z.ZodType<ProviderStatus> = z.enum([
  "ready",
  "loading",
  "error",
  "unavailable",
]);

export const AgentSelectOptionSchema = z.object({
  id: z.string(),
  label: z.string(),
  description: z.string().optional(),
  isDefault: z.boolean().optional(),
  metadata: z.record(z.string(), z.unknown()).optional(),
});

export const AgentModelDefinitionSchema = z.object({
  provider: AgentProviderSchema,
  id: z.string(),
  aliases: z.array(z.string()).optional(),
  isSelectable: z.boolean().optional(),
  label: z.string(),
  description: z.string().optional(),
  isDefault: z.boolean().optional(),
  metadata: z.record(z.string(), z.unknown()).optional(),
  contextWindowMaxTokens: z.number().optional(),
  thinkingOptions: z.array(AgentSelectOptionSchema).optional(),
  defaultThinkingOptionId: z.string().optional(),
  legacy: z.boolean().optional(),
}) satisfies z.ZodType<AgentModelDefinition>;

export const ProviderSnapshotEntrySchema = z.object({
  authentication: AuthenticationLinkSchema.optional(),
  provider: AgentProviderSchema,
  status: ProviderStatusSchema,
  enabled: z.boolean().optional().default(true),
  source: z.enum(["builtin", "custom"]).optional(),
  extends: z.string().optional(),
  error: z.string().optional(),
  models: z.array(AgentModelDefinitionSchema).optional(),
  modes: z.array(AgentModeSchema).optional(),
  fetchedAt: z.string().optional(),
  label: z.string().optional(),
  description: z.string().optional(),
  iconSvg: z.string().optional(),
  docsUrl: z.string().optional(),
  defaultModeId: z.string().nullable().optional(),
  launchWrap: z.boolean().optional(),
  shownModels: z.array(z.string()).optional(),
  instanceSettings: ProviderInstanceSettingsSnapshotSchema.optional(),
  signInCommand: z.string().optional(),
});

export const CompactProviderSnapshotModelSchema = AgentModelDefinitionSchema.omit({
  provider: true,
  thinkingOptions: true,
}).extend({
  thinkingSet: z.number().int().nonnegative().optional(),
});

export const ProviderSnapshotThinkingSetSchema = z.object({
  options: z.array(AgentSelectOptionSchema),
  defaultOptionId: z.string().optional(),
});

export const CompactProviderSnapshotEntrySchema = ProviderSnapshotEntrySchema.omit({
  models: true,
}).extend({
  models: z.array(CompactProviderSnapshotModelSchema).optional(),
});

export const CompactProviderSnapshotSchema = z.object({
  entries: z.array(CompactProviderSnapshotEntrySchema),
  thinkingSets: z.array(ProviderSnapshotThinkingSetSchema),
});

export const AgentMetricSchema: z.ZodType<AgentMetric> = z.object({
  label: z.string(),
  value: z.string(),
  tone: z.enum(["default", "ok", "warning", "danger"]).optional(),
});

export const UnknownValueSchema = z.union([
  z.null(),
  z.boolean(),
  z.number(),
  z.string(),
  z.array(z.unknown()),
  z.object({}).passthrough(),
]);

export const NonNullUnknownSchema = z.union([
  z.boolean(),
  z.number(),
  z.string(),
  z.array(z.unknown()),
  z.object({}).passthrough(),
]);

export const WorktreeSetupCommandSnapshotSchema = z.object({
  index: z.number().int().positive(),
  command: z.string(),
  cwd: z.string(),
  log: z.string().optional().default(""),
  status: z.enum(["running", "completed", "failed"]),
  exitCode: z.number().nullable(),
  durationMs: z.number().nonnegative().optional(),
});

export const WorktreeSetupDetailPayloadSchema = z.object({
  type: z.literal("worktree_setup"),
  worktreePath: z.string(),
  branchName: z.string(),
  log: z.string(),
  commands: z.array(WorktreeSetupCommandSnapshotSchema),
  truncated: z.boolean().optional(),
});

export const ToolCallDetailPayloadSchema: z.ZodType<ToolCallDetail, unknown> = z.discriminatedUnion(
  "type",
  [
    WorktreeSetupDetailPayloadSchema,
    z.object({
      type: z.literal("shell"),
      command: z.string(),
      cwd: z.string().optional(),
      output: z.string().optional(),
      exitCode: z.number().nullable().optional(),
    }),
    z.object({
      type: z.literal("read"),
      filePath: z.string(),
      content: z.string().optional(),
      offset: z.number().optional(),
      limit: z.number().optional(),
    }),
    z.object({
      type: z.literal("edit"),
      filePath: z.string(),
      oldString: z.string().optional(),
      newString: z.string().optional(),
      unifiedDiff: z.string().optional(),
    }),
    z.object({
      type: z.literal("write"),
      filePath: z.string(),
      content: z.string().optional(),
    }),
    z.object({
      type: z.literal("search"),
      query: z.string(),
      toolName: z.enum(["search", "grep", "glob", "web_search"]).optional(),
      content: z.string().optional(),
      filePaths: z.array(z.string()).optional(),
      webResults: z
        .array(
          z.object({
            title: z.string(),
            url: z.string(),
          }),
        )
        .optional(),
      annotations: z.array(z.string()).optional(),
      numFiles: z.number().optional(),
      numMatches: z.number().optional(),
      durationMs: z.number().optional(),
      durationSeconds: z.number().optional(),
      truncated: z.boolean().optional(),
      mode: z.enum(["content", "files_with_matches", "count"]).optional(),
    }),
    z.object({
      type: z.literal("fetch"),
      url: z.string(),
      prompt: z.string().optional(),
      result: z.string().optional(),
      code: z.number().optional(),
      codeText: z.string().optional(),
      bytes: z.number().optional(),
      durationMs: z.number().optional(),
    }),
    z.object({
      type: z.literal("sub_agent"),
      subAgentType: z.string().optional(),
      description: z.string().optional(),
      childSessionId: z.string().optional(),
      // COMPAT(subagent-log): added in v0.14.1, remove after 2027-04-30. A sub-agent card is a
      // launch marker; apps before v0.14.1 required `log`, so daemons still send it empty.
      log: z.string().optional(),
      // Compat cruft for clients <= 0.1.65-beta.3 that required this field. Producers still
      // emit `[]`; nothing reads it. Drop the field (and the `[]` emissions) once those
      // clients are no longer in the field.
      actions: z
        .array(
          z.object({
            index: z.number().int().positive(),
            toolName: z.string(),
            summary: z.string().optional(),
          }),
        )
        .optional(),
    }),
    z.object({
      type: z.literal("plain_text"),
      label: z.string().optional(),
      text: z.string().optional(),
      icon: z.enum(TOOL_CALL_ICON_NAMES).optional(),
    }),
    z.object({
      type: z.literal("plan"),
      text: z.string(),
    }),
    z.object({
      type: z.literal("unknown"),
      input: UnknownValueSchema,
      output: UnknownValueSchema,
    }),
  ],
);

export const McpToolIdentitySchema = z.object({
  server: z.string(),
  tool: z.string(),
});

export const ToolCallBasePayloadSchema = z.object({
  mcp: McpToolIdentitySchema.optional(),
  agentMessage: AgentMessageSchema.optional(),
  type: z.literal("tool_call"),
  callId: z.string(),
  name: z.string(),
  detail: ToolCallDetailPayloadSchema,
  metadata: z.record(z.string(), z.unknown()).optional(),
});

export const ToolCallRunningPayloadSchema = ToolCallBasePayloadSchema.extend({
  status: z.literal("running"),
  error: z.null(),
});

export const ToolCallCompletedPayloadSchema = ToolCallBasePayloadSchema.extend({
  status: z.literal("completed"),
  error: z.null(),
});

export const ToolCallFailedPayloadSchema = ToolCallBasePayloadSchema.extend({
  status: z.literal("failed"),
  error: NonNullUnknownSchema,
});

export const ToolCallCanceledPayloadSchema = ToolCallBasePayloadSchema.extend({
  status: z.literal("canceled"),
  error: z.null(),
});

export const ToolCallTimelineItemPayloadSchema: z.ZodType<ToolCallTimelineItem, unknown> =
  z.discriminatedUnion("status", [
    ToolCallRunningPayloadSchema,
    ToolCallCompletedPayloadSchema,
    ToolCallFailedPayloadSchema,
    ToolCallCanceledPayloadSchema,
  ]);

export const UploadedImageSchema = z.object({
  id: z.string(),
  fileName: z.string(),
  mimeType: z.string(),
  size: z.number().int().nonnegative(),
  path: z.string(),
});

export const UserMessageAuthorSchema = z.object({
  accountId: z.string(),
  label: z.string(),
  avatarRevision: z.string().nullable().optional(),
});

// zod-aot 0.20.4 miscompiles this as a nested discriminated union by omitting
// the inner tool_call branch from the generated outer dispatch.
export const AgentTimelineItemPayloadSchema: z.ZodType<AgentTimelineItem, unknown> = z.union([
  z.object({
    type: z.literal("user_message"),
    text: z.string(),
    messageId: z.string().optional(),
    clientMessageId: z.string().optional(),
    images: z.array(UploadedImageSchema).optional(),
    author: UserMessageAuthorSchema.optional(),
  }),
  z.object({
    type: z.literal("assistant_message"),
    text: z.string(),
    messageId: z.string().optional(),
  }),
  z.object({
    type: z.literal("reasoning"),
    text: z.string(),
  }),
  ToolCallTimelineItemPayloadSchema,
  z.object({
    type: z.literal("todo"),
    items: z.array(
      z.object({
        text: z.string(),
        completed: z.boolean(),
        id: z.string().optional(),
        status: z.enum(["pending", "in_progress", "completed"]).optional(),
        activeForm: z.string().optional(),
      }),
    ),
  }),
  z.object({
    type: z.literal("error"),
    message: z.string(),
  }),
  z.object({
    type: z.literal("notification"),
    level: z.enum(["info", "warning", "error"]),
    message: z.string(),
  }),
  z.object({
    type: z.literal("compaction"),
    status: z.enum(["loading", "completed"]),
    trigger: z.enum(["auto", "manual"]).optional(),
    preTokens: z.number().optional(),
  }),
  z.object({
    type: z.literal("plugin"),
    id: z.string(),
    pluginId: PluginIdSchema,
    kind: z.string(),
    version: z.number(),
    data: JsonWireValueSchema,
  }),
  z.object({
    type: z.literal("provider_switch"),
    fromProvider: AgentProviderSchema,
    toProvider: AgentProviderSchema,
    fromModel: z.string().nullable().optional(),
    toModel: z.string().nullable().optional(),
    fromSessionId: z.string().nullable().optional(),
    toSessionId: z.string().nullable().optional(),
    context: z.object({
      includedItems: z.number().int().nonnegative(),
      truncated: z.boolean(),
      charCount: z.number().int().nonnegative(),
      budgetChars: z.number().int().nonnegative(),
      omittedReasons: z.array(z.string()).optional(),
    }),
  }),
]);

export const AgentBackgroundWorkSummarySchema = z.object({
  count: z.number().int().nonnegative(),
  /** Defaults to the total count when omitted. */
  runningCount: z.number().int().nonnegative().optional(),
  /**
   * How many of the items are the agent's active heartbeats. They never count as running.
   * Omitted when there are none, and by daemons that predate it.
   */
  heartbeatCount: z.number().int().nonnegative().optional(),
});

// COMPAT(githubAttachmentKinds): legacy wire attachment retained when
// forge-neutral attachments shipped in v0.2.0-beta.1. Stop emitting it after
// 2027-01-17 once supported client and daemon floors are >= v0.2.0.
export const GitHubPrAttachmentSchema = z.object({
  type: z.literal("github_pr"),
  mimeType: z.literal("application/github-pr"),
  number: z.number().int().positive(),
  title: z.string(),
  url: z.string(),
  body: z.string().nullable().optional(),
  baseRefName: z.string().nullable().optional(),
  headRefName: z.string().nullable().optional(),
});

export const ForgeChangeRequestAttachmentSchema = z.object({
  type: z.literal("forge_change_request"),
  mimeType: z.literal("application/paseo-forge-change-request"),
  forge: z.string().optional().default("github"),
  number: z.number().int().positive(),
  title: z.string(),
  url: z.string(),
  body: z.string().nullable().optional(),
  projectPath: z.string().optional(),
  baseRefName: z.string().nullable().optional(),
  headRefName: z.string().nullable().optional(),
});

// COMPAT(githubAttachmentKinds): legacy wire attachment retained when
// forge-neutral attachments shipped in v0.2.0-beta.1. Stop emitting it after
// 2027-01-17 once supported client and daemon floors are >= v0.2.0.
export const GitHubIssueAttachmentSchema = z.object({
  type: z.literal("github_issue"),
  mimeType: z.literal("application/github-issue"),
  number: z.number().int().positive(),
  title: z.string(),
  url: z.string(),
  body: z.string().nullable().optional(),
});

export const ForgeIssueAttachmentSchema = z.object({
  type: z.literal("forge_issue"),
  mimeType: z.literal("application/paseo-forge-issue"),
  forge: z.string().optional().default("github"),
  number: z.number().int().positive(),
  title: z.string(),
  url: z.string(),
  body: z.string().nullable().optional(),
  projectPath: z.string().optional(),
});

export const ExternalResourceAttachmentMetadataSchema = z.object({
  provider: z.string(),
  providerLabel: z.string(),
  resourceType: z.string(),
  id: z.string(),
  identifier: z.string(),
  title: z.string(),
  url: z.string(),
});

export const TextAttachmentSchema = z
  .object({
    type: z.literal("text"),
    mimeType: z.literal("text/plain"),
    contextKind: z.string().optional(),
    title: z.string().nullable().optional(),
    text: z.string(),
    externalResource: ExternalResourceAttachmentMetadataSchema.optional(),
  })
  .transform(({ contextKind, ...attachment }) => ({
    ...attachment,
    ...(contextKind === "chat_history" ? { contextKind } : {}),
  }));

export const ReviewAttachmentContextLineSchema = z.object({
  oldLineNumber: z.number().int().positive().nullable(),
  newLineNumber: z.number().int().positive().nullable(),
  type: z.enum(["add", "remove", "context"]),
  content: z.string(),
});

export const ReviewAttachmentCommentSchema = z.object({
  filePath: z.string(),
  side: z.enum(["old", "new"]),
  lineNumber: z.number().int().positive(),
  body: z.string(),
  context: z.object({
    hunkHeader: z.string(),
    targetLine: ReviewAttachmentContextLineSchema,
    lines: z.array(ReviewAttachmentContextLineSchema),
  }),
});

export const ReviewAttachmentSchema = z.object({
  type: z.literal("review"),
  mimeType: z.literal("application/paseo-review"),
  cwd: z.string(),
  mode: z.enum(["uncommitted", "base", "all"]),
  baseRef: z.string().nullable().optional(),
  comments: z.array(ReviewAttachmentCommentSchema),
});

export const UploadedFileAttachmentSchema = z.object({
  type: z.literal("uploaded_file"),
  id: z.string(),
  fileName: z.string(),
  mimeType: z.string(),
  size: z.number().int().nonnegative(),
  path: z.string(),
  role: z.literal("image").optional(),
});

export const AgentAttachmentSchema = z.discriminatedUnion("type", [
  ForgeChangeRequestAttachmentSchema,
  ForgeIssueAttachmentSchema,
  GitHubPrAttachmentSchema,
  GitHubIssueAttachmentSchema,
  TextAttachmentSchema,
  ReviewAttachmentSchema,
  UploadedFileAttachmentSchema,
]);

export const GitHubSearchItemSchema = z.object({
  kind: z.enum(["issue", "pr"]),
  forge: z.string().optional(),
  number: z.number(),
  title: z.string(),
  url: z.string(),
  state: z.string(),
  body: z.string().nullable(),
  labels: z.array(z.string()),
  projectPath: z.string().optional(),
  baseRefName: z.string().nullable().optional(),
  headRefName: z.string().nullable().optional(),
  updatedAt: z.string().optional(),
});

export const ForgeSearchItemSchema = GitHubSearchItemSchema.extend({
  kind: z.enum(["issue", "change_request"]),
});

export const ServerCapabilityStateSchema = z.object({
  enabled: z.boolean(),
  reason: z.string(),
});

export const ServerVoiceCapabilitiesSchema = z.object({
  dictation: ServerCapabilityStateSchema,
  voice: ServerCapabilityStateSchema,
});

export const ServerCapabilitiesSchema = z
  .object({
    voice: ServerVoiceCapabilitiesSchema.optional(),
  })
  .passthrough();

export const ServerInfoHostnameSchema = z.unknown().transform((value): string | null => {
  if (typeof value !== "string") {
    return null;
  }
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
});

export const ServerInfoVersionSchema = z.unknown().transform((value): string | null => {
  if (typeof value !== "string") {
    return null;
  }
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
});

export const ServerCapabilitiesFromUnknownSchema = z
  .unknown()
  .optional()
  .transform((value): z.infer<typeof ServerCapabilitiesSchema> | undefined => {
    if (value === undefined) {
      return undefined;
    }
    const parsed = ServerCapabilitiesSchema.safeParse(value);
    if (!parsed.success) {
      return undefined;
    }
    return parsed.data;
  });

export const ServerInfoStatusPayloadSchema = z
  .object({
    status: z.literal("server_info"),
    protocolVersion: z.number().int().optional(),
    serverId: z.string().trim().min(1),
    hostname: ServerInfoHostnameSchema.optional(),
    version: ServerInfoVersionSchema.optional(),
    // What the daemon shows people (`version` plus build revision). Absent from older daemons.
    versionLabel: ServerInfoVersionSchema.optional(),
    // Best-effort machine kind detected by the daemon (e.g. "laptop", "mini", "cloud").
    // Loose string so unknown future kinds stay parseable across versions.
    machineKind: z.string().nullable().optional(),
    // Authenticated producer for host registration ownership, separate from admission authority.
    sourceId: z.string().optional(),
    // COMPAT(sessionPermissions): optional while clients support older daemons.
    permissions: z.array(DaemonPermissionSchema).optional(),
    // COMPAT(desktopManaged): added in v0.1.X, remove optional parsing after 2027-01-16.
    desktopManaged: z.boolean().optional(),
    passwordConfigured: z.boolean().optional(),
    passwordManagedByEnv: z.boolean().optional(),
    localCredentialAuth: z.boolean().optional(),
    currentAccount: z
      .object({
        id: z.string(),
        label: z.string(),
        avatarRevision: z.string().nullable(),
      })
      .optional(),
    // The device credential this connection was admitted with; null when it was admitted without one.
    // COMPAT(currentCredentialId): added in v0.22.4, remove optional parsing after 2027-06-22.
    currentCredentialId: z.string().nullable().optional(),
    capabilities: ServerCapabilitiesFromUnknownSchema.optional(),
    // COMPAT(providersSnapshot): added in v0.1.48, remove gating when all clients use snapshot
    features: z
      .object({
        // COMPAT(agentRequestReceipts): added in v0.8.0; remove gate after 2027-03-05.
        agentRequestReceipts: z.boolean().optional(),
        // COMPAT(workspaceRequestReceipts): added in v0.8.0; remove gate after 2027-03-07.
        workspaceRequestReceipts: z.boolean().optional(),
        creationLifecycle: z.boolean().optional(),
        // COMPAT(terminalCreateWithId): added in v0.23.0, remove gate after 2027-06-26.
        terminalCreateWithId: z.boolean().optional(),
        // COMPAT(hubAgentRpc): added in v0.8.0; remove gate after 2027-03-05.
        hubAgentRpc: z.boolean().optional(),
        // COMPAT(pluginRequired): added in v0.20.4, remove gate after 2027-06-09 once daemon floor supports required plugins.
        pluginRequired: z.boolean().optional(),
        // COMPAT(toolPolicyEvaluation): added in v0.21.0; remove gate after 2027-06-08.
        // The daemon answers permission requests from `toolPolicy` for every provider.
        toolPolicyEvaluation: z.boolean().optional(),
        // COMPAT(internalAgents): added in v0.9.0; remove gate after 2027-03-17.
        internalAgents: z.boolean().optional(),
        // COMPAT(internalWorkspaces): added in v0.9.0; remove gate after 2027-03-17.
        internalWorkspaces: z.boolean().optional(),
        backgroundWorkspaces: z.boolean().optional(),
        // COMPAT(backgroundAgents): added in v0.15.0; remove gate after 2027-05-03.
        backgroundAgents: z.boolean().optional(),
        // FORK(hidden-items): `hidden` on agents and workspaces, with `agent.hidden.set` and
        // `workspace.hidden.set`. Rust hosts only (rust/app-adapter sets it). Upstream: none.
        hiddenItems: z.boolean().optional(),
        providersSnapshot: z.boolean().optional(),
        connectedHosts: z.boolean().optional(),
        hostMultiplexing: z.boolean().optional(),
        hostRouteAvailable: z.boolean().optional(),
        // COMPAT(hostBidirectionalLinks): added after v0.18.1. remove after 2027-05-27.
        hostBidirectionalLinks: z.boolean().optional(),
        // COMPAT(usageSetting): added in v0.14, remove after 2027-05-01.
        usageSetting: z.boolean().optional(),
        usageSources: z.boolean().optional(),
        // usage.features.record; see docs/feature-usage.md. The TypeScript daemon does not serve it.
        usageFeatures: z.boolean().optional(),
        // COMPAT(daemonToolsConfig): added in v0.18.2, remove gate after 2027-06-01.
        daemonToolsConfig: z.boolean().optional(),
        mcpInjectionPreference: z.boolean().optional(),
        // COMPAT(providerInstallation): added in v0.17.0, remove gate after 2027-05-13.
        providerInstallation: z.boolean().optional(),
        // COMPAT(pluginAuthentication): added in v0.21.4, remove gate after 2027-06-15.
        pluginAuthentication: z.boolean().optional(),
        // COMPAT(providerInstances): added in v0.23.0, remove gate after 2027-06-22.
        providerInstances: z.boolean().optional(),
        // COMPAT(providerOrder): added in v0.23.0, remove gate after 2027-06-25.
        // The host lists providers by their `order`. Older hosts ignore it.
        providerOrder: z.boolean().optional(),
        // COMPAT(providersSnapshotCwd): added in v0.3.2, remove gate after 2027-02-10.
        providersSnapshotCwd: z.boolean().optional(),
        // COMPAT(directorySync): added in v0.3.x, remove gate after 2027-02-12.
        directorySync: z.boolean().optional(),
        // COMPAT(workspaceLabels): added in v0.5.0, remove after 2027-08-14.
        workspaceLabels: z.boolean().optional(),
        // COMPAT(archivedAgentsFilter): added in v0.21.0, remove gate after 2027-06-08.
        archivedAgentsFilter: z.boolean().optional(),
        terminalCollection: z.boolean().optional(),
        // COMPAT(workspaceBaseBranch): added after v0.11.2, remove gate after 2027-10-14.
        workspaceBaseBranch: z.boolean().optional(),
        // COMPAT(checkoutWorktreeList): added after v0.16.2, remove gate after 2027-11-19.
        checkoutWorktreeList: z.boolean().optional(),
        // COMPAT(worktreeRefActions): added after v0.16.2, remove gate after 2027-11-19.
        // Hosts without it check out a change request even when asked to branch off it.
        worktreeRefActions: z.boolean().optional(),
        // COMPAT(workspaceSetupRun): added in v0.8.0, remove gate after 2027-09-02.
        workspaceSetupRun: z.boolean().optional(),
        // COMPAT(workspaceTerminals): added in v0.8.0, remove gate after 2027-09-05.
        workspaceTerminals: z.boolean().optional(),
        // COMPAT(checkoutForgeSetAutoMerge): added in v0.2.0-beta.1. Remove the
        // feature gate and checkoutGithubSetAutoMerge fallback after 2027-01-17
        // once the supported daemon floor is >= v0.2.0.
        checkoutForgeSetAutoMerge: z.boolean().optional(),
        // COMPAT(checkoutGithubSetAutoMerge): added in v0.1.75 and retained as
        // the fallback for checkoutForgeSetAutoMerge. Stop advertising and
        // consuming it after 2027-01-17 once supported floors are >= v0.2.0.
        checkoutGithubSetAutoMerge: z.boolean().optional(),
        // COMPAT(githubCheckDetails): added in v0.1.92 and retained as the
        // fallback for forgeCheckDetails. Stop advertising and consuming it
        // after 2027-01-17 once supported floors are >= v0.2.0.
        githubCheckDetails: z.boolean().optional(),
        // COMPAT(forgeCheckDetails): added in v0.2.0-beta.1. Remove the feature
        // gate and githubCheckDetails fallback after 2027-01-17 once the
        // supported daemon floor is >= v0.2.0.
        forgeCheckDetails: z.boolean().optional(),
        // COMPAT(forgeSearch): added in v0.2.0-beta.1. Remove the feature gate
        // and github_search fallback after 2027-01-17 once the supported daemon
        // floor is >= v0.2.0.
        forgeSearch: z.boolean().optional(),
        // COMPAT(daemonStatusRpc): added in v0.1.76, remove gate after 2026-11-18.
        daemonStatusRpc: z.boolean().optional(),
        tailscale: z.boolean().optional(),
        // COMPAT(connectedClients): added in v0.19.0, remove gate after 2027-06-01.
        connectedClients: z.boolean().optional(),
        // COMPAT(daemonConfigReload): added in v0.4.0, remove gate after 2027-02-14.
        daemonConfigReload: z.boolean().optional(),
        // COMPAT(daemonPasswordManagement): added in v0.19.x, remove gate after 2027-06-15.
        daemonPasswordManagement: z.boolean().optional(),
        // COMPAT(speechSettings): added in v0.12.0, remove gate after 2027-04-18.
        speechSettings: z.boolean().optional(),
        // Rust hosts with the Groq text-to-speech and speech-to-text engines (rust/app-adapter
        // sets them). Listed so a parsed status keeps them; TS daemons never send them.
        groqTextToSpeech: z.boolean().optional(),
        groqSpeechToText: z.boolean().optional(),
        // COMPAT(relayConfig): added in v0.2.6, remove gate after 2027-01-31.
        relayConfig: z.boolean().optional(),
        // COMPAT(pushTokenRevocation): added in v0.3.2, remove gate after 2027-02-10.
        pushTokenRevocation: z.boolean().optional(),
        // COMPAT(pushNotificationPreferences): added in v0.18.0, remove gate after 2027-06-01.
        pushNotificationPreferences: z.boolean().optional(),
        // COMPAT(pushNotificationHidePreviews): added in v0.22.0, remove gate after 2027-06-18.
        pushNotificationHidePreviews: z.boolean().optional(),
        // COMPAT(plugins): added in v0.3.0, remove gate after 2027-08-07.
        plugins: z.boolean().optional(),
        // COMPAT(pluginManagement): added in v0.4.0, remove gate after 2027-08-14.
        pluginManagement: z.boolean().optional(),
        nativePluginManagement: z.boolean().optional(),
        // COMPAT(pluginLogs): added in v0.4.0, remove gate after 2027-08-16.
        pluginLogs: z.boolean().optional(),
        // COMPAT(pluginGitManagement): added in v0.7.0, remove gate after 2027-08-26.
        pluginGitManagement: z.boolean().optional(),
        // COMPAT(pluginSourceInstallation): added in v0.8.0; remove gate after 2027-03-16 once daemon floor supports source identifiers.
        pluginSourceInstallation: z.boolean().optional(),
        // COMPAT(pluginSourceUpdates): added in v0.8.0; remove gate after 2027-03-16 once daemon floor supports reviewed updates.
        pluginSourceUpdates: z.boolean().optional(),
        // COMPAT(pluginRegistry): added in v0.16.0, remove gate after 2027-05-15.
        pluginRegistry: z.boolean().optional(),
        // COMPAT(pluginRegistryScorecards): added in v0.18.2, remove gate after 2027-06-01.
        pluginRegistryScorecards: z.boolean().optional(),
        // COMPAT(pluginThemes): added in v0.5.0, remove gate after 2027-08-20.
        // A daemon that predates this flag keeps `addTheme` in the server bundle it compiles,
        // so a theme plugin cannot start there at all.
        pluginThemes: z.boolean().optional(),
        pluginSettings: z.boolean().optional(),
        pluginTimelineItems: z.boolean().optional(),
        // COMPAT(pluginSubscriptions): added in v0.15.0, remove gate after 2027-05-02.
        pluginSubscriptions: z.boolean().optional(),
        // COMPAT(pluginNotifications): added in v0.18.0, remove gate after 2027-06-01.
        pluginNotifications: z.boolean().optional(),
        // COMPAT(tunnelProviders): added in v0.18.0, remove gate after 2027-06-01.
        tunnelProviders: z.boolean().optional(),
        // COMPAT(mcpServer): added in v0.21.4, remove gate after 2027-06-14.
        mcpServer: z.boolean().optional(),
        // COMPAT(mcpServerOAuth): added in v0.21.4, remove gate after 2027-06-14.
        mcpServerOAuth: z.boolean().optional(),
        // COMPAT(workspaceScriptTunnels): added in v0.19.0, remove gate after 2027-06-01.
        // Daemons with tunnelProviders but not this flag neither report a script's tunnel
        // nor close it when the service stops.
        workspaceScriptTunnels: z.boolean().optional(),
        // COMPAT(usageReportUpdates): added in v0.18.2, remove gate after 2027-05-27.
        // Older hosts reject the `status.usage_report_changed` subscription, so subscribe only here.
        usageReportUpdates: z.boolean().optional(),
        // COMPAT(skillManagement): added in v0.4.0, remove gate after 2027-08-16.
        skillManagement: z.boolean().optional(),
        // COMPAT(idleRuntimeCleanupSetting): added in v0.13.0, remove gate after 2027-04-26.
        idleRuntimeCleanupSetting: z.boolean().optional(),
        // COMPAT(idleRuntimeCleanupHook): added in v0.18.0, remove gate after 2027-05-27.
        idleRuntimeCleanupHook: z.boolean().optional(),
        // COMPAT(forceIdleRuntimeCleanup): added in v0.18.0, remove gate after 2027-05-27.
        forceIdleRuntimeCleanup: z.boolean().optional(),
        // COMPAT(restartRecovery): added in v0.14.0, remove gate after 2027-04-28.
        resumeOnStartupSetting: z.boolean().optional(),
        // COMPAT(metadataGenerationInstructions): added in v0.18.0, remove gate after 2027-06-01.
        metadataGenerationInstructions: z.boolean().optional(),
        // COMPAT(hostSettingsEditing): added after v0.18.0, remove gate after 2027-06-01. Hosts without
        // it cannot change auto-archive, terminal agent hooks, browser tools, the appended system
        // prompt or terminal profiles.
        hostSettingsEditing: z.boolean().optional(),
        // COMPAT(terminalRestoreModes): added in v0.1.81, remove gate after 2026-11-23.
        "terminal-restore-modes": z.boolean().optional(),
        // COMPAT(terminalInputModeReplay): added in v0.2.6, remove gate after 2027-02-02.
        "terminal-input-mode-replay": z.boolean().optional(),
        // COMPAT(terminalSizeOwnership): added in v0.2.6, remove gate after 2027-02-02.
        "terminal-size-ownership": z.boolean().optional(),
        // COMPAT(terminalPaletteOwnership): added in v0.18.0, remove gate after 2027-06-01.
        "terminal-palette-ownership": z.boolean().optional(),
        // COMPAT(terminalGraphemeWidths): added in v0.15.0, remove gate after 2027-05-01.
        "terminal-grapheme-widths": z.boolean().optional(),
        // COMPAT(rewind): added in v0.1.X, drop the gate when floor >= v0.1.X.
        rewind: z.boolean().optional(),
        // COMPAT(timelineRewindOperations): added in v0.18.0, remove gate after 2027-05-25.
        // A conversation rewind arrives as `agent.timeline.rewind`, not a replacement.
        timelineRewindOperations: z.boolean().optional(),
        // COMPAT(providerSwitching): added in v0.18.0, remove gate after 2027-05-25.
        providerSwitching: z.boolean().optional(),
        // COMPAT(agentTimelinePromptIndex): added in v0.2.X, drop the gate when floor >= v0.2.X.
        agentTimelinePromptIndex: z.boolean().optional(),
        // COMPAT(agentHistorySearch): added in v0.3.0, remove gate after 2027-02-07.
        agentHistorySearch: z.boolean().optional(),
        // COMPAT(checkoutRefresh): added in v0.1.86, remove gate after 2026-11-29.
        checkoutRefresh: z.boolean().optional(),
        // COMPAT(workspaceMultiplicity): added in v0.1.97, drop the gate when floor >= v0.1.97
        workspaceMultiplicity: z.boolean().optional(),
        // COMPAT(projectRemove): added in v0.1.97, drop the gate when floor >= v0.1.97.
        projectRemove: z.boolean().optional(),
        // COMPAT(projectAdd): added in v0.1.97, drop the gate when floor >= v0.1.97.
        projectAdd: z.boolean().optional(),
        // COMPAT(worktreeRestore): added in v0.1.97, drop the gate when floor >= v0.1.97
        worktreeRestore: z.boolean().optional(),
        // COMPAT(workspaceRecovery): added in v0.1.105, remove after 2027-01-11 once daemon floor >= v0.1.105.
        workspaceRecovery: z.boolean().optional(),
        // COMPAT(workspaceArchiveUndo): added in v0.15.3, remove gate after 2027-05-06.
        workspaceArchiveUndo: z.boolean().optional(),
        // COMPAT(workspaceArchiveList): added in v0.21.0, remove gate after 2027-06-07.
        workspaceArchiveList: z.boolean().optional(),
        // COMPAT(archiveHeads): added in v0.21.3, remove gate after 2027-06-13.
        archiveHeads: z.boolean().optional(),
        // COMPAT(workspaceFileEditing): added in v0.2.0, remove after 2027-01-18 once daemon floor >= v0.2.0.
        workspaceFileEditing: z.boolean().optional(),
        // COMPAT(fileByteWrites): added in v0.13.0, remove gate after 2027-04-20.
        fileByteWrites: z.boolean().optional(),
        // COMPAT(providerUsageList): added in v0.1.98, drop the gate when daemon floor >= v0.1.98.
        providerUsageList: z.boolean().optional(),
        // COMPAT(agentDetach): added in v0.1.98, remove gate after 2026-12-19 once daemon floor >= v0.1.98.
        agentDetach: z.boolean().optional(),
        // COMPAT(agentThinkingUpdate): added in v0.2.4, remove gate after 2027-01-28.
        agentThinkingUpdate: z.boolean().optional(),
        // COMPAT(daemonDiagnostics): added in v0.1.100, remove gate after 2026-12-25 once daemon floor >= v0.1.100.
        daemonDiagnostics: z.boolean().optional(),
        // COMPAT(daemonSelfUpdate): added in v0.1.93, remove gate after 2026-12-13.
        daemonSelfUpdate: z.boolean().optional(),
        // COMPAT(terminalsSurviveRestart): added in v0.12.0, remove gate after 2027-04-21.
        terminalsSurviveRestart: z.boolean().optional(),
        // COMPAT(agentForkContext): added in v0.1.102, remove gate after 2026-12-28.
        agentForkContext: z.boolean().optional(),
        // COMPAT(agentForkContextCursor): added in v0.1.108, remove gate after 2027-01-14.
        agentForkContextCursor: z.boolean().optional(),
        // COMPAT(providerSubagents): added in v0.1.107, remove gate after 2027-01-12.
        providerSubagents: z.boolean().optional(),
        // COMPAT(agentBackgroundWork): added after v0.11.0-beta.5, remove gate after 2027-04-06.
        agentBackgroundWork: z.boolean().optional(),
        // COMPAT(agentBackgroundWorkStop): added after v0.15.0, remove after 2027-05-03.
        agentBackgroundWorkStop: z.boolean().optional(),
        // COMPAT(projectedSubagentTimeline): added after v0.8.0, remove gates after 2027-03-14; retain wire field.
        projectedSubagentTimeline: z.boolean().optional(),
        wholeTurnTimeline: z.boolean().optional(),
        // COMPAT(providerSubagentNesting): added in v0.7, remove gate after 2027-03-04.
        providerSubagentNesting: z.boolean().optional(),
        // COMPAT(workspacePinning): added in v0.1.107, remove gate after 2027-01-12.
        workspacePinning: z.boolean().optional(),
        // COMPAT(workspaceMarkUnread): added in v0.5.0, remove after 2027-08-20.
        workspaceMarkUnread: z.boolean().optional(),
        // COMPAT(hubRelationship): added in v0.1.X, drop the gate when floor >= v0.1.X.
        hubRelationship: z.boolean().optional(),
        // COMPAT(relayProtectedSecurity): added in v0.13.0. A capable daemon always advertises
        // it; relay clients that negotiated legacy security reject the connection on seeing it.
        relayProtectedSecurity: z.boolean().optional(),
        // COMPAT(projectGithubClone): added in v0.1.108, remove gate after 2027-01-15.
        projectGithubClone: z.boolean().optional(),
        // COMPAT(workspaceGithubRepositorySearch): added in v0.1.108, remove gate after 2027-01-15.
        workspaceGithubRepositorySearch: z.boolean().optional(),
        // COMPAT(projectCreateDirectory): added in v0.1.108, remove gate after 2027-01-15.
        projectCreateDirectory: z.boolean().optional(),
        // COMPAT(projectList): added in v0.2.4, drop the gate when floor >= v0.2.4.
        projectList: z.boolean().optional(),
        // COMPAT(projectSuggestions): added in v0.14.1, remove gate after 2027-05-01.
        projectSuggestions: z.boolean().optional(),
        // COMPAT(commitsList): added in v0.1.110, remove gate after 2027-01-16.
        commitsList: z.boolean().optional(),
        // COMPAT(commitBaseClassification): added in v0.2.0, remove gate after 2027-01-23.
        commitBaseClassification: z.boolean().optional(),
        // COMPAT(providerRemoval): added in v0.1.105, drop the gate when floor >= v0.1.105.
        providerRemoval: z.boolean().optional(),
        // COMPAT(hopliteProvider): added after v0.11.2, remove after 2027-04-15 once host floor includes the bundled adapter.
        hopliteProvider: z.boolean().optional(),
        // COMPAT(fxProvider): added after v0.15.3, remove after 2027-05-09 once host floor includes the bundled adapter.
        fxProvider: z.boolean().optional(),
        // COMPAT(gooseProvider): added in v0.17.0, remove after 2027-05-20 once host floor includes the bundled adapter.
        gooseProvider: z.boolean().optional(),
        // COMPAT(hermesProvider): added in v0.17.4, remove after 2027-05-23 once host floor includes the bundled adapter.
        hermesProvider: z.boolean().optional(),
        // COMPAT(importSessionWorkspaceTarget): added in v0.1.110, remove gate after 2027-01-16.
        importSessionWorkspaceTarget: z.boolean().optional(),
        // COMPAT(importSessionSearch): added in v0.8.0, remove gate after 2027-03-02.
        importSessionSearch: z.boolean().optional(),
        // COMPAT(forgeProviders): added in v0.2.0-beta.1. Drop the gate after
        // 2027-01-17 once the supported daemon floor is >= v0.2.0.
        // Daemon advertises pluggable non-GitHub forge support (the forge registry);
        // the client gates non-GitHub setup UI on it.
        forgeProviders: z.boolean().optional(),
        // COMPAT(selectiveAgentTimeline): added in v0.1.106, remove after 2027-01-12.
        selectiveAgentTimeline: z.boolean().optional(),
        // COMPAT(timelineFreshnessCheck): added after v0.15.3, remove after 2027-05-09.
        timelineFreshnessCheck: z.boolean().optional(),
        explicitEventSubscriptions: z.boolean().optional(),
        ownedSubscriptions: z.boolean().optional(),
        providerOptionControls: z.boolean().optional(),
        entityMetadata: z.boolean().optional(),
        diffSubscription: z.boolean().optional(),
        binaryChunkingV1: z.boolean().optional(),
        // COMPAT(frameCodecs): added in v0.20.0, keep optional while older daemons omit frame codecs.
        frameCodecs: z.array(z.string().min(1)).optional(),
        workspaceSetupObservation: z.boolean().optional(),
        workspaceSortTimes: z.boolean().optional(),
        // COMPAT(discoveryQuery): added in v0.20.x, remove gate after 2027-06-06.
        discoveryQuery: z.boolean().optional(),
        // COMPAT(canonicalSubmittedPrompts): added in v0.2.6, remove gate after 2027-01-30.
        canonicalSubmittedPrompts: z.boolean().optional(),
        agentMessageProvenance: z.boolean().optional(),
        agentMessageBatching: z.boolean().optional(),
        // COMPAT(agentActiveTurnBehaviors): added in v0.17.2, remove gate after 2027-05-22.
        agentActiveTurnBehaviors: z.boolean().optional(),
        // COMPAT(nonAgentMessageQueue): added in v0.18.2, remove gate after 2027-06-01.
        nonAgentMessageQueue: z.boolean().optional(),
        // COMPAT(agentMessageQueue): added in v0.18.2, remove gate after 2027-06-01.
        agentMessageQueue: z.boolean().optional(),
        // COMPAT(agentTurnIdentity): accept peers that observed pre-release v0.2.6 through 2027-01-31.
        agentTurnIdentity: z.boolean().optional(),
        // COMPAT(projectlessWorkspaces): added in v0.22.0, remove gate after 2027-06-10.
        projectlessWorkspaces: z.boolean().optional(),
        // COMPAT(workspaceArchiveWarnings): added in v0.22.0, remove gate after 2027-06-15.
        workspaceArchiveWarnings: z.boolean().optional(),
        // COMPAT(stableProjectIdentity): added in v0.1.109, remove gate after 2027-01-15.
        stableProjectIdentity: z.boolean().optional(),
        // COMPAT(workspaceScriptManagement): added in v0.1.105, remove gate after 2027-01-10.
        workspaceScriptManagement: z.boolean().optional(),
        // COMPAT(projectCustomIcon): added in v0.2.0, remove after 2027-01-20.
        projectCustomIcon: z.boolean().optional(),
        // COMPAT(unarchiveAgent): added in v0.23.0, remove gate after 2027-06-16.
        unarchiveAgent: z.boolean().optional(),
        // COMPAT(syncErrorCodes): added in v0.23.0, remove gate after 2027-06-26.
        syncErrorCodes: z.boolean().optional(),
        // COMPAT(liveHeartbeats): added in v0.23.0, remove gate after 2027-06-26.
        liveHeartbeats: z.boolean().optional(),
        // COMPAT(providerSubagentArchive): added in v0.23.0, remove gate after 2027-06-16.
        providerSubagentArchive: z.boolean().optional(),
        // COMPAT(fsEntryOps): added in v0.3.0, remove gate after 2027-02-08.
        fsEntryOps: z.boolean().optional(),
        // COMPAT(fsEntryDuplicate): added in v0.3.0, remove gate after 2027-02-09.
        fsEntryDuplicate: z.boolean().optional(),
        // COMPAT(checkoutDiscardChanges): added in v0.3.0, remove gate after 2027-02-08.
        checkoutDiscardChanges: z.boolean().optional(),
        checkoutDiffAll: z.boolean().optional(),
        // COMPAT(agentProfiles): added in v0.3.2, remove gate after 2027-02-11.
        // An older daemon parses its persisted config strictly, so writing
        // agentProfiles to one is silently dropped. The client hides the feature
        // rather than letting a save appear to succeed.
        agentProfiles: z.boolean().optional(),
        // COMPAT(agentConfigApply): added in v0.3.2, remove gate after 2027-02-11.
        agentConfigApply: z.boolean().optional(),
        // COMPAT(networkTunnel): added in v0.17.6, remove gate after 2027-05-26.
        networkTunnel: z.boolean().optional(),
        // COMPAT(routedNetworkTunnel): added in v0.18.3, remove gate after 2027-06-01.
        // Daemons without it reject `tunnel_hello` on routed host channels.
        routedNetworkTunnel: z.boolean().optional(),
        // COMPAT(providerShownModels): added in v0.18.1, remove gate after 2027-05-28.
        providerShownModels: z.boolean().optional(),
        // COMPAT(uploadedImageAttachments): added in v0.18.2, remove gate after 2027-06-01.
        // Older hosts strip `role: "image"` from `uploaded_file` attachments and render them
        // as plain file-path text instead of vision blocks.
        uploadedImageAttachments: z.boolean().optional(),
        daemonAccounts: z.boolean().optional(),
        // COMPAT(independentHostPassword): added in v0.23.0, remove gate after 2027-06-25.
        // The host keeps its password and access control apart, so an owner can turn access
        // control on or off while a password is set. Older hosts hold it on.
        independentHostPassword: z.boolean().optional(),
      })
      .optional(),
  })
  .passthrough()
  .transform((payload) => ({
    ...payload,
    hostname: payload.hostname ?? null,
    version: payload.version ?? null,
  }));

/**
 * Where a workspace's forge is on the web, resolved by the daemon so every
 * client builds the same links.
 */
export const ForgeWebSchema = z.object({
  /** Web host of the forge: the SSH config alias resolved, cloud SSH hosts mapped to their web host. */
  host: z.string(),
  /**
   * Repository path that owns issue and change-request numbers when it is not
   * the origin repository, such as a fork's parent. Absent: the origin repository.
   */
  referenceRepository: z.string().optional(),
});

export const WorkspaceGitHubRuntimePayloadSchema = z
  .object({
    featuresEnabled: z.boolean().optional(),
    pullRequest: z
      .object({
        number: z.number().optional(),
        url: z.string(),
        title: z.string(),
        state: z.string(),
        baseRefName: z.string(),
        headRefName: z.string(),
        isMerged: z.boolean(),
        isDraft: z.boolean().optional(),
        mergeable: z.enum(["MERGEABLE", "CONFLICTING", "UNKNOWN"]).catch("UNKNOWN").optional(),
        checks: z
          .array(
            z.object({
              name: z.string(),
              status: z.enum(["success", "failure", "pending", "skipped", "cancelled"]),
              url: z.string().nullable(),
              workflow: z.string().optional(),
              duration: z.string().optional(),
              // Open so future forge-neutral refinements remain parse-compatible.
              traits: z.array(z.string()).optional(),
            }),
          )
          .optional(),
        checksStatus: z.enum(["none", "pending", "success", "failure"]).optional(),
        reviewDecision: z.enum(["approved", "changes_requested", "pending"]).nullable().optional(),
        repoOwner: z.string().optional(),
        repoName: z.string().optional(),
        github: z.unknown().optional(),
      })
      .nullable()
      .optional(),
    error: z
      .object({
        message: z.string(),
      })
      .nullable()
      .optional(),
    refreshedAt: z.string().nullable().optional(),
  })
  .optional()
  .nullable();

export const ProviderUsageToneSchema = z.enum(["default", "ok", "warning", "danger"]);

export const ProviderUsageWindowSchema = z.object({
  id: z.string(),
  label: z.string(),
  /**
   * A few characters naming the window where space is tight, e.g. "5h" or "wk". An empty string
   * shows the percent alone; leaving it out shows `label`.
   */
  shortLabel: z.string().optional(),
  /** Shown in the usage summary until the user pins windows of their own. */
  summary: z.boolean().optional(),
  usedPct: z.number().nullable().optional(),
  remainingPct: z.number().nullable().optional(),
  resetsAt: z.string().nullable().optional(),
  durationSeconds: z.number().optional(),
  runsOutAt: z.string().nullable().optional(),
  shortfallPct: z.number().nullable().optional(),
  tone: ProviderUsageToneSchema.optional(),
});

export const ProviderUsageBalanceSchema = z.object({
  id: z.string(),
  label: z.string(),
  /** Like a window's `shortLabel`: names the balance where space is tight, e.g. "cr". */
  shortLabel: z.string().optional(),
  used: z.number().nullable().optional(),
  remaining: z.number().nullable().optional(),
  limit: z.number().nullable().optional(),
  unit: z.enum(["usd", "credits", "requests", "tokens"]),
  resetsAt: z.string().nullable().optional(),
  tone: ProviderUsageToneSchema.optional(),
});

export const ProviderUsageDetailSchema = z.object({
  id: z.string(),
  label: z.string(),
  value: z.string(),
  tone: ProviderUsageToneSchema.optional(),
});

export const UsageProblemSchema = z.discriminatedUnion("kind", [
  z.object({
    kind: z.literal("expired"),
    expiresAt: z.iso.datetime(),
    refreshedBy: z.string().optional(),
  }),
  z.object({
    kind: z.literal("rejected"),
    status: z.number().int(),
    refreshedBy: z.string().optional(),
  }),
  z.object({ kind: z.literal("no_quota"), detail: z.string() }),
]);

export const AvailableUsageReportSchema = z.object({
  status: z.literal("available"),
  planLabel: z.string().optional(),
  observedAt: z.string().optional(),
  windows: z.array(ProviderUsageWindowSchema),
  balances: z.array(ProviderUsageBalanceSchema).optional(),
  details: z.array(ProviderUsageDetailSchema).optional(),
});

/**
 * A failed fetch. `retryAt` is when the source says asking again can succeed, such as a vendor's
 * rate limit ending; nothing polls the source before then except the user's Refresh.
 */
export const UsageErrorReportSchema = z.object({
  status: z.literal("error"),
  error: z.string(),
  retryAt: z.iso.datetime().optional(),
});

export const UsageReportSchema = z.discriminatedUnion("status", [
  AvailableUsageReportSchema,
  z.object({ status: z.literal("unavailable"), problem: UsageProblemSchema }),
  UsageErrorReportSchema,
]);

/**
 * When a usage source fetches. "manual" fetches only on the user's Refresh, never on a list,
 * poll or observation. Absent means "automatic".
 */
export const UsageRefreshSchema = z.enum(["automatic", "manual"]);
/** A configured provider, as usage reports name the logins it runs on. */
const ProviderInstanceRefSchema = z.object({ id: z.string(), label: z.string() });
export type ProviderInstanceRef = z.infer<typeof ProviderInstanceRefSchema>;

/**
 * A report's latest outcome. `not_fetched` is a manual source the user has not refreshed since the
 * daemon started; sources never return it.
 */
export const UsageEntryReportSchema = z.discriminatedUnion("status", [
  ...UsageReportSchema.options,
  z.object({ status: z.literal("not_fetched") }),
]);

export const UsageReportEntrySchema = z.object({
  id: z.string(),
  account: z.object({ label: z.string().optional() }),
  fetchedAt: z.string(),
  sourceId: z.string(),
  sourceLabel: z.string(),
  icon: z.string().optional(),
  /** Host hint for whether this report starts shown until the user overrides it. Absent means true. */
  defaultEnabled: z.boolean().optional(),
  /** Providers running on this account. Absent from older hosts and for logins no provider owns. */
  providerInstances: z.array(ProviderInstanceRefSchema).optional(),
  /** Absent means "automatic". */
  refresh: UsageRefreshSchema.optional(),
  report: UsageEntryReportSchema,
  // Successful completion time; fetchedAt remains the attempt timestamp for ordering.
  successfulAt: z.string().optional(),
  /**
   * Present while an automatic refresh is transiently deferred (e.g. a vendor rate limit within
   * the grace window) and `report` continues to serve the last successful snapshot.
   */
  refreshDeferred: z
    .object({
      reason: z.string(),
      retryAt: z.iso.datetime(),
    })
    .optional(),
  lastSuccessful: z
    .object({ fetchedAt: z.string(), report: AvailableUsageReportSchema })
    .optional(),
  loginErrors: z
    .array(
      z.object({
        harness: z.string(),
        report: z.discriminatedUnion("status", [
          z.object({ status: z.literal("unavailable"), problem: UsageProblemSchema }),
          UsageErrorReportSchema,
        ]),
      }),
    )
    .optional(),
});

/**
 * Sent in the `status` envelope when the daemon updates a cached report on its own, e.g. from a
 * Claude or Codex turn's rate-limit event. Only to sources subscribed to
 * `status.usage_report_changed`.
 */
export const UsageReportChangedStatusPayloadSchema = z.object({
  status: z.literal("usage_report_changed"),
  report: UsageReportEntrySchema,
});

export function parseServerInfoStatusPayload(payload: unknown): ServerInfoStatusPayload | null {
  const parsed = ServerInfoStatusPayloadSchema.safeParse(payload);
  if (!parsed.success) {
    return null;
  }
  return parsed.data;
}

export const AgentOptionChoiceSchema = z.object({
  value: z.string(),
  label: z.string(),
  description: z.string().optional(),
});

export const AgentOptionToggleControlSchema = z.object({
  type: z.literal("toggle"),
  key: z.string(),
  label: z.string(),
  description: z.string().optional(),
  tooltip: z.string().optional(),
  icon: z.string().optional(),
  defaultValue: z.boolean().optional(),
});

export const AgentOptionSelectControlSchema = z.object({
  type: z.literal("select"),
  key: z.string(),
  label: z.string(),
  description: z.string().optional(),
  tooltip: z.string().optional(),
  icon: z.string().optional(),
  desktopTrigger: z.enum(["icon", "label"]).optional(),
  defaultValue: z.string().optional(),
  choices: z.array(AgentOptionChoiceSchema),
});

export const AgentOptionControlSchema = z.discriminatedUnion("type", [
  AgentOptionToggleControlSchema,
  AgentOptionSelectControlSchema,
]);

export const ProviderOptionsSchema = z.record(z.string(), z.unknown());

export const AgentRuntimeInfoSchema: z.ZodType<AgentRuntimeInfo> = z.object({
  provider: AgentProviderSchema,
  sessionId: z.string().nullable(),
  model: z.string().nullable().optional(),
  thinkingOptionId: z.string().nullable().optional(),
  modeId: z.string().nullable().optional(),
  extra: z.record(z.string(), z.unknown()).optional(),
});
