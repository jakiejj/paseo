import type { PaseoAgentBackgroundWorkItem } from "@getpaseo/client";
import type { SessionOutboundMessage } from "@getpaseo/protocol/messages";
import { createBackgroundWorkModel } from "./model";
import {
  applyBackgroundWorkStopControls,
  backgroundWorkHostFor,
  isBackgroundWorkUpdate,
  stopBackgroundWork,
  supportsBackgroundWork,
  type BackgroundWorkClientBase,
  type BackgroundWorkHost,
} from "./host-shared";

interface BackgroundWorkClient extends BackgroundWorkClientBase {
  listAgentBackgroundWork(agentId: string): Promise<PaseoAgentBackgroundWorkItem[]>;
  observeAgentBackgroundWork(options?: { agentId?: string; signal?: AbortSignal }): {
    subscribe(observer: {
      snapshot(): void;
      update(message: SessionOutboundMessage): void;
      error(error: unknown): void;
    }): unknown;
    release(): Promise<void>;
  };
}

export function createHostBackgroundWorkModel(
  serverId: string,
  agentId: string,
  host: BackgroundWorkHost = backgroundWorkHostFor(serverId),
) {
  let client: BackgroundWorkClient | null = null;
  const controls = (items: PaseoAgentBackgroundWorkItem[]) =>
    applyBackgroundWorkStopControls(client, items);
  return createBackgroundWorkModel({
    stop: (item) => stopBackgroundWork(client, agentId, item),
    list: () => {
      if (!client) return Promise.reject(new Error("Host disconnected"));
      return client.listAgentBackgroundWork(agentId).then(controls);
    },
    observe: ({ snapshot, update, disconnected, failed }) => {
      let release: (() => void) | undefined;
      let currentObservation:
        | ReturnType<BackgroundWorkClient["observeAgentBackgroundWork"]>
        | undefined;
      const sync = () => {
        const candidate = host.getClient() as BackgroundWorkClient | null;
        // The runtime keeps the client across reconnects, but clears server info until handshake.
        const next = candidate?.getLastServerInfoMessage() ? candidate : null;
        if (next === client) return;
        const previousRelease = release;
        client = next;
        release = undefined;
        disconnected();
        previousRelease?.();
        if (!client) return;
        if (!supportsBackgroundWork(client)) {
          failed();
          return;
        }
        const observedClient = client;
        const observation = client.observeAgentBackgroundWork({ agentId });
        currentObservation = observation;
        observation.subscribe({
          snapshot: () => {
            if (client === observedClient && currentObservation === observation) snapshot();
          },
          update: (message) => {
            if (
              client === observedClient &&
              currentObservation === observation &&
              isBackgroundWorkUpdate(message, agentId)
            )
              update(controls(message.payload.items));
          },
          error: () => {
            if (client === observedClient && currentObservation === observation) failed();
          },
        });
        release = () => {
          if (currentObservation === observation) currentObservation = undefined;
          void observation
            .release()
            .catch((error: unknown) =>
              console.error("Background work subscription cleanup failed", error),
            );
        };
      };
      const unsubscribe = host.subscribe(sync);
      sync();
      return () => {
        unsubscribe();
        client = null;
        release?.();
      };
    },
  });
}
