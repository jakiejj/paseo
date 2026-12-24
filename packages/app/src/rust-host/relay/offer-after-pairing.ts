import { Alert } from "react-native";
import { canManageAccess } from "@/devices/can-manage-access";
import { i18n } from "@/i18n/i18next";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { useSessionStore } from "@/stores/session-store";
import { confirmDialog } from "@/utils/confirm-dialog";
import { getRustHostClient, hostHasRustFeature, type RustHostClient } from "../client";

/** A new host's first session opens after pairing returns. */
const SESSION_WAIT_MS = 15_000;
/** The host dials the relay when it is turned on; the phone can join only after that. */
const RELAY_WAIT_MS = 15_000;
const POLL_MS = 250;

async function waitFor<T>(read: () => T | null | Promise<T | null>, timeoutMs: number) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await read();
    if (value !== null || Date.now() >= deadline) return value;
    await new Promise((resolve) => setTimeout(resolve, POLL_MS));
  }
}

function readySession(serverId: string) {
  const info = useSessionStore.getState().sessions[serverId]?.serverInfo;
  const client = getRustHostClient(getHostRuntimeStore().getClient(serverId));
  return info && client ? { info, client } : null;
}

async function turnOn(client: RustHostClient): Promise<void> {
  if (!(await client.getRelayStatus()).enabled) await client.setRelayEnabled(true);
  let last: string | null | undefined;
  const connected = await waitFor(async () => {
    const status = await client.getRelayStatus();
    last = status.error;
    return status.state === "connected" ? status : null;
  }, RELAY_WAIT_MS);
  if (connected) return;
  const { endpoint } = await client.getRelayStatus();
  throw new Error(last ?? i18n.t("rustRelay.disconnected", { endpoint }));
}

/**
 * FORK(rs-relay): a phone paired over LAN reaches its Mac at home only. Offers to turn the host's
 * relay on and give this phone a route through it. The phone asks, because an owner's phone may do
 * both itself. Others are not asked: they lack the permissions.
 */
export async function offerRelayAfterPairing(serverId: string, hostName: string): Promise<void> {
  const session = await waitFor(() => readySession(serverId), SESSION_WAIT_MS);
  if (!session || !hostHasRustFeature(session.info, "relay")) return;
  const { permissions } = session.info;
  if (!canManageAccess(permissions)) return;
  if (permissions !== undefined && !permissions.includes("tunnel.manage")) return;
  const store = getHostRuntimeStore();
  const host = store.getHosts().find((candidate) => candidate.serverId === serverId);
  if (!host || host.connections.some((connection) => connection.type === "relay")) return;

  const accepted = await confirmDialog({
    title: i18n.t("rustRelay.offerTitle"),
    message: i18n.t("rustRelay.offerMessage", { host: hostName }),
    confirmLabel: i18n.t("rustRelay.offerAccept"),
    cancelLabel: i18n.t("rustRelay.offerDecline"),
  });
  if (!accepted) return;
  try {
    await turnOn(session.client);
    const { url } = await session.client.createRelayOffer();
    await store.addRelayRoute(serverId, url);
  } catch (error) {
    Alert.alert(
      i18n.t("rustRelay.offerFailedTitle"),
      i18n.t("rustRelay.offerFailedMessage", {
        error: error instanceof Error ? error.message : String(error),
      }),
    );
  }
}
