import { i18n } from "@/i18n/i18next";
import AsyncStorage from "@react-native-async-storage/async-storage";
import { useEffect, useCallback, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { getCurrentNotificationPreferences } from "@/contexts/session-notifications";
import { useStore } from "zustand";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { Button } from "@/components/ui/button";
import { useToast } from "@/contexts/toast-context";
import { getIsAppActivelyVisible } from "@/utils/app-visibility";
import { sendOsNotification } from "@/utils/os-notifications";
import { openHostOverview } from "@/navigation/settings-navigation";
import { useAppVisible } from "@/hooks/use-app-visible";
import { useLocalDaemonServerIdState } from "@/hooks/use-is-local-daemon";
import { rustDaemonStatusQueryKey } from "@/rust-host/client";
import { useSessionStore } from "@/stores/session-store";
import { getTopicSource } from "@/subscriptions/source";
import type { HostProfile } from "@/types/host-connection";
import { useHostRuntimeSnapshot } from "./host-runtime";
import {
  type HostUpdate,
  hostUpdates,
  checkRelease,
  npmRelease,
  statusSchema,
} from "./host-updates";

function pendingExternalUpdate({ external, state }: HostUpdate) {
  return external && state.status === "updating";
}

export function HostUpdateNotices({ host }: { host: HostProfile }) {
  const { serverId: id, label } = host;
  const updates = hostUpdates(id);
  const toast = useToast();
  const queryClient = useQueryClient();
  const desktop = useLocalDaemonServerIdState();
  const local = desktop.status === "resolved" && desktop.serverId === id;
  const snapshot = useHostRuntimeSnapshot(id);
  const client = snapshot?.client;
  const epoch = snapshot?.connectionEpoch;
  const connected = snapshot?.connectionStatus === "online";
  const info = useSessionStore((s) => s.sessions[id]?.serverInfo);
  const version = info?.version;
  const allowed =
    info?.features?.daemonSelfUpdate &&
    !info.desktopManaged &&
    (!info.permissions || info.permissions.includes("daemon.manage"));
  const progressVisible = useRef(false);
  const dismiss = useRef<(() => void) | undefined>(undefined);
  const onOpen = useCallback(() => {
    dismiss.current?.();
    openHostOverview(id);
  }, [id]);
  const notify = useCallback(
    (available = false) => {
      const { state, from, target, detail } = updates.store.getState();
      const active = getIsAppActivelyVisible();
      if ((active && updates.visible) || !getCurrentNotificationPreferences(queryClient).enabled)
        return;
      if (!available && state.status === "updating" && progressVisible.current) return;
      const { title, body } = noticeContent(label, available, { state, from, target, detail });
      if (!active) {
        void sendOsNotification({ title, body, data: { kind: "host-update", serverId: id } }).catch(
          () => false,
        );
        return;
      }
      progressVisible.current = !available && state.status === "updating";
      dismiss.current = toast.show(
        <UpdateToast id={id} label={label} available={available} onOpen={onOpen} />,
        {
          durationMs: 9000,
          nativeAndroid: false,
          onDismiss: () => {
            progressVisible.current = false;
          },
        },
      );
    },
    [updates, label, id, toast, queryClient, onOpen],
  );

  useEffect(
    () =>
      updates.store.subscribe((current, prev) => {
        if (current.state === prev.state) return;
        if (current.state.status === "complete") {
          void queryClient.invalidateQueries({ queryKey: rustDaemonStatusQueryKey(id) });
        }
        if (current.external) return;
        if (
          current.state.status === "updating" &&
          prev.state.status === "updating" &&
          !getIsAppActivelyVisible()
        )
          return;
        if (current.state.status === "updating" || prev.state.status === "updating") notify();
      }),
    [updates, notify, queryClient, id],
  );

  const visible = useAppVisible();
  useEffect(() => {
    if (visible && pendingExternalUpdate(updates.store.getState())) updates.invalidate();
  }, [visible, updates]);

  useEffect(() => {
    if (!client || !connected) return;
    let generation = 0;
    let retries = 0;
    let missedStatuses = 0;
    let retry: ReturnType<typeof setTimeout> | undefined;
    const source = getTopicSource(client);
    function reconcilePending(s: ReturnType<typeof statusSchema.parse>) {
      const before = updates.store.getState();
      if (updates.reconcile(AsyncStorage, s)) notify();
      const current = updates.store.getState();
      if (pendingExternalUpdate(current)) {
        // Only an accepted status extends the retry budget. A stale or empty
        // response leaves the store unchanged.
        if (current !== before) missedStatuses = 0;
        return true;
      }
      if (s.last_upgrade && !s.build && s.last_upgrade.outcome === "pass" && retries++ < 3) {
        retry = setTimeout(refresh, 5000);
        return true;
      }
      return false;
    }
    async function read(request: number) {
      await updates.load(AsyncStorage);
      if (request !== generation) return;
      if (source) {
        const s = statusSchema.parse(await source.call("daemon.status", {}));
        if (request !== generation || s.host_id !== id) return;
        if (reconcilePending(s)) return;
        if (desktop.status !== "loading" && s.last_upgrade?.outcome !== "trial") {
          const release = await checkRelease(source, s.version, local).catch(() => undefined);
          if (
            request === generation &&
            updates.offer(AsyncStorage, s.version_label || s.version, release)
          )
            notify(true);
        }
      } else if (allowed && version) {
        const release = await npmRelease(version);
        if (request === generation && updates.offer(AsyncStorage, version, release)) notify(true);
      }
    }
    function refresh() {
      clearTimeout(retry);
      const request = ++generation;
      void read(request)
        .catch(() => {
          /* An older or restricted destination may not expose status. */
        })
        .finally(() => {
          // Older hosts omit upgrade_marker. Follow only an observed external attempt,
          // including across transient status errors, until its verdict arrives.
          if (
            source &&
            request === generation &&
            pendingExternalUpdate(updates.store.getState()) &&
            missedStatuses++ < 3
          ) {
            retry = setTimeout(refresh, 5000);
          }
        });
    }
    const unwatch = updates.watch(refresh);
    refresh();
    return () => {
      generation++;
      clearTimeout(retry);
      unwatch();
    };
  }, [updates, client, connected, epoch, allowed, version, id, local, desktop.status, notify]);
  return null;
}

function noticeContent(
  label: string,
  available: boolean,
  { state, from, target, detail }: HostUpdate,
) {
  let title = i18n.t("settings.host.daemon.update.notice.updated");
  let result = "";
  if (available) title = i18n.t("settings.host.daemon.update.notice.available");
  else if (state.status === "updating") title = state.phase;
  else if (state.status === "failed") {
    title = state.title;
    result = state.message;
  } else if (state.status === "complete") result = state.workerVersion;
  const body = [label, [from, target].filter(Boolean).join(" → "), result, available ? "" : detail]
    .filter(Boolean)
    .join(" · ");
  return { title, body };
}
function UpdateToast({
  id,
  label,
  available,
  onOpen,
}: {
  id: string;
  label: string;
  available: boolean;
  onOpen: () => void;
}) {
  const update = useStore(hostUpdates(id).store);
  const { title, body } = noticeContent(label, available && !!update.offer, update);
  return (
    <View style={styles.notice}>
      <Text style={styles.copy}>
        {title} · {body}
      </Text>
      <Button size="sm" variant="outline" onPress={onOpen}>
        {i18n.t("settings.host.daemon.update.notice.viewHost")}
      </Button>
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  notice: { flexDirection: "row", alignItems: "center", gap: theme.spacing[2] },
  copy: { color: theme.colors.foreground, flex: 1, fontSize: theme.fontSize.sm },
}));
