// Topic definitions for the v2 surfaces, held in the generic subscription store.

import type { z } from "zod";
import { collectionTopic } from "@/subscriptions/collection";
import { TopicParseError, type TopicDefinition } from "@/subscriptions/store";
import {
  cloneProgressSchema,
  forgeStatusSchema,
  postSchema,
  queueSchema,
  threadSchema,
  type CloneProgress,
  type ForgeStatus,
  type QueuedPrompt,
} from "./wire";

/** A topic whose snapshot and every delta are the full new value. */
export function wholeValueTopic<T>(topic: string, schema: z.ZodType<T>): TopicDefinition<T> {
  function parse(value: unknown): T {
    const parsed = schema.safeParse(value);
    if (!parsed.success) throw new TopicParseError(topic, parsed.error.message);
    return parsed.data;
  }
  return {
    topic,
    snapshot: parse,
    delta: (_state, value) => parse(value),
  };
}

/** `agent.queue {id}`: the queued prompts, next first. */
export const agentQueueTopic: TopicDefinition<QueuedPrompt[]> = wholeValueTopic(
  "agent.queue",
  queueSchema,
);
/** `threads`: every thread on the host. */
export const threadsTopic = collectionTopic("threads", threadSchema);
/** `thread {id}`: one thread's posts, keyed by post id. */
export const threadPostsTopic = collectionTopic("thread", postSchema);
/** `forge.status {workspace}`: the workspace's pull request. */
export const forgeStatusTopic: TopicDefinition<ForgeStatus> = wholeValueTopic(
  "forge.status",
  forgeStatusSchema,
);
/** `clone {clone_id}`: progress of a clone or a workspace move. */
export const cloneTopic: TopicDefinition<CloneProgress> = wholeValueTopic(
  "clone",
  cloneProgressSchema,
);
