import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { SettingsCard, SettingsRow } from "@/components/settings";
import { useFetchQuery } from "@/data/query";
import { useHostRuntimeIsConnected } from "@/runtime/host-runtime";
import { useRustSource } from "@/rust-v2/source";
import { formatMessageTimestamp } from "@/utils/time";
import { busyAgentNames, HolderStatusSchema, type HolderStatus } from "./holder-status";

function updateHint(t: TFunction, status: HolderStatus): string | null {
  const { update } = status;
  if (update?.state === "current") return t("settings.host.daemon.holderUpdate.current");
  if (update?.state === "kept") return t("settings.host.daemon.holderUpdate.kept");
  if (update?.state !== "pending") return null;
  const pending = update.since
    ? t("settings.host.daemon.holderUpdate.pendingSince", {
        time: formatMessageTimestamp(new Date(update.since)),
      })
    : t("settings.host.daemon.holderUpdate.pending");
  const agents = busyAgentNames(t, status.busy_agents);
  const waiting = agents
    ? t("settings.host.daemon.holderUpdate.waiting", { agents })
    : t("settings.host.daemon.holderUpdate.idle");
  return `${pending}\n${waiting}`;
}

/** Whether the process that runs the host's agents still has an update to take, and what it waits for. */
export function AgentHolderUpdateCard({ serverId }: { serverId: string }) {
  const { t } = useTranslation();
  const connected = useHostRuntimeIsConnected(serverId);
  const source = useRustSource(serverId);
  const status = useFetchQuery({
    queryKey: ["rust-host-holder-status", serverId],
    queryFn: async () =>
      HolderStatusSchema.parse(
        await source?.call("daemon.holder.status", { include_busy: true }, { timeoutMs: 10_000 }),
      ),
    enabled: connected && source !== null,
    // Agents start and finish while the page is open.
    refetchInterval: 5_000,
    dataShape: "value",
    staleTimeMs: 0,
  });
  const hint = connected && status.data ? updateHint(t, status.data) : null;
  if (!hint) return null;
  return (
    <SettingsCard testID="host-page-holder-update-card">
      <SettingsRow label={t("settings.host.daemon.holderUpdate.title")} hint={hint} />
    </SettingsCard>
  );
}
