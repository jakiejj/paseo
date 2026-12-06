// Rust builds: marking an agent read clears its finished and error attention items; a waiting
// permission stays until it is answered.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { getTopicSource } from "@/subscriptions/source";
import { AGENT_READ_CLEARS } from "@/view-models/attention";

export async function clearAgentAttention(client: DaemonClient, agentId: string): Promise<void> {
  const source = getTopicSource(client);
  if (!source) throw new Error("This host does not serve the Rust daemon protocol");
  await Promise.all(
    AGENT_READ_CLEARS.map((kind) => source.call("attention.clear", { target: agentId, kind })),
  );
}
