// Data hooks for the v2 surfaces. Calls go through the host's TopicSource and are parsed with the
// schemas in ./wire; live state comes from the subscription store. Repoint these at the generated
// client once the app depends on it.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useMemo } from "react";
import { z } from "zod";
import { useFetchQuery } from "@/data/query";
import { getRustHostClient } from "@/rust-host/client";
import { useHostRuntimeClient } from "@/runtime/host-runtime";
import type { TopicSource } from "@/subscriptions/source";
import { agentsTopic } from "@/subscriptions/topics";
import type { WireAgent } from "@/subscriptions/wire";
import { archiveWarningParams, HOST_CAPABILITY, unpushedChanges } from "./model";
import { callRust, toRustCallError } from "./source";
import {
  cloneTopic,
  forgeStatusTopic,
  jjOpsTopic,
  jjStatusTopic,
  threadPostsTopic,
  threadsTopic,
} from "./topics";
import { topicValue, useRustTopic } from "./use-topic";
import {
  bookmarkSchema,
  bookmarksSchema,
  changeSchema,
  changesSchema,
  checkpointSchema,
  checkpointsSchema,
  diffResultSchema,
  forgeStatusSchema,
  hostInfoSchema,
  jjCommittedSchema,
  jjDiffSchema,
  jjDoctorSchema,
  jjOpRestoredSchema,
  jjOpRevertedSchema,
  jjOutputSchema,
  jjPushedSchema,
  jjRestoreConflictSchema,
  operationSchema,
  operationsSchema,
  prCreatedSchema,
  providersSchema,
  restoredSchema,
  timelinePageSchema,
  workspaceSchema,
  workspacesSchema,
  type Checkpoint,
  type Operation,
} from "./wire";

const NO_PARAMS = {};
const okSchema = z.unknown();

export function useRustHostCapabilities(serverId: string, source: TopicSource | null) {
  const query = useFetchQuery({
    queryKey: ["rust-v2-host-info", serverId],
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "host.info", NO_PARAMS, hostInfoSchema);
    },
    enabled: Boolean(source),
    dataShape: "value",
    staleTimeMs: 60_000,
  });
  const capabilities = query.data?.capabilities;
  return useMemo(
    () => ({
      github: capabilities?.includes(HOST_CAPABILITY.github) ?? false,
      llm: capabilities?.includes(HOST_CAPABILITY.llm) ?? false,
    }),
    [capabilities],
  );
}

/** The agent's record from the `agents` topic, with its raw capabilities. */
export function useRustAgentRecord(
  serverId: string,
  source: TopicSource | null,
  agentId: string | null,
): WireAgent | null {
  const state = useRustTopic(serverId, source, agentsTopic, agentId ? NO_PARAMS : null);
  const agents = topicValue(state);
  return agentId ? (agents?.get(agentId) ?? null) : null;
}

/** Stars or unstars a workspace on the daemon, so every device shows it in Favorites. */
export function useSetFavorite(source: TopicSource | null, workspaceId: string) {
  return useMutation({
    mutationFn: (favorite: boolean) => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "workspace.update", { id: workspaceId, favorite }, workspaceSchema);
    },
  });
}

/** The workspaces topic carries the new value back (workspace-feed.rust.ts). */
export function useSetAutoArchiveOnMerge(source: TopicSource | null, workspaceId: string) {
  return useMutation({
    mutationFn: (enabled: boolean) => {
      if (!source) throw new Error("No Rust host source");
      return callRust(
        source,
        "workspace.update",
        { id: workspaceId, auto_archive_on_merge: enabled },
        workspaceSchema,
      );
    },
  });
}

// ---------------------------------------------------------------- checkpoints

function checkpointsKey(serverId: string, workspaceId: string) {
  return ["rust-v2-checkpoints", serverId, workspaceId] as const;
}

export function useCheckpoints(serverId: string, source: TopicSource | null, workspaceId: string) {
  return useFetchQuery({
    queryKey: checkpointsKey(serverId, workspaceId),
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(
        source,
        "workspace.checkpoints",
        { workspace: workspaceId },
        checkpointsSchema,
      );
    },
    enabled: Boolean(source && workspaceId),
    dataShape: "list",
    staleTimeMs: 5_000,
  });
}

export function useCheckpointActions(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
) {
  const queryClient = useQueryClient();
  const refresh = () =>
    queryClient.invalidateQueries({ queryKey: checkpointsKey(serverId, workspaceId) });
  const create = useMutation({
    mutationFn: (label: string) => {
      if (!source) throw new Error("No Rust host source");
      const params = label.trim()
        ? { workspace: workspaceId, label: label.trim() }
        : { workspace: workspaceId };
      return callRust(source, "workspace.checkpoint", params, checkpointSchema);
    },
    onSettled: refresh,
  });
  const remove = useMutation({
    mutationFn: (checkpoint: Checkpoint) => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "workspace.checkpoint.delete", { id: checkpoint.id }, okSchema);
    },
    onSettled: refresh,
  });
  const restore = useMutation({
    mutationFn: (checkpoint: Checkpoint) => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "workspace.restore", { id: checkpoint.id }, restoredSchema);
    },
    onSettled: refresh,
  });
  return { create, remove, restore };
}

export function useCheckpointDiff(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
  checkpointId: string | null,
) {
  return useFetchQuery({
    queryKey: ["rust-v2-checkpoint-diff", serverId, workspaceId, checkpointId],
    queryFn: () => {
      if (!source || !checkpointId) throw new Error("No Rust host source");
      return callRust(
        source,
        "git.diff",
        { workspace_id: workspaceId, from_checkpoint: checkpointId },
        diffResultSchema,
      );
    },
    enabled: Boolean(source && checkpointId),
    dataShape: "value",
    staleTimeMs: 5_000,
  });
}

// ---------------------------------------------------------------- jj

/**
 * `jj.status` of a workspace, live: the working copy, the stack and trunk after every operation
 * that touches the repo. Null id holds nothing.
 */
export function useJjStatus(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string | null,
) {
  return useRustTopic(
    serverId,
    source,
    jjStatusTopic,
    workspaceId ? { workspace_id: workspaceId } : null,
  );
}

/** `jj.ops`: the repo's newest operations, live, keyed by operation id. */
export function useJjOps(serverId: string, source: TopicSource | null, projectId: string | null) {
  return useRustTopic(serverId, source, jjOpsTopic, projectId ? { project_id: projectId } : null);
}

/**
 * The repo's newest operation as this workspace's `jj.status` last saw it. Reads key on it, so
 * any operation (an agent's, the user's terminal, the daemon's) fetches them again, and none
 * needs invalidating by hand.
 */
function useJjVersion(serverId: string, source: TopicSource | null, workspaceId: string) {
  return topicValue(useJjStatus(serverId, source, workspaceId || null))?.op_id ?? null;
}

function jjKey(serverId: string, workspaceId: string, opId: string | null, ...rest: unknown[]) {
  return ["rust-v2-jj", serverId, workspaceId, opId, ...rest] as const;
}

/** `jj.log`; the daemon's default revset is `trunk()..@ | trunk()`. */
export function useJjLog(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
  options: { revset?: string; limit?: number; enabled?: boolean } = {},
) {
  const opId = useJjVersion(serverId, source, workspaceId);
  const { revset, limit, enabled = true } = options;
  return useFetchQuery({
    queryKey: jjKey(serverId, workspaceId, opId, "log", revset ?? null, limit ?? null),
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      const params: Record<string, unknown> = { workspace_id: workspaceId };
      if (revset !== undefined) params.revset = revset;
      if (limit !== undefined) params.limit = limit;
      return callRust(source, "jj.log", params, changesSchema);
    },
    enabled: Boolean(source && workspaceId && opId) && enabled,
    dataShape: "list",
    staleTimeMs: 60_000,
  });
}

export interface JjDiffInput {
  /** Default `@`. */
  change_id?: string;
  /** Change id, commit id or `op:<id>`. */
  from?: string;
  to?: string;
  path?: string;
}

/** `jj.diff`: one change's files, or `from`..`to`. Null input holds nothing. */
export function useJjDiff(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
  input: JjDiffInput | null,
) {
  const opId = useJjVersion(serverId, source, workspaceId);
  return useFetchQuery({
    queryKey: jjKey(serverId, workspaceId, opId, "diff", input),
    queryFn: () => {
      if (!source || !input) throw new Error("No Rust host source");
      return callRust(source, "jj.diff", { workspace_id: workspaceId, ...input }, jjDiffSchema);
    },
    enabled: Boolean(source && workspaceId && opId && input),
    dataShape: "value",
    staleTimeMs: 60_000,
  });
}

export function useJjBookmarks(serverId: string, source: TopicSource | null, workspaceId: string) {
  const opId = useJjVersion(serverId, source, workspaceId);
  return useFetchQuery({
    queryKey: jjKey(serverId, workspaceId, opId, "bookmarks"),
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "jj.bookmarks", { workspace_id: workspaceId }, bookmarksSchema);
    },
    enabled: Boolean(source && workspaceId && opId),
    dataShape: "list",
    staleTimeMs: 60_000,
  });
}

/** `jj.op.log`, newest first: this workspace's operations, or the whole repo's. */
export function useJjOpLog(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
  scope: "workspace" | "repo",
) {
  const opId = useJjVersion(serverId, source, workspaceId);
  return useFetchQuery({
    queryKey: jjKey(serverId, workspaceId, opId, "op-log", scope),
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "jj.op.log", { workspace_id: workspaceId, scope }, operationsSchema);
    },
    enabled: Boolean(source && workspaceId && opId),
    dataShape: "list",
    staleTimeMs: 60_000,
  });
}

/** What archiving the workspace would leave only in the repo (null: everything is pushed). */
export function useArchiveWarning(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
  enabled: boolean,
) {
  const { revset, limit } = archiveWarningParams(workspaceId);
  const query = useJjLog(serverId, source, workspaceId, { revset, limit, enabled });
  return { ...query, warning: query.data ? unpushedChanges(query.data) : null };
}

/** `jj.doctor`: jj and git on the host, and how each worktree root populates workspaces. */
export function useJjDoctor(serverId: string, source: TopicSource | null, enabled: boolean) {
  return useFetchQuery({
    queryKey: ["rust-v2-jj-doctor", serverId],
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "jj.doctor", NO_PARAMS, jjDoctorSchema);
    },
    enabled: Boolean(source) && enabled,
    dataShape: "value",
    staleTimeMs: 60_000,
  });
}

/** A jj call on the workspace; `params` come without `workspace_id`. */
function useJjCall<Input, Result>(
  source: TopicSource | null,
  workspaceId: string,
  method: string,
  schema: z.ZodType<Result>,
) {
  return useMutation({
    mutationFn: (params: Input) => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, method, { workspace_id: workspaceId, ...params }, schema);
    },
  });
}

/**
 * Change edits. They answer once jj has run; the new state arrives on `jj.status`, so nothing
 * here refetches.
 */
export function useJjChangeActions(source: TopicSource | null, workspaceId: string) {
  return {
    describe: useJjCall<{ change_id?: string; message: string }, z.infer<typeof changeSchema>>(
      source,
      workspaceId,
      "jj.change.describe",
      changeSchema,
    ),
    create: useJjCall<
      { parents?: string[]; message?: string; insert_after?: string; insert_before?: string },
      z.infer<typeof changeSchema>
    >(source, workspaceId, "jj.change.new", changeSchema),
    commit: useJjCall<{ message: string; paths?: string[] }, z.infer<typeof jjCommittedSchema>>(
      source,
      workspaceId,
      "jj.change.commit",
      jjCommittedSchema,
    ),
    edit: useJjCall<{ change_id: string }, unknown>(
      source,
      workspaceId,
      "jj.change.edit",
      okSchema,
    ),
    squash: useJjCall<
      { from?: string; into?: string; paths?: string[]; message?: string },
      unknown
    >(source, workspaceId, "jj.change.squash", okSchema),
    split: useJjCall<{ change_id?: string; paths: string[]; message: string }, unknown>(
      source,
      workspaceId,
      "jj.change.split",
      okSchema,
    ),
    abandon: useJjCall<{ change_id: string }, unknown>(
      source,
      workspaceId,
      "jj.change.abandon",
      okSchema,
    ),
    rebase: useJjCall<
      { source?: string; branch?: string; revision?: string; onto?: string },
      unknown
    >(source, workspaceId, "jj.change.rebase", okSchema),
    restore: useJjCall<{ change_id?: string; from?: string; paths?: string[] }, unknown>(
      source,
      workspaceId,
      "jj.change.restore",
      okSchema,
    ),
    resolve: useJjCall<{ change_id: string; path: string; take: "ours" | "theirs" }, unknown>(
      source,
      workspaceId,
      "jj.conflict.resolve",
      okSchema,
    ),
  };
}

export function useJjBookmarkActions(source: TopicSource | null, workspaceId: string) {
  return {
    set: useJjCall<
      { name: string; change_id?: string; allow_backwards?: boolean },
      z.infer<typeof bookmarkSchema>
    >(source, workspaceId, "jj.bookmark.set", bookmarkSchema),
    rename: useJjCall<{ name: string; to: string }, unknown>(
      source,
      workspaceId,
      "jj.bookmark.rename",
      okSchema,
    ),
    remove: useJjCall<{ name: string }, unknown>(
      source,
      workspaceId,
      "jj.bookmark.delete",
      okSchema,
    ),
    track: useJjCall<{ name: string; remote: string }, unknown>(
      source,
      workspaceId,
      "jj.bookmark.track",
      okSchema,
    ),
  };
}

export function useJjGitActions(source: TopicSource | null, workspaceId: string) {
  return {
    fetch: useJjCall<{ remote?: string }, z.infer<typeof jjOutputSchema>>(
      source,
      workspaceId,
      "jj.git.fetch",
      jjOutputSchema,
    ),
    push: useJjCall<{ bookmark?: string }, z.infer<typeof jjPushedSchema>>(
      source,
      workspaceId,
      "jj.git.push",
      jjPushedSchema,
    ),
  };
}

/** History: checkpoints are labelled operations (docs/jj.md, "Checkpoints are operations"). */
export function useJjOpActions(source: TopicSource | null, workspaceId: string) {
  const unlabel = useMutation({
    mutationFn: (op: Pick<Operation, "id">) => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "jj.op.unlabel", { op_id: op.id }, okSchema);
    },
  });
  return {
    label: useJjCall<{ label?: string }, z.infer<typeof operationSchema>>(
      source,
      workspaceId,
      "jj.op.label",
      operationSchema,
    ),
    unlabel,
    restore: useJjCall<
      { op_id: string; scope?: "workspace" | "repo"; force?: boolean },
      z.infer<typeof jjOpRestoredSchema>
    >(source, workspaceId, "jj.op.restore", jjOpRestoredSchema),
    revert: useJjCall<{ op_id: string }, z.infer<typeof jjOpRevertedSchema>>(
      source,
      workspaceId,
      "jj.op.revert",
      jjOpRevertedSchema,
    ),
  };
}

/**
 * What a refused `jj.op.restore {scope: "repo"}` would have rewound: other workspaces and
 * bookmarks that moved since the operation. Null for any other failure.
 */
export function jjRestoreConflict(error: unknown) {
  const failure = toRustCallError(error);
  if (failure.code !== "conflict") return null;
  const parsed = jjRestoreConflictSchema.safeParse(failure.data);
  return parsed.success ? parsed.data : null;
}

// ---------------------------------------------------------------- forge

export function useForgeStatus(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
  enabled: boolean,
) {
  return useRustTopic(
    serverId,
    source,
    forgeStatusTopic,
    enabled && workspaceId ? { workspace: workspaceId } : null,
  );
}

export function useForgeActions(source: TopicSource | null, workspaceId: string) {
  const create = useMutation({
    mutationFn: (input: { title: string; body: string; draft: boolean }) => {
      if (!source) throw new Error("No Rust host source");
      const params: Record<string, unknown> = { workspace: workspaceId, draft: input.draft };
      if (input.title.trim()) params.title = input.title.trim();
      if (input.body.trim()) params.body = input.body.trim();
      return callRust(source, "forge.pr.create", params, prCreatedSchema);
    },
  });
  const merge = useMutation({
    mutationFn: (method: "merge" | "squash" | "rebase") => {
      if (!source) throw new Error("No Rust host source");
      return callRust(
        source,
        "forge.pr.merge",
        { workspace: workspaceId, method },
        forgeStatusSchema,
      );
    },
  });
  return { create, merge };
}

// ---------------------------------------------------------------- threads

export function useThreads(serverId: string, source: TopicSource | null, enabled: boolean) {
  return topicValue(useRustTopic(serverId, source, threadsTopic, enabled ? NO_PARAMS : null));
}

export function useThreadPosts(
  serverId: string,
  source: TopicSource | null,
  threadId: string | null,
) {
  return useRustTopic(serverId, source, threadPostsTopic, threadId ? { id: threadId } : null);
}

// ---------------------------------------------------------------- timelines

export function useAgentTimelinePage(
  serverId: string,
  source: TopicSource | null,
  agentId: string | null,
) {
  return useFetchQuery({
    queryKey: ["rust-v2-timeline-page", serverId, agentId],
    queryFn: () => {
      if (!source || !agentId) throw new Error("No Rust host source");
      return callRust(
        source,
        "agent.timeline.page",
        { id: agentId, limit: 500 },
        timelinePageSchema,
      );
    },
    enabled: Boolean(source && agentId),
    dataShape: "value",
    staleTimeMs: 5_000,
  });
}

// ---------------------------------------------------------------- moves

export function useCloneProgress(
  serverId: string,
  source: TopicSource | null,
  cloneId: string | null,
) {
  return useRustTopic(serverId, source, cloneTopic, cloneId ? { clone_id: cloneId } : null);
}

// ---------------------------------------------------------------- pickers

export function useRustProviders(serverId: string, source: TopicSource | null, enabled: boolean) {
  return useFetchQuery({
    queryKey: ["rust-v2-providers", serverId],
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "provider.list", { probe: false }, providersSchema);
    },
    enabled: Boolean(source) && enabled,
    dataShape: "list",
    staleTimeMs: 60_000,
  });
}

export function useRustWorkspaces(serverId: string, source: TopicSource | null, enabled: boolean) {
  return useFetchQuery({
    queryKey: ["rust-v2-workspaces", serverId],
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "workspace.list", NO_PARAMS, workspacesSchema);
    },
    enabled: Boolean(source) && enabled,
    dataShape: "list",
    staleTimeMs: 15_000,
  });
}

/** The other members of the host's cluster (`host.list` through the Rust host client). */
export function useClusterHosts(serverId: string, enabled: boolean) {
  const client = useHostRuntimeClient(serverId);
  const rustHost = getRustHostClient(client);
  return useFetchQuery({
    queryKey: ["rust-v2-cluster-hosts", serverId],
    queryFn: () => {
      if (!rustHost) throw new Error("No Rust host client");
      return rustHost.listClusterHosts();
    },
    enabled: Boolean(rustHost) && enabled,
    dataShape: "list",
    staleTimeMs: 30_000,
  });
}

/** The workspace's unarchived agents, from the `agents` topic. */
export function useWorkspaceAgents(
  serverId: string,
  source: TopicSource | null,
  workspaceId: string,
): WireAgent[] {
  const agents = topicValue(useRustTopic(serverId, source, agentsTopic, NO_PARAMS));
  return useMemo(
    () =>
      agents
        ? [...agents.values()].filter(
            (agent) => agent.workspace_id === workspaceId && !agent.archived,
          )
        : [],
    [agents, workspaceId],
  );
}
