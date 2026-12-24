import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useCallback, useMemo } from "react";
import { useTranslation } from "react-i18next";
import {
  SettingsCard,
  SettingsRow,
  SettingsRowChildren,
  SettingsSection,
  SettingsSwitch,
} from "@/components/settings";
import { Button } from "@/components/ui/button";
import { useFetchQuery } from "@/data/query";
import { canManageAccess } from "@/devices/can-manage-access";
import {
  useHostMutations,
  useHostRuntimeClient,
  useHostRuntimeSnapshot,
  useHosts,
} from "@/runtime/host-runtime";
import { useSessionStore } from "@/stores/session-store";
import { confirmDialog } from "@/utils/confirm-dialog";
import {
  getRustHostClient,
  type RelayStatus,
  type RustHostClient,
  useRustHostFeature,
} from "../client";
import { turnRelayOn } from "./turn-on";

function messageOf(error: unknown): string | undefined {
  if (!error) return undefined;
  return error instanceof Error ? error.message : String(error);
}

function canManageTunnels(permissions: readonly string[] | undefined): boolean {
  return permissions === undefined || permissions.includes("tunnel.manage");
}

/** Adding a route mints an invitation, and first turns the relay on when it is off. */
function canSetUpHere(relay: RelayStatus, permissions: Parameters<typeof canManageAccess>[0]) {
  return canManageAccess(permissions) && (relay.enabled || canManageTunnels(permissions));
}

/** FORK(rs-relay): turns a Rust host's relay on and gives this device a route through it. */
export function RelaySection({ serverId }: { serverId: string }) {
  const { t } = useTranslation();
  const daemonClient = useHostRuntimeClient(serverId);
  const client = useMemo(() => getRustHostClient(daemonClient), [daemonClient]);
  const supported = useRustHostFeature(serverId, "relay");
  if (!client || !supported) return null;
  return (
    <SettingsSection title={t("rustRelay.title")} testID="rust-host-relay">
      <SettingsCard>
        <RelayRows serverId={serverId} client={client} />
      </SettingsCard>
    </SettingsSection>
  );
}

export function RelayRows({ serverId, client }: { serverId: string; client: RustHostClient }) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const queryKey = useMemo(() => ["rust-host-relay-status", serverId] as const, [serverId]);
  const permissions = useSessionStore((state) => state.sessions[serverId]?.serverInfo?.permissions);
  const connectedThroughRelay =
    useHostRuntimeSnapshot(serverId)?.activeConnection?.type === "relay";
  const status = useFetchQuery({
    queryKey,
    queryFn: () => client.getRelayStatus(),
    // The host's own link to the relay comes and goes.
    refetchInterval: 5_000,
    dataShape: "value",
    staleTimeMs: 0,
  });
  const change = useMutation({
    mutationFn: async (enabled: boolean) => {
      await queryClient.cancelQueries({ queryKey });
      return client.setRelayEnabled(enabled);
    },
    onSuccess: (next: RelayStatus) => queryClient.setQueryData(queryKey, next),
  });
  const { mutate } = change;
  const setEnabled = useCallback(
    (enabled: boolean) => {
      if (enabled || !connectedThroughRelay) {
        mutate(enabled);
        return;
      }
      void confirmDialog({
        title: t("rustRelay.confirmTitle"),
        message: t("rustRelay.confirmMessage"),
        confirmLabel: t("rustRelay.confirmAction"),
        cancelLabel: t("common.actions.cancel"),
        destructive: true,
      }).then((confirmed) => {
        if (confirmed) mutate(false);
        return;
      });
    },
    [connectedThroughRelay, mutate, t],
  );

  const relay = status.data;
  const canToggle = canManageTunnels(permissions);
  const loadError = status.isError && !relay ? t("rustRelay.loadFailed") : undefined;
  return (
    <>
      <SettingsSwitch
        label={t("rustRelay.label")}
        hint={
          relay?.enabled
            ? t(`rustRelay.${relay.state}`, { endpoint: relay.endpoint })
            : t("rustRelay.off")
        }
        error={messageOf(change.error) ?? loadError ?? relay?.error ?? undefined}
        value={change.isPending ? change.variables : (relay?.enabled ?? null)}
        onValueChange={setEnabled}
        disabled={!canToggle || !relay || change.isPending}
        testID="rust-host-relay-switch"
      />
      {relay && canSetUpHere(relay, permissions) ? (
        <SettingsRowChildren>
          <RelayOnThisDevice
            serverId={serverId}
            client={client}
            enabled={relay.enabled}
            statusKey={queryKey}
          />
        </SettingsRowChildren>
      ) : null}
    </>
  );
}

/** Add also turns the relay on when it is off, so one tap sets this device up. */
function RelayOnThisDevice({
  serverId,
  client,
  enabled,
  statusKey,
}: {
  serverId: string;
  client: RustHostClient;
  enabled: boolean;
  statusKey: readonly unknown[];
}) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const { addRelayRoute } = useHostMutations();
  const saved = useHosts()
    .find((host) => host.serverId === serverId)
    ?.connections.some((connection) => connection.type === "relay");
  const add = useMutation({
    mutationFn: async () => {
      await turnRelayOn(client);
      const { url } = await client.createRelayOffer();
      await addRelayRoute(serverId, url);
    },
    onSettled: () => queryClient.invalidateQueries({ queryKey: statusKey }),
  });
  const { mutate } = add;
  const handlePress = useCallback(() => mutate(), [mutate]);
  // A saved route with the relay off needs only the switch above.
  if (saved && !enabled) return null;
  const hint = enabled ? "rustRelay.useHereHint" : "rustRelay.useHereOffHint";
  return (
    <SettingsRow
      label={t("rustRelay.useHere")}
      hint={t(saved ? "rustRelay.inUse" : hint)}
      error={messageOf(add.error)}
    >
      {saved ? null : (
        <Button
          variant="outline"
          size="sm"
          onPress={handlePress}
          loading={add.isPending}
          disabled={add.isPending}
          testID="rust-host-relay-use-here"
        >
          {t("rustRelay.useHereAction")}
        </Button>
      )}
    </SettingsRow>
  );
}
