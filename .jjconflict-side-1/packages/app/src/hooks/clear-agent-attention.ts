// Marks an agent read. Rust builds resolve clear-agent-attention.rust.ts.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";

export async function clearAgentAttention(client: DaemonClient, agentId: string): Promise<void> {
  await client.clearAgentAttention(agentId);
}
