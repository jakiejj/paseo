import type {
  AgentTimelinePromptIndexPayload,
  AgentTimelineSearchPayload,
  DaemonClient,
} from "@getpaseo/client/internal/daemon-client";
import type { UserMessageItem } from "@/types/stream";
import type { ViewedTimelineOwner } from "@/timeline/viewed-timeline-sync";

export type TimelineFetchRequest = Parameters<DaemonClient["fetchAgentTimeline"]>[1];
export type TimelineFetchResult = Awaited<ReturnType<DaemonClient["fetchAgentTimeline"]>>;

/**
 * A viewed-timeline owner fed by the subscription store instead of `observeTimeline` and
 * `fetch_agent_timeline`. Rust builds resolve `store-timeline-owner.rust.ts`; every other build
 * gets none and keeps the TypeScript daemon's owner.
 */
export interface StoreTimelineOwner extends ViewedTimelineOwner {
  /**
   * Holds the agent's timeline until it is live, commits it, and answers in the old page shape
   * with no entries: the rows are already in the session store. `before` loads older pages until
   * the cursor's page is held.
   */
  fetchTimeline(agentId: string, request: TimelineFetchRequest): Promise<TimelineFetchResult>;
  /** The chat outline's prompts, every user message the agent has, oldest first. */
  listPrompts(agentId: string): Promise<AgentTimelinePromptIndexPayload>;
  /** The last prompt before `seq`, read without adding rows to the chat; null with none. */
  findPromptBefore(agentId: string, seq: number): Promise<UserMessageItem | null>;
  /** Chat find's locations over the whole timeline, oldest first, in one page. */
  searchTimeline(agentId: string, query: string): Promise<AgentTimelineSearchPayload>;
}

export interface StoreTimelineOwnerInput {
  serverId: string;
  replaceDemandedAgentIds: (agentIds: string[]) => void;
}

export type CreateStoreTimelineOwner = (
  input: StoreTimelineOwnerInput,
) => StoreTimelineOwner | null;
