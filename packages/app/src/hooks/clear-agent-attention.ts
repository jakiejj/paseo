import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";

export async function clearAgentAttention(client: DaemonClient, agentId: string): Promise<void> {
  await client.clearAgentAttention(agentId);
}
