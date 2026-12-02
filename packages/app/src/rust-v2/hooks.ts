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
import { HOST_CAPABILITY } from "./model";
import { callRust } from "./source";
import { cloneTopic, forgeStatusTopic, threadPostsTopic, threadsTopic } from "./topics";
import { topicValue, useRustTopic } from "./use-topic";
import {
  checkpointSchema,
  checkpointsSchema,
  diffResultSchema,
  forgeStatusSchema,
  hostInfoSchema,
  prCreatedSchema,
  providersSchema,
  restoredSchema,
  timelinePageSchema,
  workspaceSchema,
  workspacesSchema,
  type Checkpoint,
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
