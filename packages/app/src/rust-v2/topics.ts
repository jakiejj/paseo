// Topic definitions for the v2 surfaces, held in the generic subscription store.

import { collectionTopic } from "@/subscriptions/collection";
import type { TopicDefinition } from "@/subscriptions/store";
import { valueTopic } from "@/subscriptions/value";
import {
  forgeStatusSchema,
  postSchema,
  queueSchema,
  threadSchema,
  type ForgeStatus,
  type QueuedPrompt,
} from "./wire";

/** `agent.queue {id}`: the queued prompts, next first. */
export const agentQueueTopic: TopicDefinition<QueuedPrompt[]> = valueTopic(
  "agent.queue",
  queueSchema,
);
/** `threads`: every thread on the host. */
export const threadsTopic = collectionTopic("threads", threadSchema);
/** `thread {id}`: one thread's posts, keyed by post id. */
export const threadPostsTopic = collectionTopic("thread", postSchema);
/** `forge.status {workspace}`: the workspace's pull request. */
export const forgeStatusTopic: TopicDefinition<ForgeStatus> = valueTopic(
  "forge.status",
  forgeStatusSchema,
);
/** `clone {clone_id}`: progress of a clone or a workspace move. */
export { cloneTopic } from "@/subscriptions/topics";
