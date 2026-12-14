// Rust daemon wire shapes the app reads from the subscription store, parsed at the boundary.
// Every schema is checked against the generated `@paseo-rs/client` type, so daemon drift is a
// compile error: `satisfies z.ZodType<T>` where the schema is the whole type, `parses<T>()` where
// it reads a subset or keeps a field open.
//
// Fields stay open where a newer daemon may add values (attention kinds), so an old app keeps
// parsing a new daemon's snapshots; the view models ignore what they do not know.

import { z } from "zod";
import type {
  Agent,
  Attention,
  Chunk,
  Choice,
  CloneProgress,
  ConfigOption,
  DownloadToken,
  Entry,
  FileContent,
  HostStatus,
  OptionsList,
  OutputSnapshot,
  PendingPermission,
  PermissionOption,
  Project,
  ProviderInfo,
  ScriptInfo,
  SetupCommand,
  SetupSummary,
  Terminal,
  TimelineDelta,
  TimelineItem,
  TimelineKind,
  TimelinePage,
  Workspace,
  WorkspaceSetup,
} from "@paseo-rs/client";

/**
 * Ties a schema to the generated type `G`: compiles only when every `G` value is valid input, so a
 * schema may read a subset of the fields and keep enums open as strings, but not require a field
 * the daemon may omit or retype one. A missing-argument error at a call site means drift.
 */
export function parses<G>() {
  return <S extends z.ZodType>(
    schema: S,
    ..._drift: [G] extends [z.input<S>] ? [] : [generatedTypeDoesNotParse: never]
  ): S => schema;
}

export const wireProject = parses<Project>()(
  z.object({
    id: z.string(),
    path: z.string(),
    name: z.string(),
    /** Present on a jj repo (docs/jj.md); replaces `git`. */
    jj: z.object({ colocated: z.boolean() }).optional(),
    // COMPAT(jj-project): added 2026-12-04, remove once docs/jj.md chunk 3 lands (git-era `git`).
    git: z.boolean().optional(),
    created_at: z.number(),
    /** Normalized `host/owner/repo` of the `origin` (else first) remote. */
    remote: z.string().optional(),
    /** Cross-host identity: the same key on two hosts is the same repository. */
    key: z.string().optional(),
    /** The repository's first commit: shared by clones and forks with different remotes. */
    root_commit: z.string().optional(),
    /** Every remote in `key` form, sorted. Absent from daemons that predate it (use `[key]`). */
    remotes: z.array(z.string()).optional(),
    /** True for a shallow clone, whose `root_commit` is absent until its history is complete. */
    shallow: z.boolean().optional(),
  }),
);
export type WireProject = z.infer<typeof wireProject>;

export const wireWorkspace = parses<Workspace>()(
  z.object({
    id: z.string(),
    project_id: z.string(),
    /** `main` (the project root, jj's `default` workspace) or `added` (a jj workspace Paseo added). */
    // COMPAT(jj-workspace): added 2026-12-04, remove `worktree` once docs/jj.md chunk 3 lands.
    kind: z.enum(["main", "added", "worktree"]),
    path: z.string(),
    title: z.string(),
    /** The bookmark push and pull requests use; absent until the first push names one. */
    bookmark: z.string().optional(),
    jj: z.object({ name: z.string(), colocated: z.boolean() }).optional(),
    /** How the workspace's files were filled in, and how long it took. */
    populate: z.object({ method: z.string(), ms: z.number() }).optional(),
    // COMPAT(jj-workspace): added 2026-12-04, remove once docs/jj.md chunk 3 lands.
    branch: z.string().optional(),
    base: z.string().optional(),
    archived: z.boolean(),
    created_by_daemon: z.boolean(),
    created_at: z.number(),
    /** Archive the workspace when its pull request merges (V7); set with `workspace.update`. */
    auto_archive_on_merge: z.boolean().optional(),
    /** Starred by the user (Favorites group); set with `workspace.update`. */
    favorite: z.boolean().optional(),
    /**
     * What made it. An agent-made one has kind `agent` and `source_id` `<host id>/<agent id>`
     * (the sidebar's From agents). Kind stays open, since a newer daemon may add kinds.
     */
    origin: z.object({ kind: z.string(), source_id: z.string().optional() }).optional(),
    /** When a client last opened it, on any device (`workspace.open`); unix ms. */
    last_opened_at: z.number().optional(),
  }),
);
export type WireWorkspace = z.infer<typeof wireWorkspace>;

export const wireAgentStatus = z.enum([
  "starting",
  "idle",
  "running",
  "blocked",
  "error",
  "closed",
]);
export type WireAgentStatus = z.infer<typeof wireAgentStatus>;

export const wireAgent = parses<Agent>()(
  z.object({
    id: z.string(),
    workspace_id: z.string(),
    provider: z.string(),
    title: z.string(),
    status: wireAgentStatus,
    model: z.string().optional(),
    mode: z.string().optional(),
    parent: z.string().optional(),
    capabilities: z.array(z.string()),
    session_id: z.string().optional(),
    archived: z.boolean(),
    created_at: z.number(),
    updated_at: z.number(),
    // Set only when a turn starts or ends; `updated_at` moves on every record change.
    last_turn_at: z.number().optional(),
    // Set only when the user sends a prompt; the "last prompt" sort reads it.
    last_user_message_at: z.number().optional(),
    // Background tasks the live session runs (agent.tasks); absent when none.
    background_tasks: z.number().optional(),
  }),
);
export type WireAgent = z.infer<typeof wireAgent>;

export const wireAttention = parses<Attention>()(
  z.object({
    id: z.string(),
    /** `agent_finished`, `permission_pending`, `agent_error`, `terminal_waiting`, ... */
    kind: z.string(),
    target: z.string(),
    workspace_id: z.string(),
    title: z.string(),
    created_at: z.number(),
    reason: z.string().optional(),
  }),
);
export type WireAttention = z.infer<typeof wireAttention>;

/** The generated `Terminal`, with `activity` left open so a newer daemon's values still parse. */
export type WireTerminal = Omit<Terminal, "activity"> & { activity?: string };

export const wireTerminal: z.ZodType<WireTerminal> = z.object({
  id: z.string(),
  workspace_id: z.string(),
  title: z.string(),
  cols: z.number(),
  rows: z.number(),
  running: z.boolean(),
  exit_code: z.number().optional(),
  /** Set when started from project config `scripts.<name>`. */
  script: z.string().optional(),
  created_at: z.number(),
  /** Shell integration: `idle`, `running`, `needs_input`, ... */
  activity: z.string().optional(),
  last_exit_code: z.number().optional(),
});

/** The `terminal.output` snapshot; the topic's deltas are raw binary frames. */
export type WireTerminalOutputSnapshot = OutputSnapshot;

export const wireSetupState = z.enum(["pending", "running", "succeeded", "failed"]);

/** An item of the `workspace.setups` collection; `id` is the workspace id. */
export const wireSetupSummary = z.object({
  id: z.string(),
  status: wireSetupState,
}) satisfies z.ZodType<SetupSummary>;
export type WireSetupSummary = z.infer<typeof wireSetupSummary>;

/** One setup command of a `workspace.setup` run. */
export const wireSetupCommand = z.object({
  command: z.string(),
  status: wireSetupState,
  /** Stdout and stderr interleaved; the last 64 KiB. */
  log: z.string(),
  truncated: z.boolean().optional(),
  exit_code: z.number().optional(),
  duration_ms: z.number().optional(),
}) satisfies z.ZodType<SetupCommand>;

/** The `workspace.setup` topic, `{workspace_id}`: null before any run; each delta is the whole run. */
export const wireWorkspaceSetup = z.object({
  workspace_id: z.string(),
  status: wireSetupState,
  commands: z.array(wireSetupCommand),
  started_at: z.number(),
  finished_at: z.number().optional(),
  error: z.string().optional(),
}) satisfies z.ZodType<WorkspaceSetup>;
export type WireWorkspaceSetup = z.infer<typeof wireWorkspaceSetup>;

/** The `clone` topic, `{clone_id}`; ends after `done` or `failed`. */
export const wireCloneProgress = z.object({
  /** `pending` (subscribed before the call), `running`, `done` or `failed`. */
  state: z.string(),
  phase: z.string().optional(),
  percent: z.number().optional(),
  current: z.number().optional(),
  total: z.number().optional(),
  error: z.string().optional(),
}) satisfies z.ZodType<CloneProgress>;
export type WireCloneProgress = z.infer<typeof wireCloneProgress>;

/** `file.read`, and the `fs.file` topic's snapshot and deltas: `text` for UTF-8, else `base64`. */
export const wireFileContent = z.object({
  text: z.string().optional(),
  base64: z.string().optional(),
  size: z.number(),
  binary: z.boolean(),
  /** ms since the epoch. */
  mtime: z.number(),
}) satisfies z.ZodType<FileContent>;
export type WireFileContent = z.infer<typeof wireFileContent>;

/** A `file.list` entry, also what `fs.entry.*` answer with. `path` is workspace-relative. */
export const wireFileEntry = z.object({
  name: z.string(),
  path: z.string(),
  /** `file`, `dir` or `symlink`. */
  kind: z.string(),
  size: z.number(),
  mtime: z.number(),
}) satisfies z.ZodType<Entry>;
export type WireFileEntry = z.infer<typeof wireFileEntry>;

/** A `file.download` chunk. */
export const wireFileChunk = z.object({
  base64: z.string(),
  offset: z.number(),
  size: z.number(),
  eof: z.boolean(),
}) satisfies z.ZodType<Chunk>;

export const wireDownloadToken = parses<DownloadToken>()(
  z.object({
    token: z.string(),
    file_name: z.string(),
    mime_type: z.string(),
    size: z.number(),
  }),
);

/**
 * One `agent.timeline` item: the generated `TimelineItem`, with `kind` left open so a newer
 * daemon's kinds parse (the view model skips what it does not know) and `data` an object per kind.
 */
export type WireTimelineItem = Omit<TimelineItem, "kind" | "data"> & {
  kind: TimelineKind | (string & {});
  data: Record<string, unknown>;
};
export const wireTimelineItem: z.ZodType<WireTimelineItem> = z.object({
  id: z.string(),
  agent_id: z.string(),
  index: z.number(),
  kind: z.string(),
  data: z.record(z.string(), z.unknown()),
  done: z.boolean(),
  created_at: z.number(),
  rev: z.number().optional(),
});

/** `agent.timeline.page` → the latest items before `before`, oldest first. */
export type WireTimelinePage = Omit<TimelinePage, "items"> & { items: WireTimelineItem[] };
export const wireTimelinePage: z.ZodType<WireTimelinePage> = z.object({
  items: z.array(wireTimelineItem),
  has_more: z.boolean(),
});

/** An `agent.timeline` delta (the generated `TimelineDelta`, its upsert item as above). */
export type WireTimelineDelta =
  | { op: "upsert"; item: WireTimelineItem }
  | Extract<TimelineDelta, { op: "append" | "remove" }>;
export const wireTimelineDelta: z.ZodType<WireTimelineDelta> = z.discriminatedUnion("op", [
  z.object({ op: z.literal("upsert"), item: wireTimelineItem }),
  z.object({ op: z.literal("remove"), id: z.string() }),
  z.object({
    op: z.literal("append"),
    id: z.string(),
    offset: z.number(),
    text: z.string(),
    rev: z.number().optional(),
  }),
]);

/** A model, mode or option choice (`provider.list`, `agent.options.list`). */
export type WireChoice = Choice;

export const wireChoice: z.ZodType<WireChoice> = z.lazy(() =>
  z.object({
    id: z.string(),
    name: z.string(),
    description: z.string().optional(),
    is_default: z.boolean().optional(),
    thinking_options: z.array(wireChoice).optional(),
    default_thinking_option_id: z.string().optional(),
  }),
);

/** A session select config option, from `agent.options.list`. */
export type WireAgentOption = ConfigOption;

/** `agent.options.list`: empty until the agent's adapter has started once. */
export const wireOptionsList = z.object({
  options: z.array(
    z.object({
      id: z.string(),
      name: z.string(),
      category: z.string().optional(),
      current: z.string().optional(),
      choices: z.array(wireChoice),
    }) satisfies z.ZodType<ConfigOption>,
  ),
}) satisfies z.ZodType<OptionsList>;

/** The `provider.list` fields the agent view model reads: each provider's modes. */
export const wireProviderModes = z.array(
  z.object({ id: z.string(), modes: z.array(wireChoice) }) satisfies z.ZodType<
    Pick<ProviderInfo, "id" | "modes">
  >,
);

export const wirePermissionOption = z.object({
  id: z.string(),
  /** ACP option kind: `allow_once`, `allow_always`, `reject_once`, `reject_always`. */
  kind: z.string(),
  name: z.string(),
}) satisfies z.ZodType<PermissionOption>;

/** One row of `agent.permissions`: a request still waiting for an answer. */
export const wirePendingPermission = z.object({
  agent_id: z.string(),
  request_id: z.string(),
  title: z.string(),
  tool_call_id: z.string().optional(),
  options: z.array(wirePermissionOption),
  item_id: z.string(),
  created_at: z.number(),
  /** A question item's `detail.questions` (snake_case keys). */
  questions: z.array(z.unknown()).optional(),
}) satisfies z.ZodType<PendingPermission>;
export type WirePendingPermission = z.infer<typeof wirePendingPermission>;

/** One `hosts` topic item (`host.list`): a cluster member as this host sees it. */
export const wireHostStatus = z.object({
  id: z.string(),
  name: z.string(),
  address: z.string().optional(),
  reachable: z.boolean(),
  hops: z.number().optional(),
  /** Why a direct link is down (e.g. versions differ). */
  error: z.string().optional(),
  /** Runs an older version than the cluster's newest; it stays linked and needs an update. */
  update_required: z.boolean(),
  version: z.string().optional(),
  /** The build revision, display only: shown after the version as `<version>-<revision>`. */
  revision: z.string().optional(),
}) satisfies z.ZodType<HostStatus>;
export type WireHostStatus = z.infer<typeof wireHostStatus>;

/** One `script.list` entry: a project config script and its running terminal, if any. */
export const wireScriptInfo = z.object({
  name: z.string(),
  command: z.string(),
  terminal_id: z.string().optional(),
}) satisfies z.ZodType<ScriptInfo>;
export type WireScriptInfo = z.infer<typeof wireScriptInfo>;
