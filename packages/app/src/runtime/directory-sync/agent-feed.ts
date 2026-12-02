// The TypeScript daemon's builds read the agent directory from `fetch_agents` (see index.ts).
// Rust builds resolve agent-feed.rust.ts instead.

import type { CreateAgentFeed } from "./agent-feed-contract";

export const createAgentFeed: CreateAgentFeed = () => null;
