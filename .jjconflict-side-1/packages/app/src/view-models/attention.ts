// Attention items as the app shows them on agents. Workspace rows read the same items (D10
// stage 2, next area); terminal and project items are not about an agent.

import type { WireAttention } from "@/subscriptions/wire";

export type AgentAttentionReason = "finished" | "error" | "permission";

/** The agent badge an attention kind lights, or null for kinds that are not about an agent. */
export function agentAttentionReason(kind: string): AgentAttentionReason | null {
  switch (kind) {
    case "agent_finished":
      return "finished";
    case "agent_error":
      return "error";
    case "permission_pending":
      return "permission";
    default:
      return null;
  }
}

/** Kinds that marking an agent read clears; a waiting permission stays until it is answered. */
export const AGENT_READ_CLEARS = ["agent_finished", "agent_error"] as const;

export interface AgentAttention {
  reason: AgentAttentionReason;
  at: Date;
}

/** Each agent's newest attention item it has a badge for, by agent id. */
export function attentionByAgent(
  items: Iterable<WireAttention>,
): ReadonlyMap<string, AgentAttention> {
  const byAgent = new Map<string, AgentAttention>();
  for (const item of items) {
    const reason = agentAttentionReason(item.kind);
    if (!reason) continue;
    const current = byAgent.get(item.target);
    if (current && current.at.getTime() >= item.created_at) continue;
    byAgent.set(item.target, { reason, at: new Date(item.created_at) });
  }
  return byAgent;
}
