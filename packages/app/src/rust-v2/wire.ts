// Wire shapes of the Rust daemon's v2 surfaces (rust/API.md), parsed at the boundary. They mirror
// rust/client-ts/src/generated/types.ts; swap them for the generated types once the app depends on
// `@paseo-rs/client`. Open string fields (`status`, `kind`) stay strings so a newer daemon's values
// still parse.

import { z } from "zod";

const optionalString = z.string().nullish();

export const queuedPromptSchema = z.object({
  id: z.string(),
  text: z.string(),
  sender: z.string(),
  from_agent: optionalString,
  images: z.number().optional(),
  created_at: z.number(),
  position: z.number(),
});
export type QueuedPrompt = z.infer<typeof queuedPromptSchema>;
export const queueSchema = z.array(queuedPromptSchema);

export const promoteResultSchema = z.object({
  cancelled: z.boolean(),
  steered: z.boolean().optional(),
  queue: queueSchema,
});
export const queueResultSchema = z.object({ queue: queueSchema });
export const steerResultSchema = z.object({ steered: z.boolean() });

export const threadMemberSchema = z.object({
  agent: z.string(),
  name: z.string(),
  joined_at: z.number(),
});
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
});
export type Thread = z.infer<typeof threadSchema>;

export const postSchema = z.object({
  id: z.string(),
  thread: z.string(),
  seq: z.number(),
  author_kind: z.string(),
  author_id: z.string(),
  author_name: z.string(),
  text: z.string(),
  mentions: z.array(z.string()),
  created_at: z.number(),
});
export type Post = z.infer<typeof postSchema>;
export const postResultSchema = z.object({ post: postSchema, delivered: z.array(z.string()) });

export const prCheckSchema = z.object({
  name: z.string(),
  status: z.string(),
  url: optionalString,
  workflow: optionalString,
});

export const pullRequestSchema = z.object({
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
});
export type PullRequest = z.infer<typeof pullRequestSchema>;

export const forgeStatusSchema = z.object({
  workspace_id: z.string(),
  branch: optionalString,
  pr: pullRequestSchema.nullish(),
});
export type ForgeStatus = z.infer<typeof forgeStatusSchema>;
export const prCreatedSchema = z.object({ url: z.string(), number: z.number().nullish() });

export const checkpointSchema = z.object({
  id: z.string(),
  workspace: z.string(),
  label: optionalString,
  commit: z.string(),
  created_by: z.string(),
  created_at: z.number(),
});
export type Checkpoint = z.infer<typeof checkpointSchema>;
export const checkpointsSchema = z.array(checkpointSchema);
export const restoredSchema = z.object({ restored: checkpointSchema, before: checkpointSchema });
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
});
export type DiffFile = z.infer<typeof diffFileSchema>;
export const diffResultSchema = z.object({ files: z.array(diffFileSchema) });

export const timelineItemSchema = z.object({
  id: z.string(),
  agent_id: z.string(),
  index: z.number(),
  kind: z.string(),
  rev: z.number().nullish(),
  done: z.boolean(),
  created_at: z.number(),
  data: z.unknown(),
});
export type TimelineItem = z.infer<typeof timelineItemSchema>;
export const timelinePageSchema = z.object({
  items: z.array(timelineItemSchema),
  has_more: z.boolean(),
});

export const hostInfoSchema = z.object({
  id: z.string(),
  name: z.string(),
  version: z.string(),
  capabilities: z.array(z.string()),
});
export type HostInfo = z.infer<typeof hostInfoSchema>;

/** The `clone` topic: snapshot and each delta are the full state. */
export const cloneProgressSchema = z.object({
  state: z.string(),
  phase: optionalString,
  percent: z.number().nullish(),
  current: z.number().nullish(),
  total: z.number().nullish(),
  error: optionalString,
});
export type CloneProgress = z.infer<typeof cloneProgressSchema>;

export const movedSchema = z.object({
  host: z.string(),
  workspace: z.object({ id: z.string(), title: z.string(), branch: optionalString }),
  cloned: z.boolean(),
  carried: z.boolean(),
  source_archived: z.boolean(),
});
export type Moved = z.infer<typeof movedSchema>;

export const agentSchema = z.object({
  id: z.string(),
  workspace_id: z.string(),
  provider: z.string(),
  title: z.string(),
  status: z.string(),
  capabilities: z.array(z.string()),
  archived: z.boolean(),
});
export type RustAgent = z.infer<typeof agentSchema>;

export const workspaceSchema = z.object({
  id: z.string(),
  title: z.string(),
  branch: optionalString,
  archived: z.boolean(),
  auto_archive_on_merge: z.boolean().optional(),
});
export type RustWorkspace = z.infer<typeof workspaceSchema>;

