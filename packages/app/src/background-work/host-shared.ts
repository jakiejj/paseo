import type { PaseoAgentBackgroundWorkItem } from "@getpaseo/client";
import type { SessionOutboundMessage } from "@getpaseo/protocol/messages";
import { getHostRuntimeStore } from "@/runtime/host-runtime";

export interface BackgroundWorkClientBase {
  getLastServerInfoMessage(): {
    features?: { agentBackgroundWork?: boolean; agentBackgroundWorkStop?: boolean } | null;
  } | null;
  stopAgentBackgroundWork(agentId: string, item: PaseoAgentBackgroundWorkItem): Promise<void>;
}

export interface BackgroundWorkHost {
  getClient(): BackgroundWorkClientBase | null;
  subscribe(listener: () => void): () => void;
}

export function backgroundWorkHostFor(serverId: string): BackgroundWorkHost {
  const host = getHostRuntimeStore();
  return {
    getClient: () => host.getSnapshot(serverId)?.client ?? null,
    subscribe: (listener) => host.subscribe(serverId, listener),
  };
}

export function supportsBackgroundWork(client: BackgroundWorkClientBase | null): boolean {
  // COMPAT(agentBackgroundWork): added after v0.11.0-beta.5, remove gate after 2027-04-06.
  return client?.getLastServerInfoMessage()?.features?.agentBackgroundWork === true;
}

export function applyBackgroundWorkStopControls(
  client: BackgroundWorkClientBase | null,
  items: PaseoAgentBackgroundWorkItem[],
): PaseoAgentBackgroundWorkItem[] {
  // COMPAT(agentBackgroundWorkStop): added after v0.15.0, remove after 2027-05-03.
  if (client?.getLastServerInfoMessage()?.features?.agentBackgroundWorkStop === true) return items;
  return items.map(({ canStop: _canStop, stopToken: _stopToken, ...item }) => item);
}

export function stopBackgroundWork(
  client: BackgroundWorkClientBase | null,
  agentId: string,
  item: PaseoAgentBackgroundWorkItem,
): Promise<void> {
  if (!client) return Promise.reject(new Error("Host disconnected"));
  return client.stopAgentBackgroundWork(agentId, item);
}

export function isBackgroundWorkUpdate(
  message: SessionOutboundMessage,
  agentId: string,
): message is Extract<SessionOutboundMessage, { type: "agent.background_work.update" }> {
  return message.type === "agent.background_work.update" && message.payload.agentId === agentId;
}
