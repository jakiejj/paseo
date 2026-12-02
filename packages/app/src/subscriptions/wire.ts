// Rust daemon wire shapes the app reads from the subscription store, parsed at the boundary.
// These mirror crates/protocol/src/types.rs (and rust/app-adapter/src/wire.ts). Swap them for the
// generated `@paseo-rs/client` types once rust/client-ts/src/generated lands.
//
// Fields stay open where a newer daemon may add values (attention kinds), so an old app keeps
// parsing a new daemon's snapshots; the view models ignore what they do not know.

import { z } from "zod";
// Type-only: the generated `@paseo-rs/client` types; the app has no runtime dependency on it.
import type {
  TimelineDelta,
  TimelineItem,
  TimelineKind,
  TimelinePage,
} from "../../../../rust/client-ts/src/generated/types";

export const wireProject = z.object({
  id: z.string(),
  path: z.string(),
  name: z.string(),
  git: z.boolean(),
  created_at: z.number(),
  /** Normalized `host/owner/repo` of the `origin` (else first) remote. */
  remote: z.string().nullish(),
});
export type WireProject = z.infer<typeof wireProject>;

export const wireWorkspace = z.object({
  id: z.string(),
  project_id: z.string(),
  kind: z.enum(["main", "worktree"]),
  path: z.string(),
  title: z.string(),
  branch: z.string().optional(),
  archived: z.boolean(),
  created_by_daemon: z.boolean(),
  base: z.string().optional(),
  created_at: z.number(),
  /** Archive the workspace when its pull request merges (V7); set with `workspace.update`. */
  auto_archive_on_merge: z.boolean().optional(),
});
export type WireWorkspace = z.infer<typeof wireWorkspace>;

export const wireAgentStatus = z.enum(["starting", "idle", "running", "blocked", "error", "closed"]);
export type WireAgentStatus = z.infer<typeof wireAgentStatus>;

export const wireAgent = z.object({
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
});
export type WireAgent = z.infer<typeof wireAgent>;

export const wireAttention = z.object({
  id: z.string(),
  /** `agent_finished`, `permission_pending`, `agent_error`, `terminal_waiting`, ... */
  kind: z.string(),
  target: z.string(),
  workspace_id: z.string(),
  title: z.string(),
  created_at: z.number(),
  reason: z.string().optional(),
});
export type WireAttention = z.infer<typeof wireAttention>;

export const wireTerminal = z.object({
  id: z.string(),
  workspace_id: z.string(),
  title: z.string(),
  cols: z.number(),
  rows: z.number(),
  running: z.boolean(),
  exit_code: z.number().nullish(),
  /** Set when started from project config `scripts.<name>`. */
  script: z.string().nullish(),
  created_at: z.number(),
  /** Shell integration: `idle`, `running`, `needs_input`, ... */
  activity: z.string().nullish(),
  last_exit_code: z.number().nullish(),
});
export type WireTerminal = z.infer<typeof wireTerminal>;

export const wireTerminal = z.object({
  id: z.string(),
  workspace_id: z.string(),
  title: z.string(),
  cols: z.number(),
  rows: z.number(),
  running: z.boolean(),
  exit_code: z.number().nullish(),
  /** Set when started from project config `scripts.<name>`. */
  script: z.string().nullish(),
  created_at: z.number(),
  /** Shell integration: `idle`, `running`, `needs_input`, ... */
  activity: z.string().nullish(),
  last_exit_code: z.number().nullish(),
});
export type WireTerminal = z.infer<typeof wireTerminal>;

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
  rev: z.number().nullish(),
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
  | Extract<TimelineDelta, { op: "append" }>;
export const wireTimelineDelta: z.ZodType<WireTimelineDelta> = z.discriminatedUnion("op", [
  z.object({ op: z.literal("upsert"), item: wireTimelineItem }),
  z.object({
    op: z.literal("append"),
    id: z.string(),
    offset: z.number(),
    text: z.string(),
    rev: z.number().nullish(),
  }),
]);

/** A model, mode or option choice (`provider.list`, `agent.options.list`). */
export interface WireChoice {
  id: string;
  name: string;
  description?: string;
  is_default?: boolean;
  thinking_options?: WireChoice[];
  default_thinking_option_id?: string;
}

/** A session select config option, from `agent.options.list`. */
export interface WireAgentOption {
  id: string;
  name: string;
  /** ACP category: `mode`, `model`, `thought_level`, or another. */
  category?: string;
  current?: string;
  choices: WireChoice[];
}

/** One `hosts` topic item (`host.list`): a cluster member as this host sees it. */
export const wireHostStatus = z.object({
  id: z.string(),
  name: z.string(),
  address: z.string().optional(),
  reachable: z.boolean(),
  hops: z.number().optional(),
  /** Why a direct link is down (e.g. versions differ). */
  error: z.string().optional(),
}) satisfies z.ZodType<HostStatus>;
export type WireHostStatus = z.infer<typeof wireHostStatus>;

/** One `script.list` entry: a project config script and its running terminal, if any. */
export const wireScriptInfo = z.object({
  name: z.string(),
  command: z.string(),
  terminal_id: z.string().optional(),
}) satisfies z.ZodType<ScriptInfo>;
export type WireScriptInfo = z.infer<typeof wireScriptInfo>;
