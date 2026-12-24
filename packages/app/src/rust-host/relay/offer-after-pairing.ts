import { Alert } from "react-native";
import { canManageAccess } from "@/devices/can-manage-access";
import { i18n } from "@/i18n/i18next";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { useSessionStore } from "@/stores/session-store";
import { confirmDialog } from "@/utils/confirm-dialog";
import { getRustHostClient, hostHasRustFeature } from "../client";
import { turnRelayOn, waitFor } from "./turn-on";

/** A new host's first session opens after pairing returns. */
const SESSION_WAIT_MS = 15_000;

function readySession(serverId: string) {
  const info = useSessionStore.getState().sessions[serverId]?.serverInfo;
  const client = getRustHostClient(getHostRuntimeStore().getClient(serverId));
  return info && client ? { info, client } : null;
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
    await turnRelayOn(session.client);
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
