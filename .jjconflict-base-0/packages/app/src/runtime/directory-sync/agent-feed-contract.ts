import type { Agent } from "@/view-models/agent";

/**
 * The agent directory from a source other than the TypeScript daemon's `fetch_agents` feed. Rust
 * builds resolve `agent-feed.rust.ts` (the subscription store); every other build gets none.
 */
export interface AgentFeed {
  /** The host's connection; the feed keeps what it holds across reconnects of the same client. */
  connect(client: object | null): void;
  /** Holds the directory's topics and resolves with the agents once they are all live. */
  refresh(): Promise<Map<string, Agent>>;
  /** Stops holding the directory's topics. */
  release(): void;
  dispose(): void;
}

/** Called with every agent that is not archived, each time any of them changes. */
export type AgentFeedCommit = (agents: Map<string, Agent>) => Map<string, Agent>;

export type CreateAgentFeed = (serverId: string, commit: AgentFeedCommit) => AgentFeed | null;
