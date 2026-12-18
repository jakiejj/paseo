// Wire shapes of the Rust daemon's v2 surfaces (rust/API.md), parsed at the boundary. Each schema
// is checked against its generated `@paseo-rs/client` type (see `parses` in subscriptions/wire.ts).
// Open string fields (`status`, `kind`) stay strings so a newer daemon's values still parse.

import type {
  Agent,
  Bookmark as GeneratedBookmark,
  Change as GeneratedChange,
  Check,
  PrConversation,
  PrCheckDetails,
  PrAutoMerge,
  Created,
  ForgeStatus as GeneratedForgeStatus,
  HostInfoResult,
  JjCommitted,
  JjDiff as GeneratedJjDiff,
  JjDiffFile as GeneratedJjDiffFile,
  JjDoctor as GeneratedJjDoctor,
  JjFile as GeneratedJjFile,
  JjOpRestored,
  JjOpReverted,
  JjOutput,
  JjPushed,
  JjRestoreConflict,
  Member,
  Operation as GeneratedOperation,
  WorkspaceJj as GeneratedWorkspaceJj,
  Moved as GeneratedMoved,
  Post as GeneratedPost,
  PostResult,
  PromoteResult,
  ProviderInfo,
  PullRequest as GeneratedPullRequest,
  QueueResult,
  QueueDraft as GeneratedQueueDraft,
  QueuedPrompt as GeneratedQueuedPrompt,
  SideChat as GeneratedSideChat,
  SideMessage as GeneratedSideMessage,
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
  editable: z.boolean().optional(),
  held: z.boolean().optional(),
  switch_to: optionalString,
  from_agent: optionalString,
  images: z.number(),
  created_at: z.number(),
  position: z.number(),
}) satisfies z.ZodType<GeneratedQueuedPrompt>;
export type QueuedPrompt = z.infer<typeof queuedPromptSchema>;
export const queueDraftSchema = z.object({
  text: z.string(),
  images: z.array(z.object({ mime: z.string(), base64: z.string() })),
  switch: z
    .object({
      provider: z.string(),
      mode: optionalString,
      model: optionalString,
      options: z.record(z.string(), z.string()).optional(),
    })
    .optional(),
}) satisfies z.ZodType<GeneratedQueueDraft>;
export type QueueDraft = z.infer<typeof queueDraftSchema>;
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

export const conversationSchema = parses<PrConversation>()(
  z.object({
    truncated: z.boolean(),
    items: z.array(
      z.object({
        author: z.string(),
        at: z.string(),
        url: z.string(),
        body: z.string(),
        review: z.string().nullish(),
        path: z.string().nullish(),
        line: z.number().nullish(),
        resolved: z.boolean(),
        outdated: z.boolean(),
      }),
    ),
  }),
);
export const checkDetailsSchema = parses<PrCheckDetails>()(
  z.object({
    output: z.string(),
    annotations: z.array(z.string()),
    failed_jobs: z.array(z.string()),
    truncated: z.boolean(),
  }),
);
export const autoMergeSchema = parses<PrAutoMerge>()(
  z.object({
    enabled: z.boolean(),
    can_disable: z.boolean(),
    methods: z.array(z.string()),
  }),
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
    bookmark: optionalString,
    pr: pullRequestSchema.nullable(),
  }),
);
export type ForgeStatus = z.infer<typeof forgeStatusSchema>;
export const prCreatedSchema = parses<Created>()(
  z.object({ url: z.string(), number: z.number().optional() }),
);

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
    workspace: z.object({ id: z.string(), title: z.string(), bookmark: optionalString }),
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

/** `agent.rewind`'s result: the same agent, and what left the conversation. */
export const rewindResultSchema = z.object({
  agent: agentSchema,
  retired_items: z.number(),
  retired_agents: z.array(z.string()),
  files_before_op: optionalString,
});
export type RustRewindResult = z.infer<typeof rewindResultSchema>;

/** `agent.rewind.undo`'s result: the same agent, and the child agents the rewind had archived. */
export const rewindUndoneSchema = z.object({
  agent: agentSchema,
  restored_agents: z.array(z.string()),
});

export const workspaceSchema = parses<Workspace>()(
  z.object({
    id: z.string(),
    title: z.string(),
    /** The bookmark push and pull requests use; absent until the first push names one. */
    bookmark: optionalString,
    archived: z.boolean(),
    auto_archive_on_merge: z.boolean().optional(),
    favorite: z.boolean().optional(),
    last_opened_at: z.number().optional(),
  }),
);
export type RustWorkspace = z.infer<typeof workspaceSchema>;

export const workspacesSchema = z.array(workspaceSchema);

export const providerSchema = parses<ProviderInfo>()(
  z.object({
    id: z.string(),
    name: z.string(),
    available: z.boolean(),
    enabled: z.boolean().optional(),
  }),
);
export const providersSchema = z.array(providerSchema);

// ---------------------------------------------------------------- jj

const jjStampSchema = z.object({ name: z.string(), email: z.string(), at: z.number() });

/** A jj change in `jj.log`, `jj.status` (`working_copy`, `stack`, `trunk`) and `jj.change.*` results. */
export const changeSchema = parses<GeneratedChange>()(
  z.object({
    change_id: z.string(),
    short_change_id: z.string(),
    commit_id: z.string(),
    parents: z.array(z.string()),
    description: z.string(),
    author: jjStampSchema,
    empty: z.boolean(),
    conflict: z.boolean(),
    divergent: z.boolean(),
    immutable: z.boolean(),
    conflicted_paths: z.array(z.string()),
    bookmarks: z.array(z.string()),
    working_copies: z.array(z.string()),
    stats: z.object({ files: z.number(), additions: z.number(), deletions: z.number() }).optional(),
  }),
);
export type Change = z.infer<typeof changeSchema>;
/** The `jj.log` result. */
export const changesSchema = z.array(changeSchema);

/** A bookmark in `jj.bookmarks` and `jj.bookmark.set` results, and `WorkspaceJj.bookmark`. */
export const bookmarkSchema = parses<GeneratedBookmark>()(
  z.object({
    name: z.string(),
    change_id: optionalString,
    conflict: z.boolean(),
    remotes: z.array(
      z.object({
        remote: z.string(),
        change_id: optionalString,
        commit_id: optionalString,
        tracked: z.boolean(),
        synced: z.boolean(),
      }),
    ),
  }),
);
export type Bookmark = z.infer<typeof bookmarkSchema>;
/** The `jj.bookmarks` result. */
export const bookmarksSchema = z.array(bookmarkSchema);

/** An entry in `jj.op.log` and the `jj.ops` topic's snapshot and upserts. `kind` stays open. */
export const operationSchema = parses<GeneratedOperation>()(
  z.object({
    id: z.string(),
    short_id: z.string(),
    parents: z.array(z.string()),
    description: z.string(),
    workspace_name: optionalString,
    username: z.string(),
    agent_id: optionalString,
    at: z.number(),
    is_snapshot: z.boolean(),
    args: optionalString,
    label: optionalString,
    kind: optionalString,
  }),
);
export type Operation = z.infer<typeof operationSchema>;
/** The `jj.op.log` result. */
export const operationsSchema = z.array(operationSchema);

/** A working-copy file in `WorkspaceJj.files`. `status` stays open. */
export const jjFileSchema = parses<GeneratedJjFile>()(
  z.object({
    path: z.string(),
    old_path: optionalString,
    claimed_by: z.array(z.string()).optional(),
    status: z.string(),
    conflict: z.boolean(),
  }),
);
export type JjFile = z.infer<typeof jjFileSchema>;

/** The `jj.status` result and the `jj.status` topic's snapshot and delta. */
export const workspaceJjSchema = parses<GeneratedWorkspaceJj>()(
  z.object({
    workspace_id: z.string(),
    op_id: z.string(),
    working_copy: changeSchema,
    stack: changesSchema,
    trunk: changeSchema,
    files: z.array(jjFileSchema),
    conflicts: z.array(z.object({ change_id: z.string(), paths: z.array(z.string()) })),
    stale: z.boolean(),
    divergent: z.boolean(),
    bookmark: bookmarkSchema.optional(),
    push_bookmark: optionalString,
    action_remotes: z.object({ fetch: z.boolean(), push: z.array(z.string()) }).optional(),
  }),
);
export type WorkspaceJj = z.infer<typeof workspaceJjSchema>;

/** A file in the `jj.diff` result. `status` stays open; `conflict` carries jj's two sides. */
export const jjDiffFileSchema = parses<GeneratedJjDiffFile>()(
  z.object({
    path: z.string(),
    old_path: optionalString,
    status: z.string(),
    binary: z.boolean(),
    additions: z.number(),
    deletions: z.number(),
    patch: z.string(),
    truncated: z.boolean().optional(),
    conflict: z
      .object({
        sides: z.array(z.object({ label: z.string(), text: z.string() })),
      })
      .optional(),
  }),
);
export type JjDiffFile = z.infer<typeof jjDiffFileSchema>;

/** The `jj.diff` result. */
export const jjDiffSchema = parses<GeneratedJjDiff>()(
  z.object({ files: z.array(jjDiffFileSchema) }),
);
export type JjDiff = z.infer<typeof jjDiffSchema>;

/** The `jj.change.commit` result. */
export const jjCommittedSchema = parses<JjCommitted>()(
  z.object({ committed: changeSchema, working_copy: changeSchema }),
);

/** The `jj.git.fetch` result. */
export const jjOutputSchema = parses<JjOutput>()(z.object({ output: z.string() }));

/** The `jj.git.push` result. */
export const jjPushedSchema = parses<JjPushed>()(
  z.object({ bookmark: z.string(), commit_id: z.string(), output: z.string() }),
);

/** The `jj.op.restore` result: the restored operation and the one right before it. */
export const jjOpRestoredSchema = parses<JjOpRestored>()(
  z.object({ op: operationSchema, before: operationSchema }),
);

/** The `jj.op.revert` result. */
export const jjOpRevertedSchema = parses<JjOpReverted>()(z.object({ op: operationSchema }));

/** The `conflict` error data of `jj.op.restore {scope: "repo"}`. */
export const jjRestoreConflictSchema = parses<JjRestoreConflict>()(
  z.object({ workspaces: z.array(z.string()), bookmarks: z.array(z.string()) }),
);

/** The `jj.doctor` result. `method` stays open. */
export const jjDoctorSchema = parses<GeneratedJjDoctor>()(
  z.object({
    jj: z.object({
      path: optionalString,
      version: optionalString,
      supported: z.boolean(),
    }),
    git: z.object({
      path: optionalString,
      version: optionalString,
      colocated_workspaces: z.boolean(),
    }),
    worktree_roots: z.array(
      z.object({
        path: z.string(),
        device: z.number(),
        method: z.string(),
        free_bytes: z.number(),
      }),
    ),
  }),
);
export type JjDoctor = z.infer<typeof jjDoctorSchema>;
