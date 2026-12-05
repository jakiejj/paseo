// Topic definitions for the v2 surfaces, held in the generic subscription store.

import { z } from "zod";
import { collectionTopic } from "@/subscriptions/collection";
import type { TopicDefinition } from "@/subscriptions/store";
import { valueTopic } from "@/subscriptions/value";
import {
  backgroundTaskSchema,
  forgeStatusSchema,
  operationSchema,
  postSchema,
  queueSchema,
  sideChatSchema,
  threadSchema,
  type BackgroundTask,
  type ForgeStatus,
  type QueuedPrompt,
  type SideChat,
  type WorkspaceJj,
  workspaceJjSchema,
} from "./wire";

/** `agent.queue {id}`: the queued prompts, next first. */
export const agentQueueTopic: TopicDefinition<QueuedPrompt[]> = valueTopic(
  "agent.queue",
  queueSchema,
);
/** `agent.tasks {id}`: the agent's background tasks, whole on every change. */
export const agentTasksTopic: TopicDefinition<BackgroundTask[]> = valueTopic(
  "agent.tasks",
  z.array(backgroundTaskSchema),
);
/** `agent.btw {side_id}`: a side chat, whole on every change. */
export const agentBtwTopic: TopicDefinition<SideChat> = valueTopic("agent.btw", sideChatSchema);
/** `threads`: every thread on the host. */
export const threadsTopic = collectionTopic("threads", threadSchema);
/** `thread {id}`: one thread's posts, keyed by post id. */
export const threadPostsTopic = collectionTopic("thread", postSchema);
/** `forge.status {workspace}`: the workspace's pull request. */
export const forgeStatusTopic: TopicDefinition<ForgeStatus> = valueTopic(
  "forge.status",
  forgeStatusSchema,
);
/**
 * `jj.status {workspace_id}`: the workspace's working copy, stack and trunk, whole after each
 * operation that touches the repo. Closes `bad_request` outside a jj repo.
 */
export const jjStatusTopic: TopicDefinition<WorkspaceJj> = valueTopic(
  "jj.status",
  workspaceJjSchema,
);
/** `jj.ops {project_id}`: the repo's newest 500 operations, keyed by operation id. */
export const jjOpsTopic = collectionTopic("jj.ops", operationSchema);
/** `clone {clone_id}`: progress of a clone or a workspace move. */
export { cloneTopic } from "@/subscriptions/topics";
