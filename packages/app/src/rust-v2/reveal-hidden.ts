// Opening a hidden agent or workspace from a link, a subagent list or a notification shows it from
// then on: the app clears `hidden` on the host, so the workspace joins the sidebar on every device
// (docs/agent-lifecycle.md#hidden-items). `background` is a different flag and is left alone.

import { z } from "zod";
import { useSessionStore } from "@/stores/session-store";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";

interface KnownItem {
  hidden?: boolean;
}

interface KnownAgent extends KnownItem {
  workspaceId?: string;
}

const wireAgentSchema = z.object({
  workspace_id: z.string(),
  hidden: z.boolean().optional(),
});

export interface RevealHiddenInput {
  source: Pick<TopicSource, "call">;
  agentId?: string;
  workspaceId?: string;
  /** The agent as the app knows it; absent when it has not loaded, so the host is asked. */
  agent?: KnownAgent;
  workspaceOf: (workspaceId: string) => KnownItem | undefined;
}

export async function revealHidden(input: RevealHiddenInput): Promise<void> {
  const { source, agentId } = input;
  let agent = input.agent;
  if (agentId && !agent) {
    const wire = wireAgentSchema.parse(await source.call("agent.get", { id: agentId }));
    agent = { hidden: wire.hidden, workspaceId: wire.workspace_id };
  }
  const calls: Promise<unknown>[] = [];
  if (agentId && agent?.hidden) {
    calls.push(source.call("agent.hidden.set", { id: agentId, hidden: false }));
  }
  const workspaceId = input.workspaceId ?? agent?.workspaceId;
  if (workspaceId && input.workspaceOf(workspaceId)?.hidden) {
    calls.push(source.call("workspace.hidden.set", { id: workspaceId, hidden: false }));
  }
  await Promise.all(calls);
}

/** Fire and forget from an open handler; a host without `features.hiddenItems` is skipped. */
export function revealHiddenOnOpen(target: {
  serverId: string;
  agentId?: string;
  workspaceId?: string | null;
}): void {
  const session = useSessionStore.getState().sessions[target.serverId];
  if (!session?.client || session.serverInfo?.features?.hiddenItems !== true) return;
  const source = getTopicSource(session.client);
  if (!source) return;
  const agent = target.agentId
    ? (session.agents.get(target.agentId) ?? session.agentDetails.get(target.agentId))
    : undefined;
  revealHidden({
    source,
    agentId: target.agentId,
    workspaceId: target.workspaceId ?? undefined,
    agent: agent ? { hidden: agent.hidden, workspaceId: agent.workspaceId } : undefined,
    workspaceOf: (workspaceId) => session.workspaces.get(workspaceId),
  }).catch((error: unknown) => {
    console.warn("[HiddenItems] Failed to show an opened item", { target, error });
  });
}
