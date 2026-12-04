// Wire shapes of the Rust daemon's v2 surfaces (rust/API.md), parsed at the boundary. Each schema
// is checked against its generated `@paseo-rs/client` type (see `parses` in subscriptions/wire.ts).
// Open string fields (`status`, `kind`) stay strings so a newer daemon's values still parse.

import type {
  Agent,
  Check,
  Checkpoint as GeneratedCheckpoint,
  Created,
  DiffFile as GeneratedDiffFile,
  ForgeStatus as GeneratedForgeStatus,
  HostInfoResult,
  Member,
  Moved as GeneratedMoved,
  Post as GeneratedPost,
  PostResult,
  PromoteResult,
  ProviderInfo,
  PullRequest as GeneratedPullRequest,
  QueueResult,
  QueuedPrompt as GeneratedQueuedPrompt,
  SideChat as GeneratedSideChat,
  SideMessage as GeneratedSideMessage,
  Restored,
  SteerResult,
  Thread as GeneratedThread,
  TimelineItem as GeneratedTimelineItem,
  TimelinePage,
  Workspace,
} from "@paseo-rs/client";
import { z } from "zod";
import { parses } from "@/subscriptions/wire";

export type { CloneProgress } from "@paseo-rs/client";

const optionalString = z.string().optional();

export const queuedPromptSchema = z.object({
  id: z.string(),
  text: z.string(),
  sender: z.string(),
  from_agent: optionalString,
  images: z.number(),
  created_at: z.number(),
  position: z.number(),
}) satisfies z.ZodType<GeneratedQueuedPrompt>;
export type QueuedPrompt = z.infer<typeof queuedPromptSchema>;
export const queueSchema = z.array(queuedPromptSchema);

export const promoteResultSchema = z.object({
  cancelled: z.boolean(),
  steered: z.boolean(),
  queue: queueSchema,
}) satisfies z.ZodType<PromoteResult>;
export const queueResultSchema = z.object({ queue: queueSchema }) satisfies z.ZodType<QueueResult>;
export const sideMessageSchema = z.object({
  role: z.string(),
  text: z.string(),
  error: optionalString,
}) satisfies z.ZodType<GeneratedSideMessage>;
export const sideChatSchema = z.object({
  id: z.string(),
  agent_id: z.string(),
  messages: z.array(sideMessageSchema),
  busy: z.boolean(),
  closed: z.boolean(),
}) satisfies z.ZodType<GeneratedSideChat>;
export type SideChat = z.infer<typeof sideChatSchema>;
export type SideMessage = z.infer<typeof sideMessageSchema>;

export const steerResultSchema = parses<SteerResult>()(z.object({ steered: z.boolean() }));

export const threadMemberSchema = z.object({
  agent: z.string(),
  name: z.string(),
  joined_at: z.number(),
}) satisfies z.ZodType<Member>;
export type ThreadMember = z.infer<typeof threadMemberSchema>;

export const threadSchema = z.object({
  id: z.string(),
  title: z.string(),
  workspace: optionalString,
  created_by: z.string(),
  archived: z.boolean(),
  created_at: z.number(),
  members: z.array(threadMemberSchema),
  last_seq: z.number(),
}) satisfies z.ZodType<GeneratedThread>;
export type Thread = z.infer<typeof threadSchema>;

export const postSchema = parses<GeneratedPost>()(
  z.object({
    id: z.string(),
    thread: z.string(),
    seq: z.number(),
    author_kind: z.string(),
    author_id: z.string(),
    author_name: z.string(),
    text: z.string(),
    mentions: z.array(z.string()),
    created_at: z.number(),
  }),
);
export type Post = z.infer<typeof postSchema>;
export const postResultSchema = parses<PostResult>()(
  z.object({ post: postSchema, delivered: z.array(z.string()) }),
);

export const prCheckSchema = parses<Check>()(
  z.object({
    name: z.string(),
    status: z.string(),
    url: optionalString,
    workflow: optionalString,
  }),
);

export const pullRequestSchema = parses<GeneratedPullRequest>()(
  z.object({
    number: z.number(),
    url: z.string(),
    title: z.string(),
    state: z.string(),
    draft: z.boolean(),
    base: z.string(),
    head: z.string(),
    head_sha: optionalString,
    merged_at: optionalString,
    review_decision: optionalString,
    mergeable: z.string(),
    merge_state: optionalString,
    checks: z.array(prCheckSchema),
    checks_state: z.string(),
  }),
);
export type PullRequest = z.infer<typeof pullRequestSchema>;

export const forgeStatusSchema = parses<GeneratedForgeStatus>()(
  z.object({
    workspace_id: z.string(),
    branch: optionalString,
    pr: pullRequestSchema.nullable(),
  }),
);
export type ForgeStatus = z.infer<typeof forgeStatusSchema>;
export const prCreatedSchema = parses<Created>()(
  z.object({ url: z.string(), number: z.number().optional() }),
);

export const checkpointSchema = z.object({
  id: z.string(),
  workspace: z.string(),
  label: optionalString,
  commit: z.string(),
  created_by: z.string(),
  created_at: z.number(),
}) satisfies z.ZodType<GeneratedCheckpoint>;
export type Checkpoint = z.infer<typeof checkpointSchema>;
export const checkpointsSchema = z.array(checkpointSchema);
export const restoredSchema = z.object({
  restored: checkpointSchema,
  before: checkpointSchema,
}) satisfies z.ZodType<Restored>;
/** The `conflict` data of `workspace.restore`: the agents running a turn in the workspace. */
export const restoreConflictSchema = z.object({ agents: z.array(z.string()) });

export const diffFileSchema = z.object({
  path: z.string(),
  old_path: optionalString,
  status: z.string(),
  binary: z.boolean(),
  additions: z.number(),
  deletions: z.number(),
  patch: z.string(),
  truncated: z.boolean().optional(),
}) satisfies z.ZodType<GeneratedDiffFile>;
export type DiffFile = z.infer<typeof diffFileSchema>;
export const diffResultSchema = z.object({ files: z.array(diffFileSchema) });

export const timelineItemSchema = parses<GeneratedTimelineItem>()(
  z.object({
    id: z.string(),
    agent_id: z.string(),
    index: z.number(),
    kind: z.string(),
    rev: z.number().optional(),
    done: z.boolean(),
    created_at: z.number(),
    data: z.unknown(),
  }),
);
export type TimelineItem = z.infer<typeof timelineItemSchema>;
export const timelinePageSchema = parses<TimelinePage>()(
  z.object({
    items: z.array(timelineItemSchema),
    has_more: z.boolean(),
  }),
);

export const hostInfoSchema = parses<HostInfoResult>()(
  z.object({
    id: z.string(),
    name: z.string(),
    version: z.string(),
    capabilities: z.array(z.string()),
  }),
);
export type HostInfo = z.infer<typeof hostInfoSchema>;

export const movedSchema = parses<GeneratedMoved>()(
  z.object({
    host: z.string(),
    workspace: z.object({ id: z.string(), title: z.string(), branch: optionalString }),
    cloned: z.boolean(),
    carried: z.boolean(),
    source_archived: z.boolean(),
    /** With `agents: "handoff"`: each source agent, handed off (`to`) or not (`error`). */
    agents: z
      .array(z.object({ id: z.string(), to: optionalString, error: optionalString }))
      .optional(),
  }),
);
export type Moved = z.infer<typeof movedSchema>;

export const agentSchema = parses<Agent>()(
  z.object({
    id: z.string(),
    workspace_id: z.string(),
    provider: z.string(),
    title: z.string(),
    status: z.string(),
    capabilities: z.array(z.string()),
    archived: z.boolean(),
  }),
);
export type RustAgent = z.infer<typeof agentSchema>;

export const workspaceSchema = parses<Workspace>()(
  z.object({
    id: z.string(),
    title: z.string(),
    branch: optionalString,
    archived: z.boolean(),
    auto_archive_on_merge: z.boolean().optional(),
  }),
);
export type RustWorkspace = z.infer<typeof workspaceSchema>;

export const workspacesSchema = z.array(workspaceSchema);

export const providerSchema = parses<ProviderInfo>()(
  z.object({
    id: z.string(),
    name: z.string(),
    available: z.boolean(),
  }),
);
export const providersSchema = z.array(providerSchema);
