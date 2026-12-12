import { useCallback, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { z } from "zod";
import { SettingsCard, SettingsRow } from "@/components/settings";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { CheckboxRow } from "@/components/ui/checkbox";
import { useHostRuntimeIsConnected } from "@/runtime/host-runtime";
import { useRustHostFeature } from "@/rust-host/client";
import { ConfirmSheet } from "@/rust-host/confirm-sheet";
import { callRust, toRustCallError, useRustSource } from "@/rust-v2/source";
import { restartAgentHolderFromSettings, type AgentHolderStatus } from "./daemon-lifecycle";

const HolderStatusSchema = z.object({
  host_id: z.string(),
  pid: z.number().int().positive(),
  busy_agents: z.array(z.object({ id: z.string(), title: z.string(), status: z.string() })),
});

type State =
  | { kind: "idle" | "checking" | "pending" | "success" }
  | {
      kind: "confirming";
      previous: AgentHolderStatus;
      busy: AgentHolderStatus["busy_agents"];
      force: boolean;
    }
  | { kind: "error"; message: string };

export function RestartAgentHolderCard({
  serverId,
  hostLabel,
}: {
  serverId: string;
  hostLabel: string;
}) {
  const { t } = useTranslation();
  const supported = useRustHostFeature(serverId, "agentHolderRestart");
  const connected = useHostRuntimeIsConnected(serverId);
  const source = useRustSource(serverId);
  const [state, setState] = useState<State>({ kind: "idle" });
  const pending = useRef(false);

  const handleOpen = useCallback(async () => {
    if (!source || !connected || pending.current) return;
    pending.current = true;
    setState({ kind: "checking" });
    try {
      const previous = await callRust(source, "daemon.holder.status", {}, HolderStatusSchema);
      if (previous.host_id !== serverId) throw new Error("Host identity changed");
      setState({ kind: "confirming", previous, busy: [], force: false });
      // A stuck holder may never answer the agent list. Only the optional
      // confirmation detail depends on it, so Force stays available.
      void source
        .call("daemon.holder.status", { include_busy: true }, { timeoutMs: 3_000 })
        .then((result) => {
          const status = HolderStatusSchema.parse(result);
          if (status.host_id !== previous.host_id || status.pid !== previous.pid) return undefined;
          setState((current) =>
            current.kind === "confirming" && current.previous === previous
              ? { ...current, busy: status.busy_agents }
              : current,
          );
          return undefined;
        })
        .catch(() => undefined);
    } catch (error) {
      setState({ kind: "error", message: toRustCallError(error).message });
    } finally {
      pending.current = false;
    }
  }, [connected, serverId, source]);

  const handleCancel = useCallback(() => setState({ kind: "idle" }), []);
  const handleToggleForce = useCallback(() => {
    setState((current) =>
      current.kind === "confirming" ? { ...current, force: !current.force } : current,
    );
  }, []);

  const handleConfirm = useCallback(async () => {
    if (!source || state.kind !== "confirming" || pending.current) return;
    pending.current = true;
    setState({ kind: "pending" });
    try {
      await restartAgentHolderFromSettings(
        state.previous,
        {
          restart: (pid, waitSeconds, force) =>
            source.call(
              "daemon.holder.restart",
              { expected_pid: pid, wait_secs: waitSeconds, force },
              { timeoutMs: 900_000 },
            ),
          getStatus: () => callRust(source, "daemon.holder.status", {}, HolderStatusSchema),
        },
        state.force,
      );
      setState({ kind: "success" });
    } catch (error) {
      setState({ kind: "error", message: toRustCallError(error).message });
    } finally {
      pending.current = false;
    }
  }, [source, state]);

  if (!supported) return null;
  let confirmation = null;
  if (state.kind === "confirming") {
    const names = state.busy.slice(0, 5).map((agent) => {
      const name = agent.title || agent.id;
      return agent.status === "blocked"
        ? t("settings.host.daemon.holderRestart.needsInput", { name })
        : name;
    });
    if (state.busy.length > names.length) {
      names.push(
        t("settings.host.daemon.holderRestart.more", { count: state.busy.length - names.length }),
      );
    }
    let message = t("settings.host.daemon.holderRestart.confirmMessage");
    let confirmLabel = t("settings.host.daemon.holderRestart.confirm");
    if (state.force) {
      message += `\n\n${t("settings.host.daemon.holderRestart.forceWarning")}`;
      confirmLabel = t("settings.host.daemon.holderRestart.forceConfirm");
    } else if (names.length) {
      message += `\n\n${t("settings.host.daemon.holderRestart.busy", { agents: names.join("\n") })}`;
      confirmLabel = t("settings.host.daemon.holderRestart.wait");
    }
    const forceLabel = t("settings.host.daemon.holderRestart.force");
    confirmation = (
      <ConfirmSheet
        title={t("settings.host.daemon.holderRestart.confirmTitle", { name: hostLabel })}
        message={message}
        confirmLabel={confirmLabel}
        destructive={state.force}
        onCancel={handleCancel}
        onConfirm={handleConfirm}
        testID="host-page-restart-holder-confirmation"
      >
        <CheckboxRow
          checked={state.force}
          onToggle={handleToggleForce}
          accessibilityLabel={forceLabel}
          style={styles.forceRow}
          testID="host-page-restart-holder-force"
        >
          <Text style={styles.forceLabel}>{forceLabel}</Text>
        </CheckboxRow>
      </ConfirmSheet>
    );
  }
  return (
    <SettingsCard testID="host-page-restart-holder-card">
      <SettingsRow
        label={t("settings.host.daemon.holderRestart.title")}
        hint={t("settings.host.daemon.holderRestart.hint")}
      >
        <Button
          variant="outline"
          onPress={handleOpen}
          disabled={
            !connected ||
            !source ||
            state.kind === "pending" ||
            state.kind === "checking" ||
            state.kind === "confirming"
          }
          testID="host-page-restart-holder-button"
        >
          {t(
            state.kind === "pending"
              ? "settings.host.daemon.holderRestart.restarting"
              : "settings.host.daemon.holderRestart.action",
          )}
        </Button>
      </SettingsRow>
      {state.kind === "success" ? (
        <Alert
          size="sm"
          variant="success"
          description={t("settings.host.daemon.holderRestart.success")}
        />
      ) : null}
      {state.kind === "error" ? (
        <Alert
          size="sm"
          variant="error"
          title={t("settings.host.daemon.holderRestart.failed")}
          description={state.message}
        />
      ) : null}
      {confirmation}
    </SettingsCard>
  );
}

const styles = StyleSheet.create((theme) => ({
  forceRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingVertical: theme.spacing[3],
  },
  forceLabel: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
}));
